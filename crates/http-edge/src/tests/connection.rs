use std::io::{Read as _, Write as _};

use flate2::Compression;
use flate2::write::GzEncoder;
use rustls::ClientConnection;
use slates_http::head::Head;
use slates_http::reply::Status;

use super::{Connection, Decision, Ended, Fields, Next, Phase, StatusMode};
use crate::credential::{Credential, credential};
use crate::tls::{ALPN_HTTP_1_1, HttpsSession, ServingIdentity};

/// What `connection` has to write, copied out as a listener writes it, and the buffer handed back.
fn taken(connection: &mut Connection) -> Vec<u8> {
  let bytes = connection.output().to_vec();
  connection.written();
  bytes
}

/// Room enough for every request these tests send but the bomb's.
const ROOM: u64 = 1 << 24;

/// What a driver saw of a connection.
#[derive(Debug, Default, PartialEq, Eq)]
struct Seen {
  /// Every byte the connection wrote.
  written: Vec<u8>,
  /// Each request's body as the service took it, in order.
  bodies: Vec<Vec<u8>>,
  /// How many heads it decided.
  decided: usize,
  /// Whether it closed its write side for a staged close.
  staged: bool,
  /// How it finished: drained after a refusal, or closed.
  drained: bool,
  /// Whether it closed.
  closed: bool,
}

/// A site's decision on every head, and the service's reply to every body.
struct Script<'s> {
  /// The decision.
  decision: &'s dyn Fn(&Head<'_>) -> Decision,
  /// The reply's runs.
  reply: &'s [&'s [u8]],
}

/// Drives `connection` as its listener would, `pieces` the socket's reads in order (then its end), `script` the site
/// and the service.
fn drive(connection: &mut Connection, pieces: &[&[u8]], script: &Script<'_>) -> Seen {
  let mut seen = Seen::default();
  let mut pieces = pieces.iter();
  let (mut body, mut replies) = (Vec::new(), script.reply.iter());
  loop {
    match connection.next_step() {
      Next::Write => seen.written.extend(taken(connection)),
      Next::Read => match pieces.next() {
        Some(piece) => connection.receive(piece),
        None => connection.peer_closed(),
      },
      Next::Decide => {
        let decision = (script.decision)(&connection.head().unwrap());
        seen.decided += 1;
        connection.decide(decision);
      }
      Next::Body(run) => {
        body.extend_from_slice(run);
        connection.body_taken();
      }
      Next::BodyEnd => {
        seen.bodies.push(std::mem::take(&mut body));
        replies = script.reply.iter();
      }
      Next::Reply => match replies.next() {
        Some(run) => connection.reply(run),
        None => connection.reply_end(),
      },
      Next::CloseWrite => seen.staged = true,
      Next::Drain => {
        seen.drained = true;
        return seen;
      }
      Next::Close => {
        seen.closed = true;
        return seen;
      }
    }
  }
}

/// Fields of a reply: `name: value` pairs.
fn fields(pairs: &[(&str, &str)]) -> Fields {
  pairs
    .iter()
    .map(|(name, value)| (name.as_bytes().to_vec(), value.as_bytes().to_vec()))
    .collect()
}

/// The site that serves every request with an advertisement's content type, the head alone to `HEAD`.
fn serve(head: &Head<'_>) -> Decision {
  Decision::Serve {
    fields: fields(&[(
      "Content-Type",
      "application/x-git-upload-pack-advertisement",
    )]),
    head_only: head.method == b"HEAD",
    status: StatusMode::Streamed,
    body_room: None,
  }
}

/// The site that refuses every request `401` with a bearer challenge.
fn unauthorized(_: &Head<'_>) -> Decision {
  Decision::Refuse {
    status: Status::UNAUTHORIZED,
    fields: fields(&[("WWW-Authenticate", "Bearer realm=\"slates\"")]),
  }
}

/// A served reply's head with `extra` before its empty line.
fn served_head(extra: &str) -> String {
  format!(
    "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nTransfer-Encoding: chunked\r\n{extra}\r\n"
  )
}

/// The advertisement's two runs, as a reply carries them.
const RUNS: [&[u8]; 2] = [b"001e# service=git-upload-pack\n", b"0000"];

/// [`RUNS`] chunked, and the last chunk.
fn chunked_runs() -> String {
  "1e\r\n001e# service=git-upload-pack\n\r\n4\r\n0000\r\n0\r\n\r\n".to_owned()
}

/// A GET for the advertisement, HTTP/1.1.
const GET: &[u8] = b"GET /r.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: h\r\n\r\n";

/// A-625: do send a GET and end the stream after the reply. Expect one decision, the service's runs chunked after the
/// decision's head, the connection kept for a next request, and its end between requests the client's ordinary close.
#[test]
fn a_get_is_decided_answered_in_chunks_and_kept() {
  let mut connection = Connection::clear(ROOM);
  let script = Script {
    decision: &serve,
    reply: &RUNS,
  };
  let seen = drive(&mut connection, &[GET], &script);
  let expected = format!("{}{}", served_head(""), chunked_runs());
  assert_eq!(String::from_utf8(seen.written).unwrap(), expected);
  assert_eq!(
    (seen.decided, seen.bodies, seen.closed),
    (1, vec![Vec::new()], true)
  );
  assert_eq!(connection.ended(), Some(Ended::Peer));
}

/// A POST of `body` with `framing_fields` (each a line), HTTP/1.1.
fn post(framing_fields: &[&str], body: &[u8]) -> Vec<u8> {
  let mut out = b"POST /r.git/git-upload-pack HTTP/1.1\r\nHost: h\r\n".to_vec();
  for field in framing_fields {
    out.extend_from_slice(field.as_bytes());
    out.extend_from_slice(b"\r\n");
  }
  out.extend_from_slice(b"\r\n");
  out.extend_from_slice(body);
  out
}

/// A-625: do POST a `Content-Length` body, the request cut in two at every place. Expect the service to take the whole
/// body each time, and the same reply.
#[test]
fn a_body_reaches_the_service_whole_whatever_its_cuts() {
  let request = post(&["Content-Length: 10"], b"0123456789");
  let script = Script {
    decision: &serve,
    reply: &RUNS,
  };
  for cut in 0..=request.len() {
    let mut connection = Connection::clear(ROOM);
    let seen = drive(
      &mut connection,
      &[&request[..cut], &request[cut..]],
      &script,
    );
    assert_eq!(seen.bodies, vec![b"0123456789".to_vec()], "cut at {cut}");
    assert_eq!(connection.ended(), Some(Ended::Peer), "cut at {cut}");
  }
}

/// `data` gzipped.
fn gzipped(data: &[u8]) -> Vec<u8> {
  let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
  encoder.write_all(data).unwrap();
  encoder.finish().unwrap()
}

/// `data` chunked in runs of `size`, then the last chunk.
fn chunked(data: &[u8], size: usize) -> Vec<u8> {
  let mut out = Vec::new();
  for run in data.chunks(size) {
    out.extend_from_slice(format!("{:x}\r\n", run.len()).as_bytes());
    out.extend_from_slice(run);
    out.extend_from_slice(b"\r\n");
  }
  out.extend_from_slice(b"0\r\n\r\n");
  out
}

/// A-625: do POST a gzip body chunked, read in seven-byte pieces. Expect the service to take the bytes git gzipped,
/// inflated, whole.
#[test]
fn a_chunked_gzip_body_reaches_the_service_inflated() {
  let text: Vec<u8> = (0..200)
    .flat_map(|line| format!("0032have {line:040x}\n").into_bytes())
    .collect();
  let request = post(
    &["Transfer-Encoding: chunked", "Content-Encoding: gzip"],
    &chunked(&gzipped(&text), 100),
  );
  let pieces: Vec<&[u8]> = request.chunks(7).collect();
  let mut connection = Connection::clear(ROOM);
  let seen = drive(
    &mut connection,
    &pieces,
    &Script {
      decision: &serve,
      reply: &RUNS,
    },
  );
  assert_eq!(seen.bodies, vec![text]);
  assert_eq!(connection.ended(), Some(Ended::Peer));
}

