//! One connection's request loop (§4.17.2 "Transports" item 1), a state machine its listener drives: it asks for what
//! it needs next ([`Connection::next_step`]), and the listener does that and tells it what happened.
//!
//! **The loop.** [`Next::Write`] comes first whenever the connection has bytes to send, so it never holds more than one
//! step's output. Then, by phase: [`Next::Read`] while a head or a body is incomplete; [`Next::Decide`] once a head is
//! whole, answered with [`Connection::decide`]; [`Next::Body`] for each run of the request's body, framing and coding
//! removed, answered with [`Connection::body_taken`] once the service took it; [`Next::BodyEnd`] once; then
//! [`Next::Reply`] until [`Connection::reply_end`], the service's bytes passed in with [`Connection::reply`]. A refusal
//! that leaves bytes unread ends in [`Next::CloseWrite`] and [`Next::Drain`]; every other end is [`Next::Close`].
//!
//! **The reply's head** is written when the service's first bytes are passed in, or at its end, from the decision's
//! fields and then any the service names as its reply begins ([`Connection::reply_fields`]: a reply whose fields follow
//! from its outcome, as Mercurial's media type follows from its command's): its status, those fields, chunked to
//! HTTP/1.1 and framed by the close to HTTP/1.0, `Connection: close` when the connection ends after it. The status is
//! the route's to decide, at its head or after its body ([`StatusMode`]; main's ruling, 2026-11-19: per route): a
//! streamed route's is `200`, fixed by the decision; a route whose head is all known at the decision
//! ([`StatusMode::AtHead`], git's smart services; main's ruling of 2026-11-20) has its head written at once, before its
//! body is read, as git's `http-backend` writes its own (any framing, gzip, or service failure after that head is
//! written aborts the connection short of the reply's end without injecting a second HTTP response head); one decided
//! after the body
//! is the service's to name as its reply begins ([`Connection::reply_status`]), `200` when it names no other: Git LFS's
//! `201`, `409`, `422`, `413` and `507` once it has read the request (A-629), a WebDAV `PROPFIND`'s `207` or a refusal
//! its body explains (Subversion's site, A-681). A field a reply cannot carry (including caller-supplied edge-owned
//! framing or connection headers: `Content-Length`, `Transfer-Encoding`, `Connection`), `head_only: true` on a
//! non-`HEAD` served request (RFC 9112 §6.3), a status no reply's content may follow, or a status other than `200`
//! named for a streamed route fails the request `500` before any of it is sent: the decision's at the decision, the
//! service's as it names them. `100 Continue` is sent when a decision admits a request whose client waits for it: it
//! sent `Expect: 100-continue` and none of its body has come (RFC 9110 §10.1.1: "A server MAY omit sending a 100
//! (Continue) response if it has already received some or all of the content"). A head-time refusal may also carry a
//! fixed-length body ([`Decision::RefuseWithBody`]), sent immediately in place of `100 Continue` (no `100 Continue` is
//! written) and without reading any request body: statuses outside `200..=599` or carrying a control byte other than
//! HTAB in their reason phrase, bodies exceeding the connection's `room` or paired with bodyless statuses (`204`,
//! `205`, `304`), and invalid or edge-owned framing/connection fields fall back to a `500` staged close before any
//! byte is written, and `HEAD` requests always omit wire body bytes (RFC 9110 §9.3.2); [`Connection::fail`] before a
//! reply starts validates its status and bodyless framing (`204`/`304`/`205`) symmetrically.
//!
//! **Keeping the connection.** After a reply to an HTTP/1.1 request that did not ask to close, the bytes after the
//! request are the next request's, read at once. A refusal of a request whose body is fully read (none, or one already
//! taken) keeps the connection as a reply does; a 401 to a client's first, credential-less request is the common case,
//! and the client asks again on the same connection.
//!
//! **Ending in stages** (RFC 9112 §9.6: a server "SHOULD NOT" close "if it ... has not yet read" the client's data, since
//! a reset can discard the response the client has not read; A-183): a refusal with request bytes still to come is
//! answered with `Connection: close`, TLS's `close_notify` follows, the write side is closed ([`Next::CloseWrite`]), and
//! the listener reads and drops the client's bytes until it closes or the drain's learned bound passes
//! ([`Next::Drain`]).

use slates_http::Admission;
use slates_http::body::{BodyReader, Step};
use slates_http::gzip::{Gunzip, GunzipStep};
use slates_http::head::{Coding, Framing, Head, HeadReader, HeadRefused, Progress, Version};
use slates_http::reply::{self, BadField, Body, Status};

use crate::tls::HttpsSession;

/// A reply's fields, each a name and a value, as a decision gives them.
pub type Fields = Vec<(Vec<u8>, Vec<u8>)>;

/// What a connection needs next.
#[derive(Debug, PartialEq, Eq)]
pub enum Next<'a> {
  /// Write the bytes [`Connection::output`] lends to the socket, then say so ([`Connection::written`]).
  Write,
  /// Read from the socket and pass what came to [`Connection::receive`], or [`Connection::peer_closed`] at its end.
  Read,
  /// A request's head is whole ([`Connection::head`]): decide it and answer with [`Connection::decide`].
  Decide,
  /// A run of the request's body, framing and coding removed: hand it to the service, then [`Connection::body_taken`].
  Body(&'a [u8]),
  /// The request's body ended: the service's reply follows.
  BodyEnd,
  /// The reply is under way: pass the service's bytes to [`Connection::reply`], and end with
  /// [`Connection::reply_end`] (or [`Connection::fail`]).
  Reply,
  /// Close the socket's write side: the refusal is written and the client's bytes follow.
  CloseWrite,
  /// Read and drop the client's bytes until it closes or the drain's bound passes, then close.
  Drain,
  /// Close the connection: [`Connection::ended`] says why.
  Close,
}