/// A-625: do POST with `Expect: 100-continue`, the body sent only after the head, and again with the body in the same
/// read as the head. Expect `100 Continue` before the reply when the client waits for it, and none when its body came.
#[test]
fn a_waiting_client_is_told_to_continue() {
  let head = post(&["Content-Length: 4", "Expect: 100-continue"], b"");
  let script = Script {
    decision: &serve,
    reply: &RUNS,
  };
  let mut connection = Connection::clear(ROOM);
  let seen = drive(&mut connection, &[&head, b"abcd"], &script);
  assert!(
    seen
      .written
      .starts_with(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\n")
  );
  assert_eq!(seen.bodies, vec![b"abcd".to_vec()]);
  let whole = post(&["Content-Length: 4", "Expect: 100-continue"], b"abcd");
  let mut connection = Connection::clear(ROOM);
  let seen = drive(&mut connection, &[&whole], &script);
  assert!(seen.written.starts_with(b"HTTP/1.1 200 OK\r\n"));
}

/// A-625: do send two GETs in one read. Expect both decided and answered in turn on the one connection.
#[test]
fn pipelined_requests_are_served_in_turn() {
  let both = [GET, GET].concat();
  let mut connection = Connection::clear(ROOM);
  let seen = drive(
    &mut connection,
    &[&both],
    &Script {
      decision: &serve,
      reply: &RUNS,
    },
  );
  let one = format!("{}{}", served_head(""), chunked_runs());
  assert_eq!(String::from_utf8(seen.written).unwrap(), one.repeat(2));
  assert_eq!(seen.decided, 2);
}

/// A-625: do send a HEAD for the advertisement. Expect the head a GET would get, and no body: no chunk, no last chunk.
#[test]
fn a_head_request_gets_the_head_alone() {
  let head = b"HEAD /r.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: h\r\n\r\n";
  let mut connection = Connection::clear(ROOM);
  let seen = drive(
    &mut connection,
    &[head],
    &Script {
      decision: &serve,
      reply: &[],
    },
  );
  assert_eq!(String::from_utf8(seen.written).unwrap(), served_head(""));
}

/// A-625: do send an HTTP/1.0 GET. Expect the reply framed by the connection's close (no chunks), and the connection
/// closed by the reply.
#[test]
fn http_1_0_is_answered_until_the_close() {
  let get = b"GET /r.git/info/refs?service=git-upload-pack HTTP/1.0\r\n\r\n";
  let mut connection = Connection::clear(ROOM);
  let seen = drive(
    &mut connection,
    &[get],
    &Script {
      decision: &serve,
      reply: &RUNS,
    },
  );
  let expected = "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nConnection: close\r\n\r\n001e# service=git-upload-pack\n0000";
  assert_eq!(String::from_utf8(seen.written).unwrap(), expected);
  assert_eq!((seen.closed, seen.staged), (true, false));
  assert_eq!(connection.ended(), Some(Ended::Completed));
}

/// A-625: do refuse a GET `401`, the client's next request in the same read. Expect the refusal with its challenge and
/// no close, then the next request decided on the same connection.
#[test]
fn a_refusal_of_a_bodiless_request_keeps_the_connection() {
  let both = [GET, GET].concat();
  let mut connection = Connection::clear(ROOM);
  let seen = drive(
    &mut connection,
    &[&both],
    &Script {
      decision: &unauthorized,
      reply: &[],
    },
  );
  let one = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"slates\"\r\nContent-Length: 0\r\n\r\n";
  assert_eq!(String::from_utf8(seen.written).unwrap(), one.repeat(2));
  assert_eq!((seen.decided, seen.staged), (2, false));
}

/// A-625: do refuse a POST whose body has not been read. Expect the refusal with `Connection: close`, the write side
/// closed and the rest drained: the staged close.
#[test]
fn a_refusal_with_its_body_unread_closes_in_stages() {
  let request = post(&["Content-Length: 5"], b"hello");
  let mut connection = Connection::clear(ROOM);
  let seen = drive(
    &mut connection,
    &[&request],
    &Script {
      decision: &unauthorized,
      reply: &[],
    },
  );
  let expected = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"slates\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
  assert_eq!(String::from_utf8(seen.written).unwrap(), expected);
  assert_eq!(
    (seen.staged, seen.drained, seen.bodies.len()),
    (true, true, 0)
  );
  assert_eq!(
    connection.ended(),
    Some(Ended::Refused(Status::UNAUTHORIZED))
  );
}

/// A-625: do send a head with whitespace before a field's colon. Expect it refused `400` before any decision, closed in
/// stages.
#[test]
fn a_malformed_head_is_refused_and_closed_in_stages() {
  let mut connection = Connection::clear(ROOM);
  let request = b"GET / HTTP/1.1\r\nHost : h\r\n\r\n";
  let seen = drive(
    &mut connection,
    &[request],
    &Script {
      decision: &serve,
      reply: &[],
    },
  );
  let expected = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
  assert_eq!(String::from_utf8(seen.written).unwrap(), expected);
  assert_eq!((seen.decided, seen.staged, seen.drained), (0, true, true));
  assert_eq!(
    connection.ended(),
    Some(Ended::Refused(Status::BAD_REQUEST))
  );
}

/// A-625: do POST a chunked body whose chunk is not followed by its CRLF. Expect the service to have taken the bytes
/// before the break and no end, and the request refused `400` in stages.
#[test]
fn a_broken_chunked_body_is_refused_mid_stream() {
  let request = post(&["Transfer-Encoding: chunked"], b"5\r\nhelloX\r\n0\r\n\r\n");
  let mut connection = Connection::clear(ROOM);
  let seen = drive(
    &mut connection,
    &[&request],
    &Script {
      decision: &serve,
      reply: &RUNS,
    },
  );
  assert!(seen.written.starts_with(b"HTTP/1.1 400 Bad Request\r\n"));
  assert_eq!(
    (seen.bodies.len(), seen.staged, seen.drained),
    (0, true, true)
  );
}

/// A-625: do POST sixteen mebibytes of zeros gzipped, under a request room of one mebibyte. Expect it refused `413` in
/// stages, the service never past the room.
#[test]
fn a_gzip_bomb_is_refused_at_the_room() {
  let bomb = gzipped(&vec![0u8; 16 << 20]);
  let request = post(
    &[
      &format!("Content-Length: {}", bomb.len()),
      "Content-Encoding: gzip",
    ],
    &bomb,
  );
  let pieces: Vec<&[u8]> = request.chunks(4096).collect();
  let mut connection = Connection::clear(1 << 20);
  let seen = drive(
    &mut connection,
    &pieces,
    &Script {
      decision: &serve,
      reply: &RUNS,
    },
  );
  assert!(
    seen
      .written
      .starts_with(b"HTTP/1.1 413 Content Too Large\r\n")
  );
  assert_eq!((seen.staged, seen.drained), (true, true));
}

/// A-625: do end the stream in the middle of a head, and before any byte. Expect the first ended as truncated and the
/// second as the client's ordinary close, neither answered.
#[test]
fn a_client_that_leaves_ends_the_connection() {
  let mut connection = Connection::clear(ROOM);
  let seen = drive(
    &mut connection,
    &[&GET[..10]],
    &Script {
      decision: &serve,
      reply: &[],
    },
  );
  assert_eq!(
    (seen.written.len(), connection.ended()),
    (0, Some(Ended::Truncated))
  );
  let mut connection = Connection::clear(ROOM);
  let seen = drive(
    &mut connection,
    &[],
    &Script {
      decision: &serve,
      reply: &[],
    },
  );
  assert_eq!(
    (seen.written.len(), connection.ended()),
    (0, Some(Ended::Peer))
  );
}

/// Drives a GET to its reply and calls `fail` with `status` after `runs` of the reply.
fn fail_after(runs: usize, status: Status) -> (Vec<u8>, Option<Ended>) {
  let mut connection = Connection::clear(ROOM);
  connection.receive(GET);
  let mut written = Vec::new();
  let mut sent = 0;
  loop {
    match connection.next_step() {
      Next::Write => written.extend(taken(&mut connection)),
      Next::Decide => connection.decide(serve(&connection.head().unwrap())),
      Next::Reply if sent == runs => connection.fail(status),
      Next::Reply => {
        connection.reply(RUNS[sent]);
        sent += 1;
      }
      Next::Read | Next::Body(_) | Next::BodyEnd | Next::CloseWrite => {}
      Next::Drain | Next::Close => return (written, connection.ended()),
    }
  }
}

/// A-625: do fail the service before its reply and after its first run. Expect a `500` refusal in the first case, and
/// in the second the reply stopped short of its last chunk, the connection aborted.
#[test]
fn a_failing_service_is_refused_before_its_reply_and_aborted_after() {
  let (written, ended) = fail_after(0, Status::INTERNAL_SERVER_ERROR);
  assert!(written.starts_with(b"HTTP/1.1 500 Internal Server Error\r\n"));
  assert_eq!(ended, Some(Ended::Refused(Status::INTERNAL_SERVER_ERROR)));
  let (written, ended) = fail_after(1, Status::INTERNAL_SERVER_ERROR);
  let expected = format!(
    "{}1e\r\n001e# service=git-upload-pack\n\r\n",
    served_head("")
  );
  assert_eq!(String::from_utf8(written).unwrap(), expected);
  assert_eq!(ended, Some(Ended::Aborted));
}

/// What `connection` needs next, as its debug text, and its phase once it has said so.
fn step(connection: &mut Connection) -> (String, Phase) {
  let next = format!("{:?}", connection.next_step());
  (next, connection.phase())
}

/// A-625: do step a POST through its phases. Expect idle before a byte, head while it comes and waits for a decision,
/// body while its body comes, reply from its end while the service answers, idle again after.
#[test]
fn the_phase_follows_the_exchange() {
  let request = post(&["Content-Length: 4"], b"");
  let mut connection = Connection::clear(ROOM);
  let mut seen = vec![step(&mut connection)];
  connection.receive(&request[..5]);
  seen.push(step(&mut connection));
  connection.receive(&request[5..]);
  seen.push(step(&mut connection));
  connection.decide(serve(&connection.head().unwrap()));
  seen.push(step(&mut connection));
  connection.receive(b"abcd");
  seen.push(step(&mut connection));
  connection.body_taken();
  seen.push(step(&mut connection));
  seen.push(step(&mut connection));
  connection.reply_end();
  seen.push(step(&mut connection));
  taken(&mut connection);
  seen.push(step(&mut connection));
  let expected = [
    ("Read", Phase::Idle),
    ("Read", Phase::Head),
    ("Decide", Phase::Head),
    ("Read", Phase::Body),
    ("Body([97, 98, 99, 100])", Phase::Body),
    ("BodyEnd", Phase::Reply),
    ("Reply", Phase::Reply),
    ("Write", Phase::Idle),
    ("Read", Phase::Idle),
  ]
  .map(|(next, phase)| (next.to_owned(), phase));
  assert_eq!(seen, expected);
}

/// A self-signed identity for `localhost`, and a client trusting it offering `http/1.1` (the TLS tests' own, whose
/// module holds rustls's `Arc` under D-8 exception 2).
fn tls_pair() -> (ServingIdentity, ClientConnection) {
  let (identity, cert) = crate::tls::tests::identity();
  let peer = crate::tls::tests::client(&cert, &[ALPN_HTTP_1_1], rustls::DEFAULT_VERSIONS);
  (identity, peer.connection)
}

/// Drives `connection` against `client` until the client has read a reply's last chunk: the client's request is
/// `request`, the site decides with `decide` and the service answers [`RUNS`]. Returns the plaintext the client read and
/// the credential the decision read.
fn drive_tls(
  connection: &mut Connection,
  client: &mut ClientConnection,
  request: &[u8],
) -> (Vec<u8>, Option<Credential>) {
  client.writer().write_all(request).unwrap();
  let (mut read, mut seen_credential, mut replies) = (Vec::new(), None, RUNS.iter());
  while !read.ends_with(b"0\r\n\r\n") {
    match connection.next_step() {
      Next::Write => {
        let output = taken(connection);
        let mut rest = output.as_slice();
        while !rest.is_empty() {
          client.read_tls(&mut rest).unwrap();
          client.process_new_packets().unwrap();
          let mut chunk = [0u8; 4096];
          while let Ok(count @ 1..) = client.reader().read(&mut chunk) {
            read.extend_from_slice(&chunk[..count]);
          }
        }
      }
      Next::Read => {
        let mut bytes = Vec::new();
        while client.wants_write() {
          client.write_tls(&mut bytes).unwrap();
        }
        connection.receive(&bytes);
      }
      Next::Decide => {
        let head = connection.head().unwrap();
        seen_credential = credential(&head).unwrap();
        let decision = serve(&head);
        connection.decide(decision);
      }
      Next::Reply => match replies.next() {
        Some(run) => connection.reply(run),
        None => connection.reply_end(),
      },
      Next::BodyEnd => {}
      other => panic!("{other:?}"),
    }
  }
  (read, seen_credential)
}

/// A-625: do send a GET with Basic credentials over TLS from a rustls client. Expect the handshake, the credentials read
/// on a secure connection, and the chunked reply read by the client in plaintext.
#[test]
fn a_get_over_tls_is_served_and_its_basic_credentials_read() {
  let (identity, mut client) = tls_pair();
  let session = HttpsSession::new(identity.connection().unwrap());
  let mut connection = Connection::tls(session, ROOM);
  assert_eq!(
    (connection.secure(), connection.phase()),
    (true, Phase::Handshake)
  );
  let request = b"GET /r.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==\r\n\r\n";
  let (read, seen) = drive_tls(&mut connection, &mut client, request);
  assert_eq!(
    String::from_utf8(read).unwrap(),
    format!("{}{}", served_head(""), chunked_runs())
  );
  let basic = Credential::Basic {
    user: b"Aladdin".to_vec(),
    password: b"open sesame".to_vec(),
  };
  assert_eq!(seen, Some(basic));
}

/// Drives one GET through a connection whose decision names `Cache-Control` alone and whose service answers one run,
/// naming `late` as its reply begins, or after its first run when `after_first`; what the connection wrote.
fn served_with_late_fields(late: Fields, after_first: bool) -> String {
  let mut connection = Connection::clear(ROOM);
  let (mut written, mut fed, mut runs) = (Vec::new(), false, 0);
  let mut late = Some(late);
  loop {
    match connection.next_step() {
      Next::Write => written.extend(taken(&mut connection)),
      Next::Read if fed => connection.peer_closed(),
      Next::Read => {
        fed = true;
        connection.receive(b"GET /r?cmd=heads HTTP/1.1\r\nHost: h\r\n\r\n");
      }
      Next::Decide => connection.decide(Decision::Serve {
        fields: fields(&[("Cache-Control", "no-cache")]),
        head_only: false,
        status: StatusMode::Streamed,
        body_room: None,
      }),
      Next::Body(_) => connection.body_taken(),
      Next::BodyEnd => {}
      Next::Reply if !after_first && late.is_some() => {
        connection.reply_fields(late.take().unwrap_or_default());
      }
      Next::Reply if runs == 0 => {
        runs += 1;
        connection.reply(b"answer");
        if after_first {
          connection.reply_fields(late.take().unwrap_or_default());
        }
      }
      Next::Reply => connection.reply_end(),
      Next::CloseWrite | Next::Drain | Next::Close => {
        return String::from_utf8_lossy(&written).into_owned();
      }
    }
  }
}

/// A-650: do serve a GET whose service names its reply's media type as its reply begins, then one naming a field no
/// reply can carry, then one naming a field after its first run went out. Expect the first head to carry the service's
/// field after the decision's; the second refused `500` in stages, nothing of a `200` written; and the third's late
/// field never written, its head the decision's alone.
#[test]
fn a_service_names_its_reply_fields_as_its_reply_begins() {
  let media = fields(&[("Content-Type", "application/mercurial-0.1")]);
  let body = "6\r\nanswer\r\n0\r\n\r\n";
  let late = format!(
    "{}{}{body}",
    "HTTP/1.1 200 OK\r\nCache-Control: no-cache\r\n",
    "Content-Type: application/mercurial-0.1\r\nTransfer-Encoding: chunked\r\n\r\n"
  );
  let refused =
    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
  let decided = format!(
    "HTTP/1.1 200 OK\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\n\r\n{body}"
  );
  assert_eq!(
    (
      served_with_late_fields(media.clone(), false),
      served_with_late_fields(fields(&[("Content-Type", "a\r\nb")]), false),
      served_with_late_fields(media, true),
    ),
    (late, refused.to_owned(), decided)
  );
}

/// Shape: the status a service names after reading the body, as Git LFS answers a lock it created (A-629).
const CREATED: Status = Status {
  code: 201,
  reason: "Created",
};

/// Shape: a status no reply's content may follow (RFC 9110 §6.4.1).
const NO_CONTENT: Status = Status {
  code: 204,
  reason: "No Content",
};

/// Shape: another status no reply's content may follow (RFC 9110 §15.3.6).
const RESET_CONTENT: Status = Status {
  code: 205,
  reason: "Reset Content",
};

/// What a driver of [`served_after_body`] names: the route's status mode, the status its service names (none when it
/// names none), and whether it names it after the reply's first run rather than as the reply begins.
type Naming = (StatusMode, Option<Status>, bool);

/// Drives one POST with a body through a connection whose decision serves it with `mode` and LFS's media type, and
/// whose service answers one run, naming the status `naming` says; what the connection wrote.
fn served_after_body((mode, named, after_first): Naming) -> String {
  let mut connection = Connection::clear(ROOM);
  let (mut written, mut fed, mut runs) = (Vec::new(), false, 0);
  let mut named = named;
  loop {
    match connection.next_step() {
      Next::Write => written.extend(taken(&mut connection)),
      Next::Read if fed => connection.peer_closed(),
      Next::Read => {
        fed = true;
        connection.receive(
          b"POST /r.git/info/lfs/locks HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\n\r\nlocks",
        );
      }
      Next::Decide => connection.decide(Decision::Serve {
        fields: fields(&[("Content-Type", "application/vnd.git-lfs+json")]),
        head_only: false,
        status: mode,
        body_room: None,
      }),
      Next::Body(_) => connection.body_taken(),
      Next::BodyEnd => {}
      Next::Reply if !after_first && named.is_some() => {
        connection.reply_status(named.take().unwrap_or(Status::OK));
      }
      Next::Reply if runs == 0 => {
        runs += 1;
        connection.reply(b"answer");
        if let Some(status) = named.take().filter(|_| after_first) {
          connection.reply_status(status);
        }
      }
      Next::Reply => connection.reply_end(),
      Next::CloseWrite | Next::Drain | Next::Close => {
        return String::from_utf8_lossy(&written).into_owned();
      }
    }
  }
}

/// The head and body of a reply of `status` to [`served_after_body`]'s request, its one run chunked.
fn after_body_reply(status: &str) -> String {
  format!(
    "HTTP/1.1 {status}\r\nContent-Type: application/vnd.git-lfs+json\r\nTransfer-Encoding: chunked\r\n\r\n\
     6\r\nanswer\r\n0\r\n\r\n"
  )
}

/// A-629 part 2c (main's ruling, 2026-11-19: a route's status is decided at its head or after its body). Do: serve a
/// POST with a body on a route that decides its status after the body, its service naming `201` as its reply begins;
/// naming none; naming `204`; naming `205`; then on a streamed route naming `201`, and naming `200`, its own; then on
/// the first route naming `201` after its first run. Expect the first reply's head to carry `201`; the second `200`;
/// the third `204`, its head alone with no framing field and its run dropped (A-681); the fourth and the fifth refused
/// `500` in stages, nothing of a reply written; the sixth's head `200`; and the seventh's head `200`, the late status
/// never written.
#[test]
fn a_route_deciding_its_status_after_the_body_carries_the_status_its_service_names() {
  let refused =
    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
  assert_eq!(
    [
      served_after_body((StatusMode::AfterBody, Some(CREATED), false)),
      served_after_body((StatusMode::AfterBody, None, false)),
      served_after_body((StatusMode::AfterBody, Some(NO_CONTENT), false)),
      served_after_body((StatusMode::AfterBody, Some(RESET_CONTENT), false)),
      served_after_body((StatusMode::Streamed, Some(CREATED), false)),
      served_after_body((StatusMode::Streamed, Some(Status::OK), false)),
      served_after_body((StatusMode::AfterBody, Some(CREATED), true)),
    ],
    [
      after_body_reply("201 Created"),
      after_body_reply("200 OK"),
      String::from("HTTP/1.1 204 No Content\r\nContent-Type: application/vnd.git-lfs+json\r\n\r\n"),
      refused.to_owned(),
      refused.to_owned(),
      after_body_reply("200 OK"),
      after_body_reply("200 OK"),
    ]
  );
}

/// Shape: the status a WebDAV `PROPFIND` is answered with (RFC 4918 §11.1).
const MULTI_STATUS: Status = Status {
  code: 207,
  reason: "Multi-Status",
};

/// Drives one PROPFIND through a connection whose decision serves it, its status decided after its body, and whose
/// service answers one run, naming `status` as its reply begins, or after its first run when `after_first`; what the
/// connection wrote.
fn served_with_status(status: Status, after_first: bool) -> String {
  let mut connection = Connection::clear(ROOM);
  let (mut written, mut fed, mut runs) = (Vec::new(), false, 0);
  let mut status = Some(status);
  loop {
    match connection.next_step() {
      Next::Write => written.extend(taken(&mut connection)),
      Next::Read if fed => connection.peer_closed(),
      Next::Read => {
        fed = true;
        connection.receive(b"PROPFIND /repo/!svn/rvr/5/trunk HTTP/1.1\r\nHost: h\r\n\r\n");
      }
      Next::Decide => connection.decide(Decision::Serve {
        fields: Fields::new(),
        head_only: false,
        status: StatusMode::AfterBody,
        body_room: None,
      }),
      Next::Body(_) => connection.body_taken(),
      Next::BodyEnd => {}
      Next::Reply if !after_first && status.is_some() => {
        connection.reply_status(status.take().unwrap_or(Status::OK));
      }
      Next::Reply if runs == 0 => {
        runs += 1;
        connection.reply(b"answer");
        if after_first {
          connection.reply_status(status.take().unwrap_or(Status::OK));
        }
      }
      Next::Reply => connection.reply_end(),
      Next::CloseWrite | Next::Drain | Next::Close => {
        return String::from_utf8_lossy(&written).into_owned();
      }
    }
  }
}

/// A-681: do serve a request whose service names `207 Multi-Status` as its reply begins (a WebDAV `PROPFIND`'s
/// answer, which only its outcome decides), then one naming it after its first run went out. Expect the first head's
/// status line to be the service's, its body chunked as any reply's; and the second's to stay `200`, a status named
/// late never written.
#[test]
fn a_service_names_its_reply_status_as_its_reply_begins() {
  let body = "6\r\nanswer\r\n0\r\n\r\n";
  let named = format!("HTTP/1.1 207 Multi-Status\r\nTransfer-Encoding: chunked\r\n\r\n{body}");
  let late = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{body}");
  assert_eq!(
    (
      served_with_status(MULTI_STATUS, false),
      served_with_status(MULTI_STATUS, true)
    ),
    (named, late)
  );
}

/// A-681 (RFC 9110 §15.3.5, §8.6; RFC 9112 §6.1): do serve a request whose service names `204 No Content` as its reply
/// begins (a WebDAV `DELETE`'s or an updating `PUT`'s answer, which stock svn requires), the service writing nothing,
/// then one request more on the connection. Expect the head `204` with neither `Content-Length` nor
/// `Transfer-Encoding`, no body or last chunk after it, and the connection kept for the next request.
#[test]
fn a_service_may_answer_no_content_with_no_framing_and_no_body() {
  let no_content = Status {
    code: 204,
    reason: "No Content",
  };
  let mut connection = Connection::clear(ROOM);
  let (mut written, mut fed, mut asked) = (Vec::new(), 0, 0);
  let mut named = false;
  let written = loop {
    match connection.next_step() {
      Next::Write => written.extend(taken(&mut connection)),
      Next::Read if fed == 2 => connection.peer_closed(),
      Next::Read => {
        fed += 1;
        connection.receive(b"DELETE /repo/!svn/txr/1-2/a HTTP/1.1\r\nHost: h\r\n\r\n");
      }
      Next::Decide => {
        asked += 1;
        connection.decide(Decision::Serve {
          fields: Fields::new(),
          head_only: false,
          status: StatusMode::AfterBody,
          body_room: None,
        });
        named = false;
      }
      Next::Body(_) => connection.body_taken(),
      Next::BodyEnd => {}
      Next::Reply if !named => {
        named = true;
        connection.reply_status(no_content);
      }
      Next::Reply => connection.reply_end(),
      Next::CloseWrite | Next::Drain | Next::Close => {
        break String::from_utf8_lossy(&written).into_owned();
      }
    }
  };
  let one = "HTTP/1.1 204 No Content\r\n\r\n";
  assert_eq!((written, asked), (format!("{one}{one}"), 2));
}

/// A-722's head at once (main's ruling of 2026-11-20: the edge writes a streamed git service's status and headers once
/// its head is judged, before its body is read, as git's `http-backend` does; a long push's pack decoded after the
/// client's last byte had kept the reply's head unsent past the client's read window). Do: decide a POST of ten body
/// bytes `StatusMode::AtHead`, hand the connection its head and three of the bytes, and step it until it asks for more
/// to read; then the rest, and a reply. Expect: the reply's head written before the body's last byte was read; the
/// whole body taken; the reply's runs after the head, chunked, once.
#[test]
fn an_at_head_routes_reply_head_is_written_before_its_body_is_read() {
  let mut connection = Connection::clear(ROOM);
  let head = b"POST /r.git/git-receive-pack HTTP/1.1\r\nHost: h\r\nContent-Length: 10\r\n\r\nabc";
  connection.receive(head);
  let mut written = Vec::new();
  loop {
    match connection.next_step() {
      Next::Write => written.extend(taken(&mut connection)),
      Next::Decide => connection.decide(Decision::Serve {
        fields: fields(&[("Content-Type", "application/x-git-receive-pack-result")]),
        head_only: false,
        status: StatusMode::AtHead,
        body_room: None,
      }),
      Next::Body(_) => connection.body_taken(),
      Next::Read => break,
      other => panic!("unexpected before the body's end: {other:?}"),
    }
  }
  let head_before_body = String::from_utf8_lossy(&written).into_owned();
  connection.receive(b"defghij");
  let mut ended = false;
  loop {
    match connection.next_step() {
      Next::Write => written.extend(taken(&mut connection)),
      Next::Body(_) => connection.body_taken(),
      Next::BodyEnd => {}
      Next::Reply if !ended => {
        connection.reply(b"0000");
        ended = true;
      }
      Next::Reply => connection.reply_end(),
      Next::Read | Next::Close => break,
      other => panic!("unexpected: {other:?}"),
    }
  }
  assert!(
    head_before_body.starts_with("HTTP/1.1 200 OK\r\n")
      && head_before_body.contains("application/x-git-receive-pack-result"),
    "{head_before_body:?}"
  );
  let reply = String::from_utf8_lossy(&written).into_owned();
  assert_eq!(reply.matches("HTTP/1.1 200 OK").count(), 1, "{reply:?}");
  assert!(reply.ends_with("4\r\n0000\r\n0\r\n\r\n"), "{reply:?}");
}

/// A-722's keepalive while a long pack is read (main's ruling of 2026-11-20: git's `receive.keepAlive` writes while it
/// processes a push, and a proxy should never see a silent connection). Do: decide a POST of ten body bytes
/// `StatusMode::AtHead`, hand it its head and three of the bytes, take them, and pass an interim run while the rest of
/// the body is still to come; then the rest and an empty reply. Expect: the interim run written, chunked after the head,
/// before the body's end; the reply then ended once, its last chunk after it.
#[test]
fn an_at_head_route_writes_an_interim_run_while_its_body_is_read() {
  let mut connection = Connection::clear(ROOM);
  connection
    .receive(b"POST /r.git/git-receive-pack HTTP/1.1\r\nHost: h\r\nContent-Length: 10\r\n\r\nabc");
  let mut written = Vec::new();
  let mut interim_sent = false;
  loop {
    match connection.next_step() {
      Next::Write => written.extend(taken(&mut connection)),
      Next::Decide => connection.decide(Decision::Serve {
        fields: fields(&[("Content-Type", "application/x-git-receive-pack-result")]),
        head_only: false,
        status: StatusMode::AtHead,
        body_room: None,
      }),
      Next::Body(_) => {
        connection.body_taken();
        if !interim_sent {
          connection.interim(b"0005\x01");
          interim_sent = true;
        }
      }
      Next::Read => break,
      other => panic!("unexpected before the body's end: {other:?}"),
    }
  }
  let before_end = String::from_utf8_lossy(&written).into_owned();
  connection.receive(b"defghij");
  loop {
    match connection.next_step() {
      Next::Write => written.extend(taken(&mut connection)),
      Next::Body(_) => connection.body_taken(),
      Next::BodyEnd => {}
      Next::Reply => connection.reply_end(),
      Next::Read | Next::Close => break,
      other => panic!("unexpected: {other:?}"),
    }
  }
  assert!(before_end.ends_with("5\r\n0005\u{1}\r\n"), "{before_end:?}");
  let whole = String::from_utf8_lossy(&written).into_owned();
  assert_eq!(whole.matches("HTTP/1.1 200 OK").count(), 1, "{whole:?}");
  assert!(whole.ends_with("5\r\n0005\u{1}\r\n0\r\n\r\n"), "{whole:?}");
}

/// A-945: Do: send a `POST` with `Expect: 100-continue` and `Content-Length: 4`, deciding it with
/// `Decision::RefuseWithBody` (`503`, plain-text diagnostic body) before any body arrives.
/// Expect: `503 Service Unavailable` with `Content-Length`, `Connection: close`, and the body sent
/// immediately — zero `100 Continue`, zero body read, and a staged close.
#[test]
fn a_refusal_with_body_on_expect_continue_post_answers_before_100_continue() {
  let body = b"repository recovery failed: Unlanded\n";
  let request = post(&["Content-Length: 4", "Expect: 100-continue"], b"");
  let refuse = |_: &Head<'_>| Decision::RefuseWithBody {
    status: Status::SERVICE_UNAVAILABLE,
    fields: fields(&[("Content-Type", "text/plain; charset=utf-8")]),
    body: body.to_vec(),
  };
  let mut connection = Connection::clear(ROOM);
  let seen = drive(
    &mut connection,
    &[&request],
    &Script {
      decision: &refuse,
      reply: &[],
    },
  );
  let expected = format!(
    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
    body.len(),
    String::from_utf8_lossy(body),
  );
  assert_eq!(String::from_utf8(seen.written).unwrap(), expected);
  assert_eq!(
    (seen.staged, seen.drained, seen.bodies.len()),
    (true, true, 0)
  );
  assert_eq!(
    connection.ended(),
    Some(Ended::Refused(Status::SERVICE_UNAVAILABLE))
  );
}

/// A-945: Do: send pipelined `HEAD` followed by `GET` on one HTTP/1.1 connection, both decided with
/// `Decision::RefuseWithBody` (which carries no `head_only` flag; wire-body omission is derived
/// automatically from `Request.head_only`).
/// Expect: `HEAD` answers `503` with `Content-Length: body.len()`, zero body bytes on wire, and
/// keeps the connection alive so the pipelined `GET` receives `503` with the full body.
#[test]
fn a_refusal_with_body_on_head_omits_wire_body_and_keeps_connection() {
  let body = b"repository recovery failed: Unlanded\n";
  let head_req = b"HEAD /r.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: h\r\n\r\n";
  let both = [&head_req[..], GET].concat();
  let refuse = |_: &Head<'_>| Decision::RefuseWithBody {
    status: Status::SERVICE_UNAVAILABLE,
    fields: fields(&[("Content-Type", "text/plain; charset=utf-8")]),
    body: body.to_vec(),
  };
  let mut connection = Connection::clear(ROOM);
  let seen = drive(
    &mut connection,
    &[&both],
    &Script {
      decision: &refuse,
      reply: &[],
    },
  );
  let head_reply = format!(
    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
    body.len(),
  );
  let expected = format!("{head_reply}{head_reply}{}", String::from_utf8_lossy(body));
  assert_eq!(String::from_utf8(seen.written).unwrap(), expected);
  assert_eq!((seen.decided, seen.staged, seen.closed), (2, false, true));
  assert_eq!(connection.ended(), Some(Ended::Peer));
}

/// A-945: Do: send an HTTP/1.0 `GET` decided with `Decision::RefuseWithBody` (`503`, diagnostic body).
/// Expect: `Content-Length`, `Connection: close`, and the full body written, followed by a clean
/// staged close (`Ended::Refused(503)`).
#[test]
fn a_refusal_with_body_on_http_1_0_get_sends_body_and_closes() {
  let body = b"repository recovery failed: Unlanded\n";
  let request = b"GET /r.git/info/refs?service=git-upload-pack HTTP/1.0\r\nHost: h\r\n\r\n";
  let refuse = |_: &Head<'_>| Decision::RefuseWithBody {
    status: Status::SERVICE_UNAVAILABLE,
    fields: fields(&[("Content-Type", "text/plain; charset=utf-8")]),
    body: body.to_vec(),
  };
  let mut connection = Connection::clear(ROOM);
  let seen = drive(
    &mut connection,
    &[request],
    &Script {
      decision: &refuse,
      reply: &[],
    },
  );
  let expected = format!(
    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
    body.len(),
    String::from_utf8_lossy(body),
  );
  assert_eq!(String::from_utf8(seen.written).unwrap(), expected);
  assert_eq!((seen.decided, seen.staged, seen.drained), (1, true, true));
  assert_eq!(
    connection.ended(),
    Some(Ended::Refused(Status::SERVICE_UNAVAILABLE))
  );
}