/// When a served reply's status is decided (the module doc; main's ruling, 2026-11-19: per route).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusMode {
  /// At the head: `200`, the reply streamed as the service writes it (Mercurial's commands, whose media type the
  /// service names as its reply begins).
  Streamed,
  /// At the head, written at once: `200` and the decision's fields sent as soon as the head is judged, before any of
  /// the body is read, the reply then streamed as the service writes it (git's smart services, as git's `http-backend`
  /// writes its head before it runs the service; A-722: a long push's pack decoded after the client's last byte kept the
  /// head unsent past the client's read window). Nothing the service names after the decision can change the head; a
  /// failure after it ends the connection short of the reply's end, which the client reads as one.
  AtHead,
  /// After the request's body: the service names it as its reply begins ([`Connection::reply_status`]), `200` when it
  /// names no other (Git LFS, A-629; Subversion's site, A-681).
  AfterBody,
}

/// A site's answer to a request's head.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
  /// Serve it: the reply carries `fields`, its status `200` or, on a route that decides it after the body, the one its
  /// service names as its reply begins ([`Connection::reply_status`]), as `status` says. A parsed `HEAD` request
  /// always sends the head alone with no wire body (RFC 9110 §9.3.2); passing `head_only: true` on a non-`HEAD`
  /// request, invalid header fields, or caller-supplied edge-owned framing/connection headers (`Content-Length`,
  /// `Transfer-Encoding`, `Connection`) falls back to a `500 Internal Server Error` staged close before any bytes are
  /// written (RFC 9112 §6.1, §6.3).
  Serve {
    /// The reply's fields (its content type, cache fields and the like), in order.
    fields: Fields,
    /// Whether the reply is the head alone (valid only on `HEAD`; always enforced for `HEAD`, and
    /// rejected with a `500` staged close when `true` on a non-`HEAD` request).
    head_only: bool,
    /// When the reply's status is decided.
    status: StatusMode,
    /// Optional inflated gzip request-body ceiling (A-948). `None` charges `gunzip` to the
    /// connection's default `self.room`; `Some(limit)` bounds incremental `gunzip.inflate_step`
    /// slices (`<= slates_http::gzip::STEP_BYTES`) by `Admission::new(limit)` while keeping
    /// request heads and chunked trailers bounded by `self.room`.
    body_room: Option<u64>,
  },
  /// Refuse it with `status` and `fields` (`WWW-Authenticate`, `Allow` and the like), no body.
  Refuse {
    /// The status.
    status: Status,
    /// The fields.
    fields: Fields,
  },
  /// Refuse it immediately at the request head (in place of `100 Continue`, writing no
  /// `100 Continue` and reading no request body) with `status`, `fields`, fixed-length framing,
  /// and `body`. Valid statuses are `200..=599` with an RFC 9112 §4 reason phrase (no ASCII
  /// control bytes other than HTAB) and `body.len() <= room`; non-empty bodies on bodyless
  /// statuses (`204`, `205`, `304`), invalid statuses/reasons, bodies over `room`, edge-owned
  /// framing/connection fields (`Content-Length`, `Transfer-Encoding`, `Connection`), and invalid
  /// header fields fall back to a `500 Internal Server Error` staged close before writing any
  /// bytes. Bodyless `204` and `304` emit `Body::Empty` (no `Content-Length`, RFC 9110 §8.6);
  /// bodyless `205` emits `Content-Length: 0` (RFC 9110 §15.3.6); all other `200..=599` statuses
  /// emit `Content-Length: body.len()`. Wire body bytes are omitted strictly when the parsed
  /// request method is `HEAD` (RFC 9110 §9.3.2) or `body` is empty.
  RefuseWithBody {
    /// The status.
    status: Status,
    /// The fields.
    fields: Fields,
    /// The fixed-length refusal body bytes.
    body: Vec<u8>,
  },
}

/// Where a connection is, which says how long its listener may wait for its peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
  /// The TLS handshake is running.
  Handshake,
  /// Between requests: no byte of the next has come.
  Idle,
  /// A head has started and is not yet decided.
  Head,
  /// A request's body is coming.
  Body,
  /// The service's reply is under way.
  Reply,
  /// A refusal was sent and the client's bytes are being dropped.
  Drain,
  /// The connection has ended.
  Closed,
}

/// Why a connection ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
  /// The client closed between requests: the ordinary end of a kept connection.
  Peer,
  /// The client closed in the middle of a request.
  Truncated,
  /// A reply ended the connection: an HTTP/1.0 request, or one that asked to close.
  Completed,
  /// A refusal ended it, with this status.
  Refused(Status),
  /// TLS failed: the alert rustls queued was sent.
  Tls,
  /// The service failed after its reply began: the reply stops short of its end, which the client reads as a failure.
  Aborted,
}

/// The facts of a request its body, its reply and the next request depend on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Request {
  /// Its version: an HTTP/1.1 reply is chunked, an HTTP/1.0 one framed by the close.
  version: Version,
  /// Whether the connection is kept after it.
  keep_alive: bool,
  /// How its body is framed.
  framing: Framing,
  /// Its body's content coding.
  coding: Coding,
  /// Whether its client waits for `100 Continue`.
  expect_continue: bool,
  /// Whether the parsed request method is `HEAD`, whose response never carries a wire body (RFC 9110 §9.3.2).
  head_only: bool,
}

impl Request {
  /// The facts `head` gives.
  fn of(head: &Head<'_>) -> Request {
    Request {
      version: head.version,
      keep_alive: head.keep_alive,
      framing: head.framing,
      coding: head.coding,
      expect_continue: head.expect_continue,
      head_only: head.method == HEAD_METHOD,
    }
  }

  /// Whether a body follows the head (a `Content-Length` of zero is none).
  fn has_body(self) -> bool {
    matches!(self.framing, Framing::Chunked)
      || matches!(self.framing, Framing::Length(length) if length > 0)
  }