/// Shape: the exact wire response emitted when an invalid refusal falls back to `500` staged close.
const STAGED_500: &str =
  "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// Asserts that a bodyless refusal with `status` writes `expected` and keeps the connection alive.
fn assert_kept_bodyless_refusal(status: Status, expected: &str) {
  let refuse = |_: &Head<'_>| Decision::RefuseWithBody {
    status,
    fields: Fields::new(),
    body: Vec::new(),
  };
  let mut connection = Connection::clear(ROOM);
  let seen = drive(
    &mut connection,
    &[GET],
    &Script {
      decision: &refuse,
      reply: &[],
    },
  );
  assert_eq!(
    String::from_utf8(seen.written).unwrap(),
    expected,
    "status {status:?}"
  );
  assert_eq!(
    (seen.staged, seen.closed, connection.ended()),
    (false, true, Some(Ended::Peer)),
    "status {status:?}"
  );
}

/// Asserts that deciding `request` with `decision` on a connection with `room` falls back cleanly
/// to `500 Internal Server Error` staged close without serving a second pipelined request.
fn assert_refusal_500_staged(
  request: &[u8],
  room: u64,
  decision: &dyn Fn(&Head<'_>) -> Decision,
  label: &str,
) {
  let mut connection = Connection::clear(room);
  let seen = drive(
    &mut connection,
    &[request],
    &Script {
      decision,
      reply: &[b"SECOND_RESPONSE_BODY"],
    },
  );
  assert_eq!(
    String::from_utf8(seen.written).unwrap(),
    STAGED_500,
    "{label}"
  );
  assert_eq!(
    (seen.decided, seen.staged, seen.drained, connection.ended()),
    (
      1,
      true,
      true,
      Some(Ended::Refused(Status::INTERNAL_SERVER_ERROR)),
    ),
    "{label}"
  );
}

/// Asserts that `1xx` (`Status::CONTINUE`) refusals (empty and non-empty) fall back to `500`
/// staged close on both pipelined `GET+GET` (never serving the second request) and `POST` with
/// `Expect: 100-continue`.
fn assert_1xx_refusal_falls_back_to_500() {
  let pipelined = b"GET /first HTTP/1.1\r\nHost: h\r\n\r\nGET /second HTTP/1.1\r\nHost: h\r\n\r\n";
  let expect_post = post(&["Content-Length: 4", "Expect: 100-continue"], b"");
  for body in [b"".as_slice(), b"refusal".as_slice()] {
    let decide = |head: &Head<'_>| {
      if matches!(
        head.target,
        slates_http::head::Target::Path {
          path: b"/second",
          ..
        }
      ) {
        serve(head)
      } else {
        Decision::RefuseWithBody {
          status: Status::CONTINUE,
          fields: Fields::new(),
          body: body.to_vec(),
        }
      }
    };
    assert_refusal_500_staged(
      pipelined,
      ROOM,
      &decide,
      &format!("1xx pipelined body_len={}", body.len()),
    );
    assert_refusal_500_staged(
      &expect_post,
      ROOM,
      &decide,
      &format!("1xx POST Expect body_len={}", body.len()),
    );
  }
}

/// Asserts that refusal bodies exceeding the connection's `room` fall back to `500` staged close
/// while bodies equal to `room` succeed normally.
fn assert_refusal_body_respects_room() {
  let room = 512_u64;
  let room_usize = usize::try_from(room).unwrap();
  let too_large = |_: &Head<'_>| Decision::RefuseWithBody {
    status: Status::SERVICE_UNAVAILABLE,
    fields: Fields::new(),
    body: vec![b'x'; room_usize + 1],
  };
  assert_refusal_500_staged(GET, room, &too_large, "body.len() > room");

  let exact_fit = |_: &Head<'_>| Decision::RefuseWithBody {
    status: Status::SERVICE_UNAVAILABLE,
    fields: Fields::new(),
    body: vec![b'x'; room_usize],
  };
  let mut connection = Connection::clear(room);
  let seen = drive(
    &mut connection,
    &[GET],
    &Script {
      decision: &exact_fit,
      reply: &[],
    },
  );
  let expected_body = "x".repeat(room_usize);
  assert_eq!(
    String::from_utf8(seen.written).unwrap(),
    format!("HTTP/1.1 503 Service Unavailable\r\nContent-Length: {room}\r\n\r\n{expected_body}")
  );
  assert_eq!(
    (seen.staged, seen.closed, connection.ended()),
    (false, true, Some(Ended::Peer))
  );
}

/// A-945 (RFC 9110 §6.4.1, §8.6, §15.3.6; RFC 9112 §4): Do: send valid bodyless `204`, `304`, and
/// `205` refusals, then send invalid refusals (`100 Continue` empty and non-empty on pipelined
/// `GET+GET` and `POST` `Expect: 100-continue`, non-empty `204`/`205`/`304`, out-of-range status
/// codes `42`/`199`/`600`/`1000`, CRLF/control-byte reasons, and `body.len() > room`).
/// Expect: bodyless `204` and `304` omit `Content-Length` and wire body and keep alive; bodyless
/// `205` emits `Content-Length: 0` with no wire body and keeps alive; every invalid refusal falls
/// back cleanly to `500 Internal Server Error` staged close without writing partial bytes or
/// serving a pipelined second request.
#[test]
fn a_refusal_with_body_omits_forbidden_content_length_and_wire_body() {
  let not_modified = Status {
    code: 304,
    reason: "Not Modified",
  };
  for (status, expected) in [
    (Status::NO_CONTENT, "HTTP/1.1 204 No Content\r\n\r\n"),
    (not_modified, "HTTP/1.1 304 Not Modified\r\n\r\n"),
    (
      RESET_CONTENT,
      "HTTP/1.1 205 Reset Content\r\nContent-Length: 0\r\n\r\n",
    ),
  ] {
    assert_kept_bodyless_refusal(status, expected);
  }
  assert_1xx_refusal_falls_back_to_500();
  let invalid_statuses = [
    (Status::NO_CONTENT, b"non-empty".as_slice()),
    (RESET_CONTENT, b"must not appear on wire".as_slice()),
    (not_modified, b"bogus cl".as_slice()),
    (
      Status {
        code: 42,
        reason: "Weird",
      },
      b"x".as_slice(),
    ),
    (
      Status {
        code: 199,
        reason: "Interim",
      },
      b"".as_slice(),
    ),
    (
      Status {
        code: 600,
        reason: "Over",
      },
      b"x".as_slice(),
    ),
    (
      Status {
        code: 1000,
        reason: "Huge",
      },
      b"x".as_slice(),
    ),
    (
      Status {
        code: 503,
        reason: "Bad\r\nX-Split: 1",
      },
      b"x".as_slice(),
    ),
    (
      Status {
        code: 503,
        reason: "Null\0Byte",
      },
      b"x".as_slice(),
    ),
    (
      Status {
        code: 503,
        reason: "Del\x7fChar",
      },
      b"x".as_slice(),
    ),
  ];
  for (status, body) in invalid_statuses {
    let refuse = |_: &Head<'_>| Decision::RefuseWithBody {
      status,
      fields: Fields::new(),
      body: body.to_vec(),
    };
    assert_refusal_500_staged(GET, ROOM, &refuse, &format!("invalid {status:?}"));
  }
  assert_refusal_body_respects_room();
}

/// A-945 (RFC 9110 §9.3.2; RFC 9112 §6.3 item 1): Do: pipeline `HEAD /first` and `GET /second` on
/// one HTTP/1.1 connection where the site decides both with `Decision::RefuseWithBody` (`HEAD`
/// carrying a 42-byte forged HTTP response as its body, `GET` carrying `"real-second\n"`), and
/// also serve a `HEAD` with `Decision::Serve { head_only: false, .. }`.
/// Expect: `Connection` derives `HEAD` omission strictly from `Request.head_only` — `HEAD /first`
/// emits `Content-Length: 42` with zero wire body bytes and `GET /second` receives `404` +
/// `"real-second\n"` cleanly on the kept connection, and the served `HEAD` omits its body and
/// last chunk.
#[test]
fn a_head_refusal_omits_wire_body_even_when_caller_passes_head_only_false() {
  let pipelined = b"HEAD /first HTTP/1.1\r\nHost: h\r\n\r\nGET /second HTTP/1.1\r\nHost: h\r\n\r\n";
  let forged = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nPWN!";
  let decide = |head: &Head<'_>| {
    if head.method == b"HEAD" {
      Decision::RefuseWithBody {
        status: Status::SERVICE_UNAVAILABLE,
        fields: fields(&[("Content-Type", "text/plain")]),
        body: forged.to_vec(),
      }
    } else {
      Decision::RefuseWithBody {
        status: Status::NOT_FOUND,
        fields: fields(&[("Content-Type", "text/plain")]),
        body: b"real-second\n".to_vec(),
      }
    }
  };
  let mut connection = Connection::clear(ROOM);
  let seen = drive(
    &mut connection,
    &[pipelined],
    &Script {
      decision: &decide,
      reply: &[],
    },
  );
  let expected = format!(
    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n\
     HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 12\r\n\r\nreal-second\n",
    forged.len()
  );
  assert_eq!(String::from_utf8(seen.written).unwrap(), expected);
  assert_eq!((seen.decided, seen.staged, seen.closed), (2, false, true));
  assert_eq!(connection.ended(), Some(Ended::Peer));

  let head_req = b"HEAD /r.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: h\r\n\r\n";
  let serve_unchecked = |_: &Head<'_>| Decision::Serve {
    fields: fields(&[(
      "Content-Type",
      "application/x-git-upload-pack-advertisement",
    )]),
    head_only: false,
    status: StatusMode::Streamed,
    body_room: None,
  };
  let mut served_conn = Connection::clear(ROOM);
  let served_seen = drive(
    &mut served_conn,
    &[head_req],
    &Script {
      decision: &serve_unchecked,
      reply: &RUNS,
    },
  );
  assert_eq!(
    String::from_utf8(served_seen.written).unwrap(),
    served_head("")
  );
}

/// A-945 (RFC 9112 §6.1, §6.3, §9.6, §11.1): Do: decide HTTP/1.1 `GET` requests with
/// `Decision::RefuseWithBody` carrying invalid field bytes/names or duplicate framing/connection
/// headers (`Content-Length`, `Transfer-Encoding`, `Connection`) alongside a non-empty body.
/// Expect: every case falls back cleanly to a `500 Internal Server Error` staged close without
/// leaking any bytes of the refusal head or body.
#[test]
fn a_refusal_with_body_rejects_bad_or_framing_fields_with_500_without_leaking() {
  let expected =
    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
  let bad_cases = [
    ("Content-Type", "text/plain\r\nX-Split: 1"),
    ("Bad Name", "value"),
    ("Content-Length", "99"),
    ("Transfer-Encoding", "chunked"),
    ("Connection", "keep-alive"),
  ];
  for (name, value) in bad_cases {
    let refuse = |_: &Head<'_>| Decision::RefuseWithBody {
      status: Status::SERVICE_UNAVAILABLE,
      fields: fields(&[(name, value)]),
      body: b"should never leak\n".to_vec(),
    };
    let mut connection = Connection::clear(ROOM);
    let seen = drive(
      &mut connection,
      &[GET],
      &Script {
        decision: &refuse,
        reply: &[],
      },
    );
    assert_eq!(
      String::from_utf8(seen.written).unwrap(),
      expected,
      "field {name}: {value:?}"
    );
    assert_eq!(
      (seen.staged, seen.drained, connection.ended()),
      (
        true,
        true,
        Some(Ended::Refused(Status::INTERNAL_SERVER_ERROR))
      ),
      "field {name}: {value:?}"
    );
  }
}

/// A-945 (RFC 9112 §6.3): Do: send pipelined `GET /first` + `GET /second` (and `POST` with
/// `Expect: 100-continue`) where `/first` is decided with `Decision::Serve { head_only: true, .. }`
/// across `StatusMode::Streamed` and `StatusMode::AtHead`.
/// Expect: `Connection::serve` rejects `head_only && !request.head_only` with `500 Internal Server
/// Error` staged close before writing any `100 Continue` or chunked head bytes and without
/// deciding or serving `/second`.
#[test]
fn a_serve_with_head_only_true_on_non_head_request_falls_back_to_500_staged_close() {
  let pipelined = b"GET /first HTTP/1.1\r\nHost: h\r\n\r\nGET /second HTTP/1.1\r\nHost: h\r\n\r\n";
  let expect_post = post(&["Content-Length: 4", "Expect: 100-continue"], b"");
  for mode in [StatusMode::Streamed, StatusMode::AtHead] {
    let decide = |head: &Head<'_>| {
      if matches!(
        head.target,
        slates_http::head::Target::Path {
          path: b"/second",
          ..
        }
      ) {
        serve(head)
      } else {
        Decision::Serve {
          fields: fields(&[("Content-Type", "text/plain")]),
          head_only: true,
          status: mode,
          body_room: None,
        }
      }
    };
    assert_refusal_500_staged(
      pipelined,
      ROOM,
      &decide,
      &format!("non-HEAD Serve(head_only: true) pipelined {mode:?}"),
    );
    assert_refusal_500_staged(
      &expect_post,
      ROOM,
      &decide,
      &format!("non-HEAD Serve(head_only: true) POST Expect {mode:?}"),
    );
  }
}

/// A-945 (RFC 9112 §6.1, §6.3, §9.6): Do: supply edge-owned framing/connection headers
/// (`Content-Length`, `Transfer-Encoding`, `Connection`, mixed case) in both `Decision::Serve`
/// (across `StatusMode::Streamed` and `StatusMode::AtHead`) and `Connection::reply_fields`.
/// Expect: every case falls back cleanly to `500 Internal Server Error` staged close without
/// emitting a `200 OK` head or duplicate framing headers.
#[test]
fn a_served_reply_rejects_edge_owned_framing_fields_with_500_staged_close() {
  let pipelined = b"GET /first HTTP/1.1\r\nHost: h\r\n\r\nGET /second HTTP/1.1\r\nHost: h\r\n\r\n";
  let owned_cases = [
    ("Content-Length", "3"),
    ("cOnTeNt-LeNgTh", "0"),
    ("Transfer-Encoding", "chunked"),
    ("tRaNsFeR-eNcOdInG", "gzip"),
    ("Connection", "keep-alive"),
    ("cOnNeCtIoN", "close"),
  ];
  for (name, value) in owned_cases {
    for mode in [StatusMode::Streamed, StatusMode::AtHead] {
      let decide = |_: &Head<'_>| Decision::Serve {
        fields: fields(&[(name, value)]),
        head_only: false,
        status: mode,
        body_room: None,
      };
      assert_refusal_500_staged(
        pipelined,
        ROOM,
        &decide,
        &format!("Decision::Serve {mode:?} {name}: {value}"),
      );
    }
    assert_eq!(
      served_with_late_fields(fields(&[(name, value)]), false),
      STAGED_500,
      "Connection::reply_fields {name}: {value}"
    );
  }
}

/// Failure injection point for [`drive_at_head_failure`].
#[derive(Clone, Copy)]
enum AtHeadFail {
  /// Rely on framing or gzip decoding failure without calling [`Connection::fail`].
  None,
  /// Call [`Connection::fail`] with this status right after taking a body run.
  OnBody(Status),
  /// Call [`Connection::fail`] with this status right after [`Next::BodyEnd`].
  OnBodyEnd(Status),
}

/// Applies one non-terminal `StatusMode::AtHead` step, returning `true` when the loop should stop.
fn step_at_head_failure(
  connection: &mut Connection,
  request: &mut Option<&[u8]>,
  fail: AtHeadFail,
  seen: &mut Seen,
) -> bool {
  match connection.next_step() {
    Next::Write => seen.written.extend(taken(connection)),
    Next::Read => match request.take() {
      Some(bytes) => connection.receive(bytes),
      None => connection.peer_closed(),
    },
    Next::Decide => connection.decide(Decision::Serve {
      fields: fields(&[("Content-Type", "application/x-git-receive-pack-result")]),
      head_only: false,
      status: StatusMode::AtHead,
      body_room: None,
    }),
    Next::Body(_) => {
      connection.body_taken();
      if let AtHeadFail::OnBody(status) = fail {
        connection.fail(status);
      }
    }
    Next::BodyEnd => {
      if let AtHeadFail::OnBodyEnd(status) = fail {
        connection.fail(status);
      }
    }
    Next::Reply => connection.reply_end(),
    Next::CloseWrite => seen.staged = true,
    Next::Drain => {
      seen.drained = true;
      return true;
    }
    Next::Close => {
      seen.closed = true;
      return true;
    }
  }
  false
}

/// Drives a `StatusMode::AtHead` request with `fail` injection and returns the wire output, seen
/// flags, and terminal reason.
fn drive_at_head_failure(request: &[u8], fail: AtHeadFail) -> (String, Seen, Option<Ended>) {
  let mut connection = Connection::clear(ROOM);
  let mut pending = Some(request);
  let mut seen = Seen::default();
  while !step_at_head_failure(&mut connection, &mut pending, fail, &mut seen) {}
  let wire = String::from_utf8_lossy(&seen.written).into_owned();
  (wire, seen, connection.ended())
}

/// A-945 (RFC 9112 §6.1, §6.3; A-722): Do: fail a `StatusMode::AtHead` request after its `200 OK`
/// response head has already been written across all mid-body failure paths (broken chunked body,
/// HTTP/1.1 `Connection::fail(400)` in `State::Body`, HTTP/1.0 `Connection::fail(400)` in
/// `State::Body`, corrupt gzip in `State::Body`, truncated gzip at `body_end`, valid gzip
/// `Connection::fail(400)` in `State::Body`, and `Connection::fail(500)` at `Next::BodyEnd`).
/// Expect: exact wire output equals the already-started `200 OK` head alone (no second HTTP
/// response head injected into the body), `staged == false`, `closed == true`, and
/// `ended == Some(Ended::Aborted)`.
#[test]
fn an_at_head_mid_body_failure_aborts_without_injecting_second_response_head() {
  let h11_head = "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-receive-pack-result\r\nTransfer-Encoding: chunked\r\n\r\n";
  let h10_head = "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-receive-pack-result\r\nConnection: close\r\n\r\n";
  let valid_gz = gzipped(b"abcd");
  let valid_gz_req = post(
    &[
      "Content-Encoding: gzip",
      &format!("Content-Length: {}", valid_gz.len()),
    ],
    &valid_gz,
  );
  let cases: [(&str, &[u8], AtHeadFail, &str); 7] = [
    (
      "http11_broken_chunked_body",
      b"POST /r.git/git-receive-pack HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\nZZZZ\r\n",
      AtHeadFail::None,
      h11_head,
    ),
    (
      "http11_service_fail_in_body",
      b"POST /r.git/git-receive-pack HTTP/1.1\r\nHost: h\r\nContent-Length: 4\r\n\r\nabcd",
      AtHeadFail::OnBody(Status::BAD_REQUEST),
      h11_head,
    ),
    (
      "http10_service_fail_in_body",
      b"POST /r.git/git-receive-pack HTTP/1.0\r\nHost: h\r\nContent-Length: 4\r\n\r\nabcd",
      AtHeadFail::OnBody(Status::BAD_REQUEST),
      h10_head,
    ),
    (
      "http11_corrupt_gzip_in_body",
      b"POST /r.git/git-receive-pack HTTP/1.1\r\nHost: h\r\nContent-Encoding: gzip\r\nContent-Length: 4\r\n\r\nnotz",
      AtHeadFail::None,
      h11_head,
    ),
    (
      "http11_truncated_gzip_at_body_end",
      b"POST /r.git/git-receive-pack HTTP/1.1\r\nHost: h\r\nContent-Encoding: gzip\r\nContent-Length: 2\r\n\r\n\x1f\x8b",
      AtHeadFail::None,
      h11_head,
    ),
    (
      "http11_gzip_service_fail_in_body",
      &valid_gz_req,
      AtHeadFail::OnBody(Status::BAD_REQUEST),
      h11_head,
    ),
    (
      "http11_service_fail_at_body_end",
      b"POST /r.git/git-receive-pack HTTP/1.1\r\nHost: h\r\nContent-Length: 4\r\n\r\nabcd",
      AtHeadFail::OnBodyEnd(Status::INTERNAL_SERVER_ERROR),
      h11_head,
    ),
  ];
  for (label, request, fail, expected_head) in cases {
    let (wire, seen, ended) = drive_at_head_failure(request, fail);
    assert_eq!(wire, expected_head, "{label}");
    assert_eq!(
      (seen.staged, seen.drained, seen.closed, ended),
      (false, false, true, Some(Ended::Aborted)),
      "{label}"
    );
  }
}

/// A-945 (RFC 9110 §6.4.1, §8.6, §15.3.6; RFC 9112 §4): Do: call `Connection::fail` before a
/// reply starts with invalid statuses (`100 Continue`, out-of-range `600`, CRLF in `reason`) and
/// valid bodyless statuses (`204 No Content`, `304 Not Modified`, `205 Reset Content`).
/// Expect: invalid statuses fall back cleanly to `500 Internal Server Error` staged close; `204`
/// and `304` omit `Content-Length`; `205` emits `Content-Length: 0`.
#[test]
fn connection_fail_validates_status_and_bodyless_framing() {
  let not_modified = Status {
    code: 304,
    reason: "Not Modified",
  };
  let cases = [
    (Status::CONTINUE, STAGED_500, Status::INTERNAL_SERVER_ERROR),
    (
      Status {
        code: 600,
        reason: "Over",
      },
      STAGED_500,
      Status::INTERNAL_SERVER_ERROR,
    ),
    (
      Status {
        code: 503,
        reason: "Bad\r\nX-Injected: 1",
      },
      STAGED_500,
      Status::INTERNAL_SERVER_ERROR,
    ),
    (
      Status::NO_CONTENT,
      "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
      Status::NO_CONTENT,
    ),
    (
      not_modified,
      "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n",
      not_modified,
    ),
    (
      RESET_CONTENT,
      "HTTP/1.1 205 Reset Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
      RESET_CONTENT,
    ),
  ];
  for (status, expected_wire, expected_ended) in cases {
    let (written, ended) = fail_after(0, status);
    assert_eq!(
      String::from_utf8(written).unwrap(),
      expected_wire,
      "status {status:?}"
    );
    assert_eq!(
      ended,
      Some(Ended::Refused(expected_ended)),
      "status {status:?}"
    );
  }
}

/// What a TLS refusal driver observed on both client and server ends.
#[derive(Debug, Default)]
struct TlsSeen {
  /// Plaintext bytes decrypted by the rustls client.
  plaintext: Vec<u8>,
  /// Whether the client received a clean TLS `close_notify` from the server.
  peer_closed: bool,
  /// How many request heads the server decided.
  decided: usize,
  /// Whether the server entered staged close (`Next::CloseWrite`).
  staged: bool,
  /// Whether the server entered `Next::Drain`.
  drained: bool,
  /// Whether the server reached `Next::Close`.
  closed: bool,
}

/// Feeds server ciphertext `bytes` into `client`, draining decrypted plaintext and recording TLS
/// `close_notify`.
fn feed_tls_to_client(client: &mut ClientConnection, bytes: &[u8], seen: &mut TlsSeen) {
  let mut rest = bytes;
  while !rest.is_empty() {
    client.read_tls(&mut rest).unwrap();
    let io_state = client.process_new_packets().unwrap();
    if io_state.peer_has_closed() {
      seen.peer_closed = true;
    }
    let mut chunk = [0u8; 4096];
    while let Ok(count @ 1..) = client.reader().read(&mut chunk) {
      seen.plaintext.extend_from_slice(&chunk[..count]);
    }
  }
}

/// Flushes client TLS records into `connection`, sending `close_notify` once idle when requested.
fn flush_client_to_connection(
  client: &mut ClientConnection,
  connection: &mut Connection,
  close_when_idle: bool,
  sent_close: &mut bool,
) {
  if !client.is_handshaking() && !client.wants_write() && close_when_idle && !*sent_close {
    client.send_close_notify();
    *sent_close = true;
  }
  let mut bytes = Vec::new();
  while client.wants_write() {
    client.write_tls(&mut bytes).unwrap();
  }
  if bytes.is_empty() {
    connection.peer_closed();
  } else {
    connection.receive(&bytes);
  }
}

/// Drives a `Connection::tls` + `HttpsSession` exchange for `request` using `decide`.
fn drive_tls_refusal(
  request: &[u8],
  decide: &dyn Fn(&Head<'_>) -> Decision,
  close_when_idle: bool,
) -> (TlsSeen, Option<Ended>) {
  let (identity, mut client) = tls_pair();
  let session = HttpsSession::new(identity.connection().unwrap());
  let mut connection = Connection::tls(session, ROOM);
  client.writer().write_all(request).unwrap();
  let (mut seen, mut sent_close) = (TlsSeen::default(), false);
  loop {
    match connection.next_step() {
      Next::Write => feed_tls_to_client(&mut client, &taken(&mut connection), &mut seen),
      Next::Read => {
        flush_client_to_connection(
          &mut client,
          &mut connection,
          close_when_idle,
          &mut sent_close,
        );
      }
      Next::Decide => {
        let decision = decide(&connection.head().unwrap());
        seen.decided += 1;
        connection.decide(decision);
      }
      Next::CloseWrite => seen.staged = true,
      Next::Drain => {
        seen.drained = true;
        return (seen, connection.ended());
      }
      Next::Close => {
        seen.closed = true;
        return (seen, connection.ended());
      }
      other => panic!("unexpected TLS step: {other:?}"),
    }
  }
}

/// A-945: Do: drive `Connection::tls` + `HttpsSession` with `Decision::RefuseWithBody` on (1) a
/// `POST` with `Expect: 100-continue` and `Content-Length: 4` without sending body bytes, and (2)
/// pipelined `HEAD /first` + `GET /second` keep-alive over TLS.
/// Expect: (1) the client decrypts `503` + body immediately (no `100 Continue`) followed by a
/// clean TLS `close_notify` and staged close; (2) the client decrypts `HEAD` headers without wire
/// body followed by `GET` headers + body on the kept TLS connection until client `close_notify`.
#[test]
fn a_refusal_with_body_works_over_tls_for_expect_continue_and_pipelined_head_get() {
  let body = b"repository recovery failed: Unlanded\n";
  let refuse = |_: &Head<'_>| Decision::RefuseWithBody {
    status: Status::SERVICE_UNAVAILABLE,
    fields: fields(&[("Content-Type", "text/plain; charset=utf-8")]),
    body: body.to_vec(),
  };

  let expect_post = post(&["Content-Length: 4", "Expect: 100-continue"], b"");
  let (post_seen, post_ended) = drive_tls_refusal(&expect_post, &refuse, false);
  let expected_post = format!(
    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain; charset=utf-8\r\n\
     Content-Length: {}\r\nConnection: close\r\n\r\n{}",
    body.len(),
    String::from_utf8_lossy(body),
  );
  assert_eq!(
    String::from_utf8(post_seen.plaintext).unwrap(),
    expected_post
  );
  assert_eq!(
    (
      post_seen.peer_closed,
      post_seen.decided,
      post_seen.staged,
      post_seen.drained,
      post_ended,
    ),
    (
      true,
      1,
      true,
      true,
      Some(Ended::Refused(Status::SERVICE_UNAVAILABLE)),
    )
  );

  let pipelined = b"HEAD /first HTTP/1.1\r\nHost: localhost\r\n\r\nGET /second HTTP/1.1\r\nHost: localhost\r\n\r\n";
  let (pipe_seen, pipe_ended) = drive_tls_refusal(pipelined, &refuse, true);
  let head_reply = format!(
    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain; charset=utf-8\r\n\
     Content-Length: {}\r\n\r\n",
    body.len(),
  );
  let expected_pipe = format!("{head_reply}{head_reply}{}", String::from_utf8_lossy(body));
  assert_eq!(
    String::from_utf8(pipe_seen.plaintext).unwrap(),
    expected_pipe
  );
  assert_eq!(
    (
      pipe_seen.peer_closed,
      pipe_seen.decided,
      pipe_seen.staged,
      pipe_seen.closed,
      pipe_ended,
    ),
    (false, 2, false, true, Some(Ended::Peer))
  );
}