  /// Whether the connection is kept once this request's exchange ends: HTTP/1.1 and not asked to close, since an
  /// HTTP/1.0 reply is framed by the close.
  fn kept(self) -> bool {
    self.keep_alive && self.version == Version::Http11
  }
}

/// A served request's reply.
#[derive(Debug)]
struct Reply {
  /// The head's fields: the decision's, then any the service names as its reply begins; the head is rendered from them
  /// with the reply's first bytes, and they are dropped once it is sent.
  fields: Fields,
  /// Whether the reply is the head alone (`HEAD`).
  head_only: bool,
  /// Whether any of the reply has been sent: the head goes with its first bytes, and a failure after this aborts.
  started: bool,
  /// The head's status: `200` unless a route that decides it after the body names another before any of the reply is
  /// sent.
  status: Status,
  /// When its status is decided.
  mode: StatusMode,
}

/// A reply started: its request, whether it is the head alone, and its head's bytes still to be sent.
type ReplyStart = (Request, bool, Vec<u8>);

/// Where the loop is.
enum State {
  /// The TLS handshake is running.
  Handshake,
  /// A head is being read.
  Head,
  /// A head of `head_len` input bytes waits for its decision.
  Decide {
    /// The input bytes the head takes.
    head_len: usize,
    /// What it says.
    request: Request,
  },
  /// The request's body is coming.
  Body {
    /// The request.
    request: Request,
    /// Its framing, being removed.
    reader: BodyReader,
    /// Its gzip coding, being removed, when it has one: boxed, its inflate window being most of the state's size.
    gunzip: Option<Box<Gunzip>>,
    /// Per-request inflated gzip admission when [`Decision::Serve`]'s `body_room` overrides `self.room` (A-948).
    gunzip_admission: Option<Admission>,
    /// Whether `reader` has reached [`Step::End`] and signalled EOF to `gunzip` while final
    /// inflated slices drain (A-948).
    body_eof: bool,
    /// The reply to come.
    reply: Reply,
  },
  /// The body ended: [`Next::BodyEnd`] is owed.
  BodyEnded {
    /// The request.
    request: Request,
    /// The reply to come.
    reply: Reply,
  },
  /// The reply is under way.
  Reply {
    /// The request.
    request: Request,
    /// The reply.
    reply: Reply,
  },
  /// The last bytes are written: the connection closes once they are.
  Closing,
  /// A refusal is written: the write side closes once it is.
  CloseWrite,
  /// The write side is closed: the client's bytes are dropped.
  Drain,
  /// Ended.
  Closed,
}

/// A run of body handed out and not yet taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
  /// None.
  None,
  /// `input[from..to]`; the input up to `to` is consumed once it is taken.
  Input {
    /// Where the run starts in the input.
    from: usize,
    /// Where it ends.
    to: usize,
  },
  /// The inflated bytes.
  Inflated,
}

/// What [`Connection::next_step`] answers, before a body run is lent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
  /// [`Next::Write`].
  Write,
  /// [`Next::Read`].
  Read,
  /// [`Next::Decide`].
  Decide,
  /// [`Next::Body`].
  Body,
  /// [`Next::BodyEnd`].
  BodyEnd,
  /// [`Next::Reply`].
  Reply,
  /// [`Next::CloseWrite`].
  CloseWrite,
  /// [`Next::Drain`].
  Drain,
  /// [`Next::Close`].
  Close,
}

/// Whether a step changed the state, or what the connection needs.
enum Flow {
  /// The state changed: step again.
  Again,
  /// The connection needs this.
  Stop(Kind),
}

/// One connection's request loop.
pub struct Connection {
  /// The TLS session, or none on a cleartext connection.
  tls: Option<HttpsSession>,
  /// Plaintext the client sent that the loop has not consumed.
  input: Vec<u8>,
  /// Inflated body bytes not yet taken.
  inflated: Vec<u8>,
  /// Bytes for the socket.
  output: Vec<u8>,
  /// The room each request is admitted.
  room: u64,
  /// The current request's admission.
  admission: Admission,
  /// The head reader.
  reader: HeadReader,
  /// Where the loop is.
  state: State,
  /// A body run handed out and not yet taken.
  pending: Pending,
  /// Why the connection ended, once it has.
  ended: Option<Ended>,
}

impl Connection {
  /// A cleartext connection (a loopback listener's), each request admitted `room` bytes.
  pub fn clear(room: u64) -> Connection {
    Connection {
      tls: None,
      input: Vec::new(),
      inflated: Vec::new(),
      output: Vec::new(),
      room,
      admission: Admission::new(room),
      reader: HeadReader::new(),
      state: State::Head,
      pending: Pending::None,
      ended: None,
    }
  }

  /// A connection over `session`, each request admitted `room` bytes.
  pub fn tls(session: HttpsSession, room: u64) -> Connection {
    Connection {
      tls: Some(session),
      state: State::Handshake,
      ..Connection::clear(room)
    }
  }

  /// Whether the connection is TLS.
  pub fn secure(&self) -> bool {
    self.tls.is_some()
  }