/// Builds a gzipped `POST` request to `path` carrying `payload` with `Content-Length`.
fn gzip_post(path: &str, payload: &[u8]) -> Vec<u8> {
  let compressed = gzipped(payload);
  let mut req = format!(
    "POST {path} HTTP/1.1\r\nHost: h\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
    compressed.len()
  )
  .into_bytes();
  req.extend_from_slice(&compressed);
  req
}

/// Builds a chunked gzipped `POST` request with a trailing header block of `trailer_len` bytes.
fn chunked_gzip_with_trailer(payload: &[u8], trailer_len: usize) -> Vec<u8> {
  let compressed = gzipped(payload);
  let mut body = format!("{:x}\r\n", compressed.len()).into_bytes();
  body.extend_from_slice(&compressed);
  body.extend_from_slice(b"\r\n0\r\n");
  let value = "t".repeat(trailer_len);
  body.extend_from_slice(format!("X-Trailer: {value}\r\n\r\n").as_bytes());
  post(
    &["Transfer-Encoding: chunked", "Content-Encoding: gzip"],
    &body,
  )
}

/// Drives a gzipped request through `Connection::clear(conn_room)` with `status` and `body_room`.
fn run_gzip_with_body_room(
  conn_room: u64,
  body_room: Option<u64>,
  status: StatusMode,
  raw_request: &[u8],
) -> (Seen, Option<Ended>) {
  let mut connection = Connection::clear(conn_room);
  let decide = |_: &Head<'_>| Decision::Serve {
    fields: fields(&[("Content-Type", "application/x-git-upload-pack-result")]),
    head_only: false,
    status,
    body_room,
  };
  let pieces: Vec<&[u8]> = raw_request.chunks(4096).collect();
  let seen = drive(
    &mut connection,
    &pieces,
    &Script {
      decision: &decide,
      reply: &RUNS,
    },
  );
  (seen, connection.ended())
}

/// A-948: Do send a 300 KiB gzipped `POST` against a 256 KiB connection room with
/// `body_room: Some(512 KiB)`, then exceed `body_room` under both `StatusMode::AfterBody` and
/// `StatusMode::AtHead`, and verify a tighter `body_room: Some(64 KiB)` refuses a 100 KiB body.
/// Expect: 300 KiB inflates and completes cleanly; exceeding `body_room` returns `413` staged
/// close under `AfterBody` and `Ended::Aborted` with only the initial `200 OK` head under `AtHead`;
/// tighter `body_room < self.room` enforces the tighter limit.
#[test]
fn a948_body_room_admits_wide_gzip_and_enforces_upper_and_tighter_bounds() {
  let conn_room: u64 = 256 << 10;
  let wide_room: u64 = 512 << 10;
  let payload: Vec<u8> = (0usize..(300 << 10))
    .map(|idx| u8::try_from(idx % 251).expect("mod 251 fits in u8"))
    .collect();
  let req = gzip_post("/r.git/git-upload-pack", &payload);

  // Within `body_room: Some(512 KiB)` past `conn_room` (256 KiB): succeeds whole.
  let (ok_seen, ok_ended) =
    run_gzip_with_body_room(conn_room, Some(wide_room), StatusMode::AtHead, &req);
  assert_eq!(ok_seen.bodies, vec![payload]);
  assert_eq!(ok_ended, Some(Ended::Peer));
  assert!(ok_seen.written.starts_with(b"HTTP/1.1 200 OK\r\n"));

  // Exceeding `body_room: Some(512 KiB)` under `AfterBody`: staged `413 Content Too Large`.
  let over_payload =
    vec![b'a'; usize::try_from(wide_room).expect("wide_room fits in usize") + 1024];
  let over_req = gzip_post("/r.git/git-upload-pack", &over_payload);
  let (ab_seen, ab_ended) =
    run_gzip_with_body_room(conn_room, Some(wide_room), StatusMode::AfterBody, &over_req);
  assert!(
    ab_seen
      .written
      .starts_with(b"HTTP/1.1 413 Content Too Large\r\n")
  );
  assert_eq!(
    (ab_seen.staged, ab_seen.drained, ab_ended),
    (true, true, Some(Ended::Refused(Status::CONTENT_TOO_LARGE)))
  );

  // Exceeding `body_room: Some(512 KiB)` under `AtHead`: `Ended::Aborted` with no second HTTP head.
  let (ah_seen, ah_ended) =
    run_gzip_with_body_room(conn_room, Some(wide_room), StatusMode::AtHead, &over_req);
  let written = String::from_utf8_lossy(&ah_seen.written);
  assert_eq!(written.matches("HTTP/1.1 ").count(), 1, "{written}");
  assert_eq!(ah_ended, Some(Ended::Aborted));

  // Tighter `body_room` (`64 KiB` < `conn_room` `256 KiB`) refuses a 100 KiB gzip body.
  let tight_payload = vec![b'z'; 100 << 10];
  let tight_req = gzip_post("/r.git/git-upload-pack", &tight_payload);
  let (tight_seen, tight_ended) =
    run_gzip_with_body_room(conn_room, Some(64 << 10), StatusMode::AfterBody, &tight_req);
  assert!(
    tight_seen
      .written
      .starts_with(b"HTTP/1.1 413 Content Too Large\r\n")
  );
  assert_eq!(tight_ended, Some(Ended::Refused(Status::CONTENT_TOO_LARGE)));
}

/// A-948: Do (1) send a chunked gzip request with `body_room: Some(512 KiB)` whose trailer
/// exceeds `self.room` (`1 KiB`), and (2) send two keep-alive gzipped requests where the first
/// has `body_room: Some(512 KiB)` (300 KiB body) and the second has `body_room: None` (300 KiB
/// body against `conn_room = 256 KiB`). Expect: (1) chunked trailer is still refused at `self.room`
/// (`431` `Status::FIELDS_TOO_LARGE`), and (2) the first request succeeds while the second keep-alive
/// request is refused `413` at `self.room` (zero leakage of `body_room` across keep-alive requests).
#[test]
fn a948_body_room_keeps_trailers_and_next_keepalive_request_at_connection_room() {
  let trailer_req = chunked_gzip_with_trailer(b"hello", 1500);
  let (tr_seen, tr_ended) =
    run_gzip_with_body_room(1024, Some(512 << 10), StatusMode::AfterBody, &trailer_req);
  assert!(
    tr_seen
      .written
      .starts_with(b"HTTP/1.1 431 Request Header Fields Too Large\r\n"),
    "{}",
    String::from_utf8_lossy(&tr_seen.written)
  );
  assert_eq!(tr_ended, Some(Ended::Refused(Status::FIELDS_TOO_LARGE)));

  let conn_room: u64 = 256 << 10;
  let wide_room: u64 = 512 << 10;
  let payload: Vec<u8> = (0usize..(300 << 10))
    .map(|idx| u8::try_from(idx % 239).expect("mod 239 fits in u8"))
    .collect();
  let mut wire = gzip_post("/wide", &payload);
  wire.extend_from_slice(&gzip_post("/default", &payload));
  let mut connection = Connection::clear(conn_room);
  let decide = |head: &Head<'_>| {
    let body_room = matches!(
      head.target,
      slates_http::head::Target::Path { path: b"/wide", .. }
    )
    .then_some(wide_room);
    Decision::Serve {
      fields: fields(&[("Content-Type", "application/octet-stream")]),
      head_only: false,
      status: StatusMode::AfterBody,
      body_room,
    }
  };
  let pieces: Vec<&[u8]> = wire.chunks(4096).collect();
  let seen = drive(
    &mut connection,
    &pieces,
    &Script {
      decision: &decide,
      reply: &RUNS,
    },
  );
  assert_eq!(seen.decided, 2);
  assert_eq!(seen.bodies, vec![payload]);
  let written = String::from_utf8_lossy(&seen.written);
  assert!(written.starts_with("HTTP/1.1 200 OK\r\n"), "{written}");
  assert!(
    written.contains("HTTP/1.1 413 Content Too Large\r\n"),
    "{written}"
  );
  assert_eq!(
    connection.ended(),
    Some(Ended::Refused(Status::CONTENT_TOO_LARGE))
  );
}

/// Drives a connection head to `Next::Read` for its body with `body_room` and `status`.
fn decide_gzip_head(
  connection: &mut Connection,
  head_bytes: &[u8],
  body_room: Option<u64>,
  status: StatusMode,
) {
  connection.receive(head_bytes);
  loop {
    match connection.next_step() {
      Next::Write => {
        let _ = taken(connection);
      }
      Next::Decide => connection.decide(Decision::Serve {
        fields: fields(&[("Content-Type", "application/x-git-upload-pack-result")]),
        head_only: false,
        status,
        body_room,
      }),
      Next::Read => return,
      other => panic!("unexpected step during head: {other:?}"),
    }
  }
}

/// Drives a decided gzip connection's body to `Next::BodyEnd`, charging each slice against
/// `live_budget` when given and asserting every slice is `<= STEP_BYTES`. Returns `(total, max_slice, slices)`.
fn drain_bounded_gzip_body(
  connection: &mut Connection,
  body_bytes: &[u8],
  mut live_budget: Option<&mut u64>,
) -> (usize, usize, usize) {
  use slates_http::gzip::STEP_BYTES;
  connection.receive(body_bytes);
  let (mut total, mut max_slice, mut slices) = (0usize, 0usize, 0usize);
  loop {
    match connection.next_step() {
      Next::Write => {
        let _ = taken(connection);
      }
      Next::Body(run) => {
        assert!(!run.is_empty());
        assert!(run.len() <= STEP_BYTES);
        if let Some(budget) = live_budget.as_deref_mut() {
          *budget = budget
            .checked_sub(u64::try_from(run.len()).unwrap())
            .expect("slice fits in live budget");
        }
        max_slice = max_slice.max(run.len());
        total += run.len();
        slices += 1;
        connection.body_taken();
      }
      Next::BodyEnd => return (total, max_slice, slices),
      other => panic!("unexpected bounded gzip step: {other:?}"),
    }
  }
}

/// A-948: Do send (1) a 16 MiB gzip stream of zeros under `body_room = Some(64 MiB)` and (2) two
/// concurrent seats sharing a 1 MiB live budget where Seat 1 fills 100% of the budget before Seat 2
/// steps its 1 MiB gzipped body. Expect: (1) every `Next::Body` slice from `Connection::next_step`
/// is `<= slates_http::gzip::STEP_BYTES` (32 KiB) while delivering all 16 MiB, and (2) Seat 2
/// inflates at most `STEP_BYTES` (32 KiB) uncharged before `fail(413)` aborts it.
#[test]
fn a948_connection_gunzip_streams_in_step_bytes_slices_and_bounds_concurrent_seats() {
  use slates_http::gzip::STEP_BYTES;

  let conn_room: u64 = 256 << 10;
  let bomb_total = 16usize << 20;
  let bomb_req = gzip_post("/r.git/git-upload-pack", &vec![0u8; bomb_total]);
  let head_end = bomb_req.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
  let mut conn = Connection::clear(conn_room);
  decide_gzip_head(
    &mut conn,
    &bomb_req[..head_end],
    Some(64 << 20),
    StatusMode::AtHead,
  );
  let (total_seen, max_slice, slices) =
    drain_bounded_gzip_body(&mut conn, &bomb_req[head_end..], None);
  assert_eq!(total_seen, bomb_total);
  assert!(max_slice <= STEP_BYTES);
  assert!(slices >= bomb_total / STEP_BYTES);

  // Two concurrent seats sharing a 1 MiB live budget: both snapshot `body_room = Some(1 MiB)`.
  let shared_room: u64 = 1 << 20;
  let one_mib_req = gzip_post("/r.git/git-upload-pack", &vec![0u8; 1 << 20]);
  let one_head = one_mib_req
    .windows(4)
    .position(|w| w == b"\r\n\r\n")
    .unwrap()
    + 4;
  let mut seat1 = Connection::clear(conn_room);
  let mut seat2 = Connection::clear(conn_room);
  decide_gzip_head(
    &mut seat1,
    &one_mib_req[..one_head],
    Some(shared_room),
    StatusMode::AtHead,
  );
  decide_gzip_head(
    &mut seat2,
    &one_mib_req[..one_head],
    Some(shared_room),
    StatusMode::AtHead,
  );

  let mut live_budget = shared_room;
  let _ = drain_bounded_gzip_body(&mut seat1, &one_mib_req[one_head..], Some(&mut live_budget));
  assert_eq!(live_budget, 0);

  seat2.receive(&one_mib_req[one_head..]);
  let seat2_uncharged = match seat2.next_step() {
    Next::Body(run) => {
      let len = run.len();
      seat2.fail(Status::CONTENT_TOO_LARGE);
      len
    }
    other => panic!("expected bounded first slice on seat2, got {other:?}"),
  };
  assert!(
    seat2_uncharged <= STEP_BYTES,
    "seat2 inflated {seat2_uncharged} B uncharged (> {STEP_BYTES} B)"
  );
  assert_eq!(seat2.next_step(), Next::Close);
  assert_eq!(seat2.ended(), Some(Ended::Aborted));
}