  /// What the connection needs next.
  pub fn next_step(&mut self) -> Next<'_> {
    match self.kind() {
      Kind::Write => Next::Write,
      Kind::Read => Next::Read,
      Kind::Decide => Next::Decide,
      Kind::Body => self.body_run(),
      Kind::BodyEnd => Next::BodyEnd,
      Kind::Reply => Next::Reply,
      Kind::CloseWrite => Next::CloseWrite,
      Kind::Drain => Next::Drain,
      Kind::Close => Next::Close,
    }
  }

  /// Steps the state until it needs something from outside.
  fn kind(&mut self) -> Kind {
    loop {
      if !self.output.is_empty() {
        return Kind::Write;
      }
      if self.pending != Pending::None {
        return Kind::Body;
      }
      let flow = match self.state {
        State::Handshake => self.handshake_step(),
        State::Head => self.head_step(),
        State::Decide { .. } => Flow::Stop(Kind::Decide),
        State::Body { .. } => self.body_step(),
        State::BodyEnded { .. } => self.body_ended_step(),
        State::Reply { .. } => Flow::Stop(Kind::Reply),
        State::Closing => self.end(Ended::Completed),
        State::CloseWrite => {
          self.state = State::Drain;
          Flow::Stop(Kind::CloseWrite)
        }
        State::Drain => Flow::Stop(Kind::Drain),
        State::Closed => Flow::Stop(Kind::Close),
      };
      if let Flow::Stop(kind) = flow {
        return kind;
      }
    }
  }

  /// The body run [`Pending`] names, lent.
  fn body_run(&self) -> Next<'_> {
    match self.pending {
      Pending::Input { from, to } => Next::Body(self.input.get(from..to).unwrap_or_default()),
      Pending::Inflated => Next::Body(&self.inflated),
      Pending::None => Next::Read,
    }
  }

  /// The handshake: read while it runs, then the first head.
  fn handshake_step(&mut self) -> Flow {
    if self.tls.as_ref().is_some_and(HttpsSession::is_handshaking) {
      return Flow::Stop(Kind::Read);
    }
    self.state = State::Head;
    Flow::Again
  }

  /// A head: read while it is incomplete, decided once whole, refused when it breaks HTTP/1.1.
  fn head_step(&mut self) -> Flow {
    match self.reader.read(&self.input, &mut self.admission) {
      Ok(Progress::Partial) => Flow::Stop(Kind::Read),
      Ok(Progress::Complete { value, consumed }) => {
        let request = Request::of(&value);
        self.state = State::Decide {
          head_len: consumed,
          request,
        };
        Flow::Stop(Kind::Decide)
      }
      Err(refused) => {
        self.refuse_head(refused);
        Flow::Again
      }
    }
  }

  /// A body: each run handed out as it comes, the framing and coding removed; refused when either breaks.
  fn body_step(&mut self) -> Flow {
    if let Some(flow) = self.step_gunzip() {
      return flow;
    }
    self.step_body_reader()
  }

  /// Inflates at most one bounded [`slates_http::gzip::STEP_BYTES`] (`32 KiB`) slice when queued
  /// compressed input or EOF is ready, yielding it directly to the service so live shard budgets
  /// charge incrementally before inflating the next slice (A-948).
  fn step_gunzip(&mut self) -> Option<Flow> {
    let State::Body {
      gunzip: Some(gunzip),
      gunzip_admission,
      body_eof,
      reply,
      ..
    } = &mut self.state
    else {
      return None;
    };
    if gunzip.needs_input() {
      if *body_eof {
        let started = reply.started;
        self.refuse_body(Status::BAD_REQUEST, started);
        return Some(Flow::Again);
      }
      return None;
    }
    let started = reply.started;
    let body_eof = *body_eof;
    let admission = gunzip_admission.as_mut().unwrap_or(&mut self.admission);
    match gunzip.inflate_step(admission) {
      Ok(GunzipStep::Data) => {
        let taken = gunzip.take();
        self.push_inflated(taken);
        self.pending = Pending::Inflated;
        Some(Flow::Stop(Kind::Body))
      }
      Ok(GunzipStep::Done) => Some(self.finish_body()),
      Ok(GunzipStep::NeedInput) if body_eof => {
        self.refuse_body(Status::BAD_REQUEST, started);
        Some(Flow::Again)
      }
      Ok(GunzipStep::NeedInput) => None,
      Err(refused) => {
        self.refuse_body(refused.status(), started);
        Some(Flow::Again)
      }
    }
  }

  /// Advances framing removal (`BodyReader::step`): lends raw body slices directly, queues
  /// compressed slices into `gunzip` for incremental stepping, or finishes the body at EOF.
  fn step_body_reader(&mut self) -> Flow {
    let State::Body {
      reader,
      gunzip,
      reply,
      ..
    } = &mut self.state
    else {
      return Flow::Again;
    };
    let started = reply.started;
    match reader.step(&self.input, &mut self.admission) {
      Ok(Step::Data { data, consumed }) => match gunzip {
        None => {
          self.pending = Pending::Input {
            from: consumed.saturating_sub(data.len()),
            to: consumed,
          };
          Flow::Stop(Kind::Body)
        }
        Some(gunzip) => {
          let pushed = gunzip.push(data);
          self.consume(consumed);
          if let Err(refused) = pushed {
            self.refuse_body(refused.status(), started);
          }
          Flow::Again
        }
      },
      Ok(Step::More { consumed }) => {
        self.consume(consumed);
        Flow::Stop(Kind::Read)
      }
      Ok(Step::End { consumed }) => self.finish_body_reader(consumed),
      Err(refused) => {
        self.refuse_body(refused.status(), started);
        Flow::Again
      }
    }
  }

  /// Completes body framing after [`Step::End`]: signals EOF to `gunzip` so final inflated slices
  /// drain and trailers verify before [`State::BodyEnded`], or transitions immediately for raw bodies.
  fn finish_body_reader(&mut self, consumed: usize) -> Flow {
    self.consume(consumed);
    if let State::Body {
      gunzip: Some(gunzip),
      body_eof,
      ..
    } = &mut self.state
    {
      gunzip.mark_eof();
      *body_eof = true;
      return Flow::Again;
    }
    self.finish_body()
  }

  /// Stores `taken` inflated bytes without copying when `self.inflated` is empty (A-948).
  fn push_inflated(&mut self, taken: Vec<u8>) {
    if self.inflated.is_empty() {
      self.inflated = taken;
    } else {
      self.inflated.extend(taken);
    }
  }

  /// Moves a finished request body into [`State::BodyEnded`] so [`Next::BodyEnd`] is emitted once.
  fn finish_body(&mut self) -> Flow {
    let State::Body { request, reply, .. } = std::mem::replace(&mut self.state, State::Closed)
    else {
      return Flow::Again;
    };
    self.state = State::BodyEnded { request, reply };
    Flow::Again
  }

  /// The body's end, owed once: then the reply.
  fn body_ended_step(&mut self) -> Flow {
    let State::BodyEnded { request, reply } = std::mem::replace(&mut self.state, State::Closed)
    else {
      return Flow::Again;
    };
    self.state = State::Reply { request, reply };
    Flow::Stop(Kind::BodyEnd)
  }

  /// The connection ends now, for `ended` unless an earlier reason stands.
  fn end(&mut self, ended: Ended) -> Flow {
    self.state = State::Closed;
    self.ended.get_or_insert(ended);
    Flow::Stop(Kind::Close)
  }

  /// Drops the first `count` input bytes.
  fn consume(&mut self, count: usize) {
    self.input.drain(..count.min(self.input.len()));
  }

  /// The bytes to write to the socket, lent: the caller writes them out, then says so ([`Connection::written`]), so the
  /// connection keeps its buffer for the next (Ada's MEMORY SIZING ruling, A-830: a reply writes no allocation a run).
  pub fn output(&self) -> &[u8] {
    &self.output
  }

  /// The bytes [`Connection::output`] lent were written out: they are cleared and the buffer kept while a reply
  /// streams (A-830: no allocation per chunk), and released once the connection returns to `State::Head` so idle
  /// keep-alive connections hold zero output buffer capacity.
  pub fn written(&mut self) {
    if matches!(self.state, State::Head) {
      self.output = Vec::new();
    } else {
      self.output.clear();
    }
  }

  /// Bytes the socket delivered: deciphered first on a TLS connection, ignored once the connection is draining.
  pub fn receive(&mut self, bytes: &[u8]) {
    if matches!(self.state, State::Drain | State::Closed | State::Closing) {
      return;
    }
    let Some(session) = &mut self.tls else {
      self.input.extend_from_slice(bytes);
      return;
    };
    let received = session.receive(bytes, &mut self.input);
    let transmitted = session.transmit(&mut self.output);
    let peer_closed = session.closed_by_peer();
    if received.is_err() || transmitted.is_err() {
      self.end(Ended::Tls);
    } else if peer_closed {
      self.peer_closed();
    }
  }

  /// The socket's read side ended: between requests the client's ordinary close, otherwise a request cut short.
  pub fn peer_closed(&mut self) {
    let ended = match self.state {
      State::Closed | State::Closing => return,
      State::Head if self.input.is_empty() => Ended::Peer,
      State::Drain => Ended::Peer,
      _ => Ended::Truncated,
    };
    self.end(ended);
  }

  /// The head waiting for a decision, while [`Next::Decide`] is what the connection needs.
  pub fn head(&self) -> Option<Head<'_>> {
    let State::Decide { head_len, .. } = self.state else {
      return None;
    };
    let bytes = self.input.get(..head_len)?;
    match HeadReader::new().read(bytes, &mut Admission::new(u64::MAX)) {
      Ok(Progress::Complete { value, .. }) => Some(value),
      _ => None,
    }
  }

  /// The decision on the head [`Next::Decide`] asked about.
  pub fn decide(&mut self, decision: Decision) {
    let State::Decide { head_len, request } = self.state else {
      return;
    };
    self.consume(head_len);
    match decision {
      Decision::Serve {
        fields,
        head_only,
        status,
        body_room,
      } => self.serve(request, fields, (head_only, status, body_room)),
      Decision::Refuse { status, fields } => self.refuse(request, status, &fields),
      Decision::RefuseWithBody {
        status,
        fields,
        body,
      } => self.refuse_with_body(request, status, &fields, &body),
    }
  }

  /// Serves a request: rejects `head_only: true` on non-`HEAD` requests (RFC 9112 §6.3) and
  /// unrenderable or edge-owned framing/connection fields with a `500` staged close before any
  /// bytes are written, sends `100 Continue` to a client waiting for it, and reads its body, if it
  /// has one.
  fn serve(
    &mut self,
    request: Request,
    fields: Fields,
    (head_only, mode, body_room): (bool, StatusMode, Option<u64>),
  ) {
    if (head_only && !request.head_only)
      || rendered(request, Status::OK, &fields, &mut Vec::new()).is_err()
    {
      self.refuse_staged(Status::INTERNAL_SERVER_ERROR);
      return;
    }
    let mut reply = Reply {
      fields,
      head_only: request.head_only,
      started: false,
      status: Status::OK,
      mode,
    };
    if !request.has_body() {
      self.state = State::BodyEnded { request, reply };
      return;
    }
    if !self.send_continue(request) || !self.send_at_head(request, &mut reply) {
      return;
    }
    let gunzip = (request.coding == Coding::Gzip).then(|| Box::new(Gunzip::new()));
    let gunzip_admission = gunzip.as_ref().and_then(|_| body_room.map(Admission::new));
    self.state = State::Body {
      request,
      reader: BodyReader::new(request.framing),
      gunzip,
      gunzip_admission,
      body_eof: false,
      reply,
    };
  }

  /// Sends `100 Continue` when the client waits for it and no body bytes have arrived yet,
  /// returning `false` if TLS fails.
  fn send_continue(&mut self, request: Request) -> bool {
    if request.expect_continue && self.input.is_empty() {
      self.send(reply::CONTINUE);
    }
    !self.failed()
  }

  /// Writes a [`StatusMode::AtHead`] reply's head immediately after any `100 Continue` and before
  /// the body is read (the module doc), returning `false` when rendering or TLS fails.
  fn send_at_head(&mut self, request: Request, reply: &mut Reply) -> bool {
    if reply.mode != StatusMode::AtHead || reply.head_only {
      return true;
    }
    let mut head = Vec::new();
    if rendered(request, Status::OK, &reply.fields, &mut head).is_err() {
      self.refuse_staged(Status::INTERNAL_SERVER_ERROR);
      return false;
    }
    self.send(&head);
    if self.failed() {
      return false;
    }
    reply.started = true;
    reply.fields = Fields::new();
    true
  }

  /// Refuses a request with an empty refusal body: keeps the connection when the request leaves no
  /// body unread and asked to be kept, otherwise ends it in stages.
  fn refuse(&mut self, request: Request, status: Status, fields: &Fields) {
    self.refuse_with_body(request, status, fields, &[]);
  }

  /// Refuses a request immediately at its head (in place of `100 Continue`, writing no
  /// `100 Continue` and reading no request body) with `status`, `fields`, fixed-length framing
  /// (RFC 9110 §6.4.1, §8.6, §15.3.6), and `body` when permitted (not a `HEAD` request and
  /// `carries_content(status)`). Rejects invalid statuses/reasons, bodies exceeding `self.room`,
  /// non-empty bodies on bodyless statuses (`204`/`205`/`304`), and invalid or edge-owned
  /// framing/connection headers with a `500` staged close before writing any bytes. Keeps the
  /// connection when the request leaves no body unread and asked to be kept; otherwise closes in
  /// stages (RFC 9112 §9.6).
  fn refuse_with_body(&mut self, request: Request, status: Status, fields: &Fields, body: &[u8]) {
    let keep = request.kept() && !request.has_body();
    let Some(head) = render_refusal_head(status, fields, body.len(), self.room, !keep) else {
      self.refuse_staged(Status::INTERNAL_SERVER_ERROR);
      return;
    };
    self.send(&head);
    if refusal_sends_body(status, request.head_only, body) && !self.failed() {
      self.send(body);
    }
    if self.failed() {
      return;
    }
    if keep {
      self.next_request();
    } else {
      self.close_staged(Ended::Refused(status));
    }
  }

  /// Refuses a head that broke HTTP/1.1, in stages: where its request ends is unknown.
  fn refuse_head(&mut self, refused: HeadRefused) {
    let mut head = Vec::new();
    if refused.reply(&mut head).is_err() {
      head.clear();
      reply::bare(refused.status(), Body::Length(0), true, &mut head);
    }
    self.send(&head);
    self.close_staged(Ended::Refused(refused.status()));
  }

  /// Aborts a request whose reply head has already been written, discarding any pending or buffered
  /// input/inflated bytes without emitting a second HTTP response head.
  fn abort_started(&mut self) {
    self.pending = Pending::None;
    self.inflated = Vec::new();
    self.input = Vec::new();
    self.end(Ended::Aborted);
  }

  /// Refuses a body whose framing or coding broke: aborts if the reply head has already been
  /// written (`StatusMode::AtHead`), otherwise refuses in stages.
  fn refuse_body(&mut self, status: Status, started: bool) {
    if started {
      self.abort_started();
    } else {
      self.pending = Pending::None;
      self.inflated = Vec::new();
      self.refuse_staged(status);
    }
  }

  /// Refuses with `status` and no fields, in stages; validates `status` symmetrically with
  /// head-time refusals, falling back to `500` on invalid status codes or reasons and emitting
  /// `Body::Empty` on `204`/`304`.
  fn refuse_staged(&mut self, status: Status) {
    let (status, framing) = refusal_framing(status, 0, 0).map_or(
      (Status::INTERNAL_SERVER_ERROR, Body::Length(0)),
      |framing| (status, framing),
    );
    let mut head = Vec::new();
    reply::bare(status, framing, true, &mut head);
    self.send(&head);
    self.close_staged(Ended::Refused(status));
  }

  /// Ends the connection in stages: releases unread input, seals `close_notify` after what was
  /// sent, then closes the write side and drains the rest.
  fn close_staged(&mut self, ended: Ended) {
    self.input = Vec::new();
    if self.failed() {
      return;
    }
    self.notify_close();
    if self.failed() {
      return;
    }
    self.ended.get_or_insert(ended);
    self.state = State::CloseWrite;
  }

  /// Whether TLS failed: the connection ended there, and nothing more is sent or read.
  fn failed(&self) -> bool {
    self.ended == Some(Ended::Tls)
  }

  /// Seals TLS's `close_notify` after what was sent.
  fn notify_close(&mut self) {
    let Some(session) = &mut self.tls else {
      return;
    };
    if session
      .close()
      .and_then(|()| session.transmit(&mut self.output))
      .is_err()
    {
      self.end(Ended::Tls);
    }
  }

  /// Sends `bytes`, sealed on a TLS connection.
  fn send(&mut self, bytes: &[u8]) {
    let Some(session) = &mut self.tls else {
      self.output.extend_from_slice(bytes);
      return;
    };
    if session
      .send(bytes)
      .and_then(|()| session.transmit(&mut self.output))
      .is_err()
    {
      self.end(Ended::Tls);
    }
  }

  /// Readies the connection for the client's next request, whose bytes may already be here; drops idle body/input
  /// capacity when empty so parked keep-alive connections hold zero scratch buffers.
  fn next_request(&mut self) {
    self.state = State::Head;
    self.reader = HeadReader::new();
    self.admission = Admission::new(self.room);
    self.inflated = Vec::new();
    if self.input.is_empty() {
      self.input = Vec::new();
    }
  }

  /// The service took the run of body [`Next::Body`] handed it.
  pub fn body_taken(&mut self) {
    match std::mem::replace(&mut self.pending, Pending::None) {
      Pending::Input { to, .. } => self.consume(to),
      Pending::Inflated => self.inflated = Vec::new(),
      Pending::None => {}
    }
  }

  /// Fields the service names for its reply's head as its reply begins, written after the decision's (the module doc).
  /// Taken only before any of the reply is sent, and only while a reply is under way; a field a reply cannot carry
  /// fails the request `500`, in stages.
  pub fn reply_fields(&mut self, fields: Fields) {
    let State::Reply { request, reply } = &mut self.state else {
      return;
    };
    if reply.started {
      return;
    }
    reply.fields.extend(fields);
    let carried = rendered(*request, reply.status, &reply.fields, &mut Vec::new()).is_ok();
    if !carried {
      self.fail(Status::INTERNAL_SERVER_ERROR);
    }
  }

  /// The status the service names for its reply's head as its reply begins (the module doc), in place of `200`. Taken
  /// only before any of the reply is sent, and only while a reply is under way: on a route that decides it after the
  /// body ([`StatusMode::AfterBody`]) any status a reply's content may follow, on a streamed route `200` alone, its
  /// own, and `204` (A-681: a WebDAV `DELETE`'s and an updating `PUT`'s answer), whose head is written with no framing
  /// field and nothing after it, the service's runs dropped. Any other (`1xx`, `205`, `304`, a code outside RFC 9110
  /// §15's classes, a reason phrase carrying a control byte other than HTAB, or a status other than `200` on a
  /// streamed route) fails the request `500`, in stages.
  pub fn reply_status(&mut self, status: Status) {
    let State::Reply { reply, .. } = &mut self.state else {
      return;
    };
    if reply.started {
      return;
    }
    let taken = match reply.mode {
      StatusMode::AfterBody => {
        valid_reason(status.reason) && (carries_content(status) || status.code == NO_CONTENT)
      }
      StatusMode::Streamed | StatusMode::AtHead => status == Status::OK,
    };
    if taken {
      reply.status = status;
      return;
    }
    self.fail(Status::INTERNAL_SERVER_ERROR);
  }

  /// A reply under way: its request, whether it is the head alone, and its head's bytes when they are still to be sent
  /// (rendered now, the reply then started). `None` off a reply; `Some(Err(_))` where a field cannot be carried.
  fn begin_reply(&mut self) -> Option<Result<ReplyStart, BadField>> {
    let State::Reply { request, reply } = &mut self.state else {
      return None;
    };
    let mut head = Vec::new();
    if !reply.started {
      if let Err(bad) = rendered(*request, reply.status, &reply.fields, &mut head) {
        return Some(Err(bad));
      }
      reply.started = true;
      reply.fields = Fields::new();
    }
    Some(Ok((
      *request,
      reply.head_only || reply.status.code == NO_CONTENT,
      head,
    )))
  }

  /// The service's bytes of its reply while its request's body is still being read: taken only on a route whose head
  /// is written at once ([`StatusMode::AtHead`]) and already sent, each run chunked (HTTP/1.1) or as it is (HTTP/1.0);
  /// ignored otherwise. What lets git's receive-pack write its keepalive while a long pack is still being read, after
  /// the client has sent it all (A-722: a debug daemon at load 51 to 63 read an 820 KB pack for over the client's 10 s
  /// read window with nothing written).
  pub fn interim(&mut self, data: &[u8]) {
    let State::Body { request, reply, .. } = &self.state else {
      return;
    };
    if data.is_empty() || !reply.started || reply.head_only || reply.mode != StatusMode::AtHead {
      return;
    }
    let version = request.version;
    self.send_run(version, data);
  }

  /// The service's next bytes of its reply: the head before the first, each run chunked (HTTP/1.1) or as it is
  /// (HTTP/1.0); nothing past the head of a `HEAD`'s reply.
  pub fn reply(&mut self, data: &[u8]) {
    let (request, head_only, head) = match self.begin_reply() {
      None => return,
      Some(Ok(begun)) => begun,
      Some(Err(_)) => {
        self.fail(Status::INTERNAL_SERVER_ERROR);
        return;
      }
    };
    if !head.is_empty() {
      self.send(&head);
    }
    if !head_only {
      self.send_run(request.version, data);
    }
  }

  /// Sends one run of the reply's body as `version` frames it, each piece handed on as it is so the run is never
  /// copied to be framed (A-830): HTTP/1.1's chunk, its size line from a buffer on the stack, the run and CRLF (nothing
  /// for no data, since a chunk of size zero would end the body); HTTP/1.0's bytes as they are.
  fn send_run(&mut self, version: Version, data: &[u8]) {
    if data.is_empty() {
      return;
    }
    match version {
      Version::Http11 => {
        let mut line = [0; reply::CHUNK_SIZE_LINE_BYTES];
        self.send(reply::chunk_size_line(data.len(), &mut line));
        self.send(data);
        self.send(slates_http::CRLF);
      }
      Version::Http10 => self.send(data),
    }
  }

  /// The service's reply has ended: the head if none of the reply was sent, the last chunk (HTTP/1.1), then the next
  /// request or the connection's end.
  pub fn reply_end(&mut self) {
    let (request, head_only, mut bytes) = match self.begin_reply() {
      None => return,
      Some(Ok(begun)) => begun,
      Some(Err(_)) => {
        self.fail(Status::INTERNAL_SERVER_ERROR);
        return;
      }
    };
    if !head_only && request.version == Version::Http11 {
      bytes.extend_from_slice(reply::LAST_CHUNK);
    }
    self.send(&bytes);
    if self.failed() {
      return;
    }
    if request.kept() {
      self.next_request();
    } else {
      self.notify_close();
      if !self.failed() {
        self.state = State::Closing;
      }
    }
  }

  /// The service failed: refused with `status` in stages if its reply has not begun (validating
  /// `status` and falling back to `500` on invalid codes/reasons, omitting `Content-Length` on
  /// `204`/`304`), or aborted if its reply head has already been written (including
  /// [`StatusMode::AtHead`] mid-body failures, stopping short of the reply's end without injecting
  /// a second response head).
  pub fn fail(&mut self, status: Status) {
    match &self.state {
      State::Body { reply, .. } | State::BodyEnded { reply, .. } | State::Reply { reply, .. }
        if reply.started =>
      {
        self.abort_started();
      }
      State::Decide { .. } | State::Body { .. } | State::BodyEnded { .. } | State::Reply { .. } => {
        self.pending = Pending::None;
        self.inflated = Vec::new();
        self.refuse_staged(status);
      }
      _ => {}
    }
  }

  /// Where the connection is.
  pub fn phase(&self) -> Phase {
    match self.state {
      State::Handshake => Phase::Handshake,
      State::Head if self.input.is_empty() => Phase::Idle,
      State::Head | State::Decide { .. } => Phase::Head,
      State::Body { .. } => Phase::Body,
      State::BodyEnded { .. } | State::Reply { .. } | State::Closing => Phase::Reply,
      State::CloseWrite | State::Drain => Phase::Drain,
      State::Closed => Phase::Closed,
    }
  }

  /// Why the connection ended, once it has.
  pub fn ended(&self) -> Option<Ended> {
    self.ended
  }
}