/// Asserts a gzip request with `raw_gz` is refused with `expected_status` under `AfterBody` and
/// `Ended::Aborted` (single `HTTP/1.1 ` head) under `AtHead`.
fn assert_gzip_refused_in_both_modes(
  conn_room: u64,
  body_room: u64,
  raw_gz: &[u8],
  expected_status: Status,
  expected_head: &[u8],
) {
  let req = post(
    &[
      &format!("Content-Length: {}", raw_gz.len()),
      "Content-Encoding: gzip",
    ],
    raw_gz,
  );
  let (ab_seen, ab_end) =
    run_gzip_with_body_room(conn_room, Some(body_room), StatusMode::AfterBody, &req);
  assert!(ab_seen.written.starts_with(expected_head));
  assert_eq!(ab_end, Some(Ended::Refused(expected_status)));
  let (ah_seen, ah_end) =
    run_gzip_with_body_room(conn_room, Some(body_room), StatusMode::AtHead, &req);
  assert_eq!(
    String::from_utf8_lossy(&ah_seen.written)
      .matches("HTTP/1.1 ")
      .count(),
    1
  );
  assert_eq!(ah_end, Some(Ended::Aborted));
}

/// A-948: Do send (1) an exact-fit (`len == body_room`) multi-member gzip request, (2) a
/// `len == body_room + 1` request, and (3) truncated and corrupt-CRC gzip requests at `body_eof`
/// under both `StatusMode::AfterBody` and `StatusMode::AtHead`. Expect: exact-fit multi-member
/// succeeds whole; `body_room + 1` returns `413` under `AfterBody` and `Ended::Aborted` under
/// `AtHead`; truncated and corrupt-CRC return `400` under `AfterBody` and `Ended::Aborted` under
/// `AtHead`.
#[test]
fn a948_connection_gunzip_exact_fit_multi_member_plus_one_and_eof_corruption() {
  let conn_room: u64 = 256 << 10;
  let body_room: u64 = 70 << 10;
  let first_part = vec![b'a'; 40 << 10];
  let second_part = vec![b'b'; 30 << 10];
  let mut multi_gz = gzipped(&first_part);
  multi_gz.extend_from_slice(&gzipped(&second_part));
  multi_gz.extend_from_slice(&gzipped(b""));
  let multi_req = post(
    &[
      &format!("Content-Length: {}", multi_gz.len()),
      "Content-Encoding: gzip",
    ],
    &multi_gz,
  );
  let (ok_seen, ok_ended) = run_gzip_with_body_room(
    conn_room,
    Some(body_room),
    StatusMode::AfterBody,
    &multi_req,
  );
  let expected = [first_part.as_slice(), second_part.as_slice()].concat();
  assert_eq!(ok_seen.bodies, vec![expected]);
  assert_eq!(ok_ended, Some(Ended::Peer));

  let mut over_gz = multi_gz.clone();
  over_gz.extend_from_slice(&gzipped(b"X"));
  assert_gzip_refused_in_both_modes(
    conn_room,
    body_room,
    &over_gz,
    Status::CONTENT_TOO_LARGE,
    b"HTTP/1.1 413 Content Too Large\r\n",
  );

  let single_gz = gzipped(&vec![b'c'; usize::try_from(body_room).unwrap()]);
  let mut corrupt_crc = single_gz.clone();
  let crc_idx = corrupt_crc.len() - 8;
  corrupt_crc[crc_idx] ^= 0xff;
  let truncated = &single_gz[..single_gz.len() - 3];
  for bad_gz in [corrupt_crc.as_slice(), truncated] {
    assert_gzip_refused_in_both_modes(
      conn_room,
      body_room,
      bad_gz,
      Status::BAD_REQUEST,
      b"HTTP/1.1 400 Bad Request\r\n",
    );
  }
}

/// Drives one cleartext keep-alive request through `Decision::ServeFixed` + `begin_fixed_head` +
/// `finish_fixed_write`, returning `(head_wire, send_body)`.
fn serve_fixed_clear_once(
  connection: &mut Connection,
  request: &[u8],
  status: Status,
  fields: Fields,
  body: &[u8],
) -> (String, bool) {
  connection.receive(request);
  assert_eq!(connection.next_step(), Next::Decide);
  let head_only = connection.head().expect("parsed head").method == b"HEAD";
  let length = u64::try_from(body.len()).unwrap();
  connection.decide(Decision::ServeFixed {
    status,
    fields,
    head_only,
    length,
  });
  assert_eq!(connection.next_step(), Next::Reply);
  let fixed = connection.begin_fixed_head().expect("fixed head");
  let wire = String::from_utf8(fixed.head.to_vec()).unwrap();
  let send_body = fixed.send_body;
  let body_written = if send_body { body.len() } else { 0 };
  assert!(connection.admit_fixed_chunk(body_written));
  assert!(connection.finish_fixed_write());
  (wire, send_body)
}

/// Pumps decrypted TLS plaintext from `server` into `client` and appends to `plaintext`.
fn pump_tls_output(
  server: &mut Connection,
  client: &mut ClientConnection,
  plaintext: &mut Vec<u8>,
) {
  let mut bytes = server.output();
  while !bytes.is_empty() {
    let read = client.read_tls(&mut bytes).unwrap();
    if read == 0 {
      break;
    }
    let _ = client.process_new_packets().unwrap();
    let mut buf = [0u8; 4096];
    while let Ok(n) = client.reader().read(&mut buf) {
      if n == 0 {
        break;
      }
      plaintext.extend_from_slice(&buf[..n]);
    }
  }
  server.written();
}

/// Flushes pending client TLS records into `server`.
fn flush_tls_client(client: &mut ClientConnection, server: &mut Connection) {
  let mut buf = Vec::new();
  while client.wants_write() {
    client.write_tls(&mut buf).unwrap();
  }
  if !buf.is_empty() {
    server.receive(&buf);
  }
}

/// Decides one TLS fixed-length request on `server`.
fn decide_tls_fixed(server: &mut Connection, body_len: usize) {
  let head_only = server.head().expect("tls head").method == b"HEAD";
  let fields = vec![(b"Content-Type".to_vec(), b"text/plain".to_vec())];
  let decision = if !server.has_request_body() {
    Decision::ServeFixed {
      status: Status::OK,
      fields,
      head_only,
      length: u64::try_from(body_len).unwrap(),
    }
  } else {
    Decision::Serve {
      fields,
      head_only: false,
      status: StatusMode::Streamed,
      body_room: None,
    }
  };
  server.decide(decision);
}

/// Drives a sequence of TLS requests through `Decision::ServeFixed` or `reply_length`, returning
/// decrypted plaintext received by the client.
fn drive_tls_fixed(requests: &[&[u8]], bodies: &[&[u8]]) -> String {
  let (server_id, mut client) = tls_pair();
  let mut server = Connection::tls(HttpsSession::new(server_id.connection().unwrap()), ROOM);
  let mut plaintext = Vec::new();
  let mut idx = 0usize;
  let mut sent_req = false;
  loop {
    flush_tls_client(&mut client, &mut server);
    match server.next_step() {
      Next::Write => pump_tls_output(&mut server, &mut client, &mut plaintext),
      Next::Read if !client.is_handshaking() && !sent_req => {
        if let Some(req) = requests.get(idx) {
          client.writer().write_all(req).unwrap();
          sent_req = true;
        } else {
          client.send_close_notify();
          flush_tls_client(&mut client, &mut server);
          server.peer_closed();
        }
      }
      Next::Read | Next::BodyEnd => {}
      Next::Decide => decide_tls_fixed(&mut server, bodies[idx].len()),
      Next::Body(_) => server.body_taken(),
      Next::Reply => {
        let body = bodies[idx];
        server.reply_length(u64::try_from(body.len()).unwrap());
        server.reply(body);
        server.reply_end();
        idx += 1;
        sent_req = false;
      }
      Next::Close => break,
      other => panic!("unexpected tls step: {other:?}"),
    }
  }
  String::from_utf8(plaintext).unwrap()
}

/// Verifies invalid `Decision::ServeFixed` calls fall back cleanly to staged `500`.
fn assert_invalid_serve_fixed_refused() {
  for (req, status, fields, len) in [
    (
      b"POST /p HTTP/1.1\r\nHost: h\r\nContent-Length: 1\r\n\r\nx".as_slice(),
      Status::OK,
      Fields::new(),
      1u64,
    ),
    (
      b"GET /n HTTP/1.1\r\nHost: h\r\n\r\n".as_slice(),
      Status::NO_CONTENT,
      Fields::new(),
      1u64,
    ),
    (
      b"GET /f HTTP/1.1\r\nHost: h\r\n\r\n".as_slice(),
      Status::OK,
      vec![(b"Content-Length".to_vec(), b"1".to_vec())],
      1u64,
    ),
  ] {
    let mut bad = Connection::clear(ROOM);
    bad.receive(req);
    assert_eq!(bad.next_step(), Next::Decide);
    bad.decide(Decision::ServeFixed {
      status,
      fields,
      head_only: false,
      length: len,
    });
    assert_eq!(bad.next_step(), Next::Write);
    assert_eq!(
      String::from_utf8(bad.output().to_vec()).unwrap(),
      STAGED_500
    );
    assert_eq!(
      bad.ended(),
      Some(Ended::Refused(Status::INTERNAL_SERVER_ERROR))
    );
  }
}

/// Verifies cleartext `finish_fixed_write` aborts on short writes without emitting a second head.
fn assert_fixed_short_write_aborts() {
  let mut short = Connection::clear(ROOM);
  short.receive(b"GET /s HTTP/1.1\r\nHost: h\r\n\r\n");
  assert_eq!(short.next_step(), Next::Decide);
  short.decide(Decision::ServeFixed {
    status: Status::OK,
    fields: Fields::new(),
    head_only: false,
    length: 5,
  });
  assert_eq!(short.next_step(), Next::Reply);
  assert!(short.begin_fixed_head().is_some());
  assert!(short.admit_fixed_chunk(3));
  assert!(!short.finish_fixed_write());
  assert_eq!(short.next_step(), Next::Close);
  assert_eq!(short.ended(), Some(Ended::Aborted));
}

/// Wall 1 & Wall 2 (RFC 9110 §8.6, §9.3.2; RFC 9112 §6.3): Do: drive `Decision::ServeFixed`,
/// `begin_fixed_head`, `finish_fixed_write`, `reply_length`, and `release_idle_buffers` across
/// cleartext keep-alive (`GET` + `HEAD` + `204` + `Connection: close`), TLS keep-alive (`HEAD` +
/// `GET` + `POST`), invalid-input guards, and short/over-write abort checks.
/// Expect: exact `Content-Length` framing (no chunked encoding), `HEAD` omits wire body, `204`
/// omits `Content-Length`, `Connection: close` ends cleanly, TLS frames fixed bodies cleanly,
/// invalid decisions fall back to `500`, and length mismatches abort with `Ended::Aborted`.
#[test]
fn fixed_body_cleartext_and_tls_framing_honors_keepalive_head_close_and_aborts() {
  let mut conn = Connection::clear(ROOM);
  let (h1, send1) = serve_fixed_clear_once(
    &mut conn,
    b"GET /a HTTP/1.1\r\nHost: h\r\n\r\n",
    Status::OK,
    vec![(b"Content-Type".to_vec(), b"text/plain".to_vec())],
    b"hello",
  );
  assert_eq!(
    (h1.as_str(), send1),
    (
      "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n\r\n",
      true
    )
  );
  conn.release_idle_buffers();
  let (h2, send2) = serve_fixed_clear_once(
    &mut conn,
    b"HEAD /b HTTP/1.1\r\nHost: h\r\n\r\n",
    Status::OK,
    vec![(b"Content-Type".to_vec(), b"text/plain".to_vec())],
    b"ninebytes",
  );
  assert_eq!(
    (h2.as_str(), send2),
    (
      "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 9\r\n\r\n",
      false
    )
  );
  let (h3, send3) = serve_fixed_clear_once(
    &mut conn,
    b"GET /empty HTTP/1.1\r\nHost: h\r\n\r\n",
    Status::NO_CONTENT,
    Fields::new(),
    b"",
  );
  assert_eq!(
    (h3.as_str(), send3),
    ("HTTP/1.1 204 No Content\r\n\r\n", false)
  );
  let (h4, send4) = serve_fixed_clear_once(
    &mut conn,
    b"GET /c HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n",
    Status::OK,
    Fields::new(),
    b"bye",
  );
  assert_eq!(
    (h4.as_str(), send4),
    (
      "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n",
      true
    )
  );
  assert_eq!(conn.next_step(), Next::Close);
  assert_eq!(conn.ended(), Some(Ended::Completed));

  assert_fixed_short_write_aborts();
  assert_invalid_serve_fixed_refused();

  let tls_wire = drive_tls_fixed(
    &[
      b"HEAD /a HTTP/1.1\r\nHost: localhost\r\n\r\n",
      b"GET /b HTTP/1.1\r\nHost: localhost\r\n\r\n",
      b"POST /c HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\nok",
    ],
    &[b"hidden", b"alpha", b"omega!"],
  );
  let expected_tls = concat!(
    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 6\r\n\r\n",
    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n\r\nalpha",
    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 6\r\n\r\nomega!",
  );
  assert_eq!(tls_wire, expected_tls);
}

/// Wall 1 (`StatusMode::AtHead` compatibility): Do: decide a POST with `StatusMode::AtHead`
/// (emitting the chunked `200 OK` head before the body), finish reading the body, call
/// `reply_length`, and query `can_begin_fixed_head`.
/// Expect: `can_begin_fixed_head()` is `false` and `begin_fixed_head()` is `None` because the
/// chunked head was already sent, and `reply()` + `reply_end()` finish with valid chunked framing
/// (`5\r\nhello\r\n0\r\n\r\n`) and `Ended::Completed`.
#[test]
fn at_head_reply_ignores_late_fixed_length_and_stays_chunked() {
  let mut conn = Connection::clear(ROOM);
  conn
    .receive(b"POST /cold HTTP/1.1\r\nHost: h\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi");
  assert_eq!(conn.next_step(), Next::Decide);
  conn.decide(Decision::Serve {
    fields: vec![(b"Content-Type".to_vec(), b"text/plain".to_vec())],
    head_only: false,
    status: StatusMode::AtHead,
    body_room: None,
  });
  let mut wire = Vec::new();
  assert_eq!(conn.next_step(), Next::Write);
  wire.extend_from_slice(conn.output());
  conn.written();
  let body_step = conn.next_step() == Next::Body(b"hi");
  conn.body_taken();
  let end_step = conn.next_step() == Next::BodyEnd;
  let reply_step = conn.next_step() == Next::Reply;
  conn.reply_length(5);
  let fixed_blocked = !conn.can_begin_fixed_head() && conn.begin_fixed_head().is_none();
  conn.reply(b"hello");
  conn.reply_end();
  let write_step = conn.next_step() == Next::Write;
  wire.extend_from_slice(conn.output());
  conn.written();
  assert_eq!(
    (
      body_step,
      end_step,
      reply_step,
      fixed_blocked,
      write_step,
      conn.next_step() == Next::Close,
      conn.ended(),
      String::from_utf8(wire).unwrap().as_str(),
    ),
    (
      true,
      true,
      true,
      true,
      true,
      true,
      Some(Ended::Completed),
      "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
       5\r\nhello\r\n0\r\n\r\n",
    )
  );
}

/// R1 P2: Do: query `Connection::request_body_buffered()` across bodyless GET, `Content-Length: 0`,
/// headers-only POST, partial fixed POST, complete fixed POST, pipelined fixed POST, chunked POST
/// (even with `0\r\n\r\n` already buffered), and outside `Next::Decide`.
/// Expect: `true` strictly for bodyless and complete fixed-length bodies in `Next::Decide`, and
/// `false` for incomplete fixed bodies, chunked bodies, and non-`Decide` states.
#[test]
fn request_body_buffered_distinguishes_complete_fixed_from_partial_and_chunked() {
  let cases: [(&[u8], bool); 7] = [
    (b"GET /a HTTP/1.1\r\nHost: h\r\n\r\n", true),
    (
      b"POST /z HTTP/1.1\r\nHost: h\r\nContent-Length: 0\r\n\r\n",
      true,
    ),
    (
      b"POST /h HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\n\r\n",
      false,
    ),
    (
      b"POST /p HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\n\r\nhi!",
      false,
    ),
    (
      b"POST /f HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\n\r\nhello",
      true,
    ),
    (
      b"POST /q HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\n\r\nhelloGET /n HTTP/1.1\r\n",
      true,
    ),
    (
      b"POST /c HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
      false,
    ),
  ];
  for (wire, expected) in cases {
    let mut conn = Connection::clear(ROOM);
    assert!(!conn.request_body_buffered());
    conn.receive(wire);
    assert_eq!(conn.next_step(), Next::Decide);
    assert_eq!(
      conn.request_body_buffered(),
      expected,
      "{}",
      String::from_utf8_lossy(wire)
    );
  }
}

/// R1 P4 (`admit_fixed_chunk` pre-write overrun guard): Do: start a cleartext fixed-length reply
/// announcing 8 bytes, admit a 4-byte chunk, then attempt to admit a 5-byte chunk (total 9 > 8).
/// Expect: `admit_fixed_chunk(5)` returns `false`, clears staged `output`, and transitions directly
/// to `Next::Close` with `Ended::Aborted` BEFORE any excess bytes are written.
#[test]
fn fixed_chunk_overrun_aborts_before_emission() {
  let mut overrun = Connection::clear(ROOM);
  overrun.receive(b"GET /big HTTP/1.1\r\nHost: h\r\n\r\n");
  let decide_step = overrun.next_step() == Next::Decide;
  overrun.decide(Decision::ServeFixed {
    status: Status::OK,
    fields: Fields::new(),
    head_only: false,
    length: 8,
  });
  let reply_step = overrun.next_step() == Next::Reply;
  let head_ok = overrun.begin_fixed_head().is_some();
  let first_ok = overrun.admit_fixed_chunk(4);
  let second_ok = overrun.admit_fixed_chunk(5);
  assert_eq!(
    (
      decide_step,
      reply_step,
      head_ok,
      first_ok,
      second_ok,
      overrun.output().is_empty(),
      overrun.next_step() == Next::Close,
      overrun.ended(),
    ),
    (
      true,
      true,
      true,
      true,
      false,
      true,
      true,
      Some(Ended::Aborted)
    )
  );
}

/// R1 P5 (`abort_fixed_write` on `HEAD`): Do: start a cleartext `HEAD` fixed reply and abort it
/// via `abort_fixed_write()`.
/// Expect: `output` is cleared and the connection transitions directly to `Next::Close` with
/// `Ended::Aborted` (never transitioning back to keep-alive as `finish_fixed_write()` would).
#[test]
fn head_abort_fixed_write_ends_with_aborted() {
  let mut head_fail = Connection::clear(ROOM);
  head_fail.receive(b"HEAD /h HTTP/1.1\r\nHost: h\r\n\r\n");
  let decide_step = head_fail.next_step() == Next::Decide;
  head_fail.decide(Decision::ServeFixed {
    status: Status::OK,
    fields: Fields::new(),
    head_only: true,
    length: 12,
  });
  let reply_step = head_fail.next_step() == Next::Reply;
  let send_body = head_fail.begin_fixed_head().map(|fixed| fixed.send_body);
  head_fail.abort_fixed_write();
  assert_eq!(
    (
      decide_step,
      reply_step,
      send_body,
      head_fail.output().is_empty(),
      head_fail.next_step() == Next::Close,
      head_fail.ended(),
    ),
    (true, true, Some(false), true, true, Some(Ended::Aborted))
  );
}

/// R2 Nit 5 (`no-implicit-states`, `no-bolt-ons`): Do: decide requests with
/// `StatusMode::AtHeadUnlessBuffered` across (a) headers-only POST, (b) partial fixed POST,
/// (c) chunked POST (even with complete chunked bytes buffered), and (d) complete fixed POST.
/// Expect: (a), (b), and (c) resolve to `AtHead` (emitting `HTTP/1.1 200 OK` immediately before
/// reading the body), while (d) resolves to `Streamed` (no head written until `reply_length` +
/// `can_begin_fixed_head()` succeeds).
#[test]
fn at_head_unless_buffered_emits_early_head_for_unbuffered_and_chunked_and_defers_for_buffered() {
  let early_cases: [&[u8]; 3] = [
    b"POST /u HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\n\r\n",
    b"POST /p HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\n\r\nhi",
    b"POST /c HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
  ];
  for wire in early_cases {
    let mut conn = Connection::clear(ROOM);
    conn.receive(wire);
    assert_eq!(conn.next_step(), Next::Decide);
    conn.decide(Decision::Serve {
      fields: Fields::new(),
      head_only: false,
      status: StatusMode::AtHeadUnlessBuffered,
      body_room: None,
    });
    assert_eq!(
      conn.next_step(),
      Next::Write,
      "unbuffered/chunked AtHeadUnlessBuffered must emit early 200 head: {}",
      String::from_utf8_lossy(wire)
    );
    assert!(conn.output().starts_with(b"HTTP/1.1 200 OK\r\n"));
  }

  let mut buffered = Connection::clear(ROOM);
  buffered.receive(b"POST /b HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\n\r\nhello");
  assert_eq!(buffered.next_step(), Next::Decide);
  buffered.decide(Decision::Serve {
    fields: Fields::new(),
    head_only: false,
    status: StatusMode::AtHeadUnlessBuffered,
    body_room: None,
  });
  assert_eq!(buffered.next_step(), Next::Body(b"hello"));
  buffered.body_taken();
  assert_eq!(buffered.next_step(), Next::BodyEnd);
  assert_eq!(buffered.next_step(), Next::Reply);
  buffered.reply_length(4);
  assert!(buffered.can_begin_fixed_head());
}

/// R2 Nit 4 (`fail-safely`): Do: call `admit_fixed_chunk` with an over-length chunk BEFORE
/// `begin_fixed_head()` has written the response head.
/// Expect: returns `false` and stages a clean `HTTP/1.1 500 Internal Server Error` response
/// (`Content-Length: 0`, `Connection: close`) rather than silently aborting with zero response.
#[test]
fn admit_fixed_chunk_overrun_before_head_answers_500_cleanly() {
  let mut conn = Connection::clear(ROOM);
  conn.receive(b"GET /bad HTTP/1.1\r\nHost: h\r\n\r\n");
  assert_eq!(conn.next_step(), Next::Decide);
  conn.decide(Decision::ServeFixed {
    status: Status::OK,
    fields: Fields::new(),
    head_only: false,
    length: 4,
  });
  assert_eq!(conn.next_step(), Next::Reply);
  assert!(!conn.admit_fixed_chunk(9));
  assert_eq!(conn.next_step(), Next::Write);
  assert_eq!(
    conn.output(),
    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
  );
  conn.written();
  assert_eq!(conn.next_step(), Next::CloseWrite);
  assert_eq!(
    conn.ended(),
    Some(Ended::Refused(Status::INTERNAL_SERVER_ERROR))
  );
}

struct TestCountingAlloc;

std::thread_local! {
  static TEST_ALLOC_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// SAFETY: forwards every allocator contract call unchanged to `System`; tracks per-thread calls only.
unsafe impl std::alloc::GlobalAlloc for TestCountingAlloc {
  unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
    let _ = TEST_ALLOC_CALLS.try_with(|c| c.set(c.get().saturating_add(1)));
    // SAFETY: forwarded unchanged.
    unsafe { std::alloc::System.alloc(layout) }
  }
  unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
    // SAFETY: forwarded unchanged.
    unsafe { std::alloc::System.dealloc(ptr, layout) }
  }
  unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
    let _ = TEST_ALLOC_CALLS.try_with(|c| c.set(c.get().saturating_add(1)));
    // SAFETY: forwarded unchanged.
    unsafe { std::alloc::System.realloc(ptr, layout, new_size) }
  }
}

#[global_allocator]
static TEST_ALLOCATOR: TestCountingAlloc = TestCountingAlloc;

fn test_alloc_calls() -> usize {
  TEST_ALLOC_CALLS.with(std::cell::Cell::get)
}

/// Wave-8 Zero-Alloc Edge Diet (non-vacuity): Do: warm a cleartext `Connection` on turn 0, then
/// run 64 consecutive HTTP/1.1 keep-alive `GET` (Hg heads / Git `info/refs` shape) AND 64
/// consecutive buffered `POST` (`ls-refs` shape) turns using `head_with`, `buffered_body`,
/// `decide_fixed_static`, `begin_fixed_head`, `admit_fixed_chunk`, and `finish_fixed_write`,
/// recycling the caller's `Vec<Field>` buffer in-place.
/// Expect: **0 heap allocations** across all 128 warm keep-alive turns (both GET and buffered POST),
/// exact `Content-Length` headers, and intact pipelined/buffered framing.
#[test]
fn warm_keepalive_get_and_buffered_post_make_zero_heap_allocations() {
  use super::StaticFields;
  const GET_REQ: &[u8] = b"GET /repo/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic dG9rZW4=\r\nGit-Protocol: version=2\r\n\r\n";
  const POST_REQ: &[u8] = b"POST /repo/git-upload-pack HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic dG9rZW4=\r\nGit-Protocol: version=2\r\nContent-Type: application/x-git-upload-pack-request\r\nContent-Length: 16\r\n\r\n000els-refs\n0000";
  const GIT_FIELDS: StaticFields = &[
    (b"Expires", b"Fri, 01 Jan 1980 00:00:00 GMT"),
    (b"Pragma", b"no-cache"),
    (b"Cache-Control", b"no-cache, max-age=0, must-revalidate"),
    (b"Content-Type", b"application/x-git-upload-pack-result"),
  ];

  let mut conn = Connection::clear(ROOM);
  let mut field_buf: Vec<slates_http::head::Field<'static>> = Vec::new();

  let run_turn = |conn: &mut Connection,
                  field_buf: &mut Vec<slates_http::head::Field<'static>>,
                  req: &[u8],
                  expect_body: Option<&[u8]>,
                  reply_len: usize| {
    conn.receive(req);
    assert_eq!(conn.next_step(), Next::Decide);
    let reused: Vec<slates_http::head::Field<'_>> = std::mem::take(field_buf)
      .into_iter()
      .map(|_| (&[][..], &[][..]))
      .collect();
    let head = conn.head_with(reused).expect("parsed head");
    assert!(!head.fields.is_empty());
    let body_match = conn.buffered_body() == expect_body;
    let mut fields = head.fields;
    fields.clear();
    *field_buf = fields.into_iter().map(|_| (&[][..], &[][..])).collect();
    assert!(body_match, "buffered_body mismatch");
    conn.decide_fixed_static(
      Status::OK,
      GIT_FIELDS,
      false,
      u64::try_from(reply_len).unwrap(),
      expect_body.is_some(),
    );
    assert_eq!(conn.next_step(), Next::Reply);
    assert!(conn.admit_fixed_chunk(reply_len));
    let fixed = conn.begin_fixed_head().expect("fixed head");
    assert!(fixed.send_body && fixed.head.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(conn.finish_fixed_write());
  };

  // Warmup turn 0 for both shapes (sizes `input`, `output`, `parsed.fields`, and `field_buf`).
  run_turn(
    &mut conn,
    &mut field_buf,
    POST_REQ,
    Some(b"000els-refs\n0000"),
    220,
  );
  run_turn(&mut conn, &mut field_buf, GET_REQ, None, 220);

  let before = test_alloc_calls();
  for _ in 0..64 {
    run_turn(&mut conn, &mut field_buf, GET_REQ, None, 220);
    run_turn(
      &mut conn,
      &mut field_buf,
      POST_REQ,
      Some(b"000els-refs\n0000"),
      114_861,
    );
  }
  let made = test_alloc_calls() - before;
  assert_eq!(
    made, 0,
    "128 warm keep-alive GET + buffered POST turns must make 0 heap allocations, made {made}"
  );
}