/// Format: `HEAD`, whose response never carries a body on the wire (RFC 9110 §9.3.2).
const HEAD_METHOD: &[u8] = b"HEAD";

/// Format: framing and connection field names owned by the edge across both served and refused
/// heads (RFC 9112 §6.1, §6.3, §9.6).
const OWNED_FRAMING_FIELDS: [&[u8]; 3] = [b"content-length", b"transfer-encoding", b"connection"];

/// Whether `fields` carries a framing or connection field that the edge itself emits on a head.
fn has_owned_framing_field(fields: &Fields) -> bool {
  fields.iter().any(|(name, _)| {
    OWNED_FRAMING_FIELDS
      .iter()
      .any(|reserved| name.eq_ignore_ascii_case(reserved))
  })
}

/// Whether `reason` carries only bytes RFC 9112 §4 allows in a `reason-phrase`
/// (`HTAB / SP / VCHAR / obs-text`: no ASCII control bytes other than HTAB).
fn valid_reason(reason: &str) -> bool {
  reason
    .bytes()
    .all(|byte| byte == b'\t' || !byte.is_ascii_control())
}

/// Whether a refusal with `status` sends `body` bytes on the wire (RFC 9110 §6.4.1, §9.3.2, §15.3.6).
fn refusal_sends_body(status: Status, head_only: bool, body: &[u8]) -> bool {
  !head_only && carries_content(status) && !body.is_empty()
}

/// Validates `status` and `body_len` against RFC 9110 §6.4.1, §8.6, and §15.3.6 and the
/// connection's `room` bound, returning the reply framing or `None` when the refusal must fall back
/// to `500 Internal Server Error`.
fn refusal_framing(status: Status, body_len: usize, room: u64) -> Option<Body> {
  if !(Status::OK.code..=LAST_CODE).contains(&status.code) || !valid_reason(status.reason) {
    return None;
  }
  let len = u64::try_from(body_len).ok().filter(|len| *len <= room)?;
  match status.code {
    NO_CONTENT | NOT_MODIFIED => (len == 0).then_some(Body::Empty),
    RESET_CONTENT => (len == 0).then_some(Body::Length(0)),
    _ => Some(Body::Length(len)),
  }
}

/// Renders a refusal's head into a buffer; `None` if `status` is outside `200..=599`, its reason
/// carries a control byte other than HTAB, `body_len` exceeds `room`, a bodyless status
/// (`204`/`205`/`304`) carries a non-empty body, `fields` names a framing or connection header
/// owned by the edge, or a field cannot be carried ([`BadField`]).
fn render_refusal_head(
  status: Status,
  fields: &Fields,
  body_len: usize,
  room: u64,
  close: bool,
) -> Option<Vec<u8>> {
  if has_owned_framing_field(fields) {
    return None;
  }
  let framing = refusal_framing(status, body_len, room)?;
  let mut head = Vec::new();
  reply::head(status, &borrowed(fields), framing, close, &mut head).ok()?;
  Some(head)
}

/// Renders a served reply's head for `request` into `out`: `status`, `fields`, chunked to HTTP/1.1
/// and framed by the close to HTTP/1.0, `Connection: close` when the connection ends after it.
/// Refused, writing nothing, when `fields` names an edge-owned framing/connection header
/// (`Content-Length`, `Transfer-Encoding`, `Connection`) or a field cannot be carried.
fn rendered(
  request: Request,
  status: Status,
  fields: &Fields,
  out: &mut Vec<u8>,
) -> Result<(), BadField> {
  if has_owned_framing_field(fields) {
    return Err(BadField);
  }
  let body = match request.version {
    _ if status.code == NO_CONTENT => Body::Empty,
    Version::Http11 => Body::Chunked,
    Version::Http10 => Body::UntilClose,
  };
  reply::head(status, &borrowed(fields), body, !request.kept(), out)
}

/// Format: `204 No Content` (RFC 9110 §15.3.5), a reply without content.
const NO_CONTENT: u16 = 204;

/// Format: `205 Reset Content` (RFC 9110 §15.3.6), a reply without content.
const RESET_CONTENT: u16 = 205;

/// Format: `304 Not Modified` (RFC 9110 §15.4.5), a reply without content.
const NOT_MODIFIED: u16 = 304;

/// Format: the last code of RFC 9110 §15's classes, the end of `5xx`.
const LAST_CODE: u16 = 599;

/// Whether a reply of `status` may carry content, as every served reply's framing does: RFC 9110 §6.4.1, "All 1xx
/// (Informational), 204 (No Content), and 304 (Not Modified) responses do not include content"; §15.3.6, "a server
/// MUST NOT generate content in a 205 response"; and a code outside §15's classes is no status.
fn carries_content(status: Status) -> bool {
  (Status::OK.code..=LAST_CODE).contains(&status.code)
    && ![NO_CONTENT, RESET_CONTENT, NOT_MODIFIED].contains(&status.code)
}

/// `fields` as `slates-http`'s reply writer takes them.
fn borrowed(fields: &Fields) -> Vec<(&[u8], &[u8])> {
  fields
    .iter()
    .map(|(name, value)| (name.as_slice(), value.as_slice()))
    .collect()
}

#[cfg(test)]
#[path = "tests/connection.rs"]
mod tests;
