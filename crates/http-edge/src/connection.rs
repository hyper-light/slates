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
use slates_http::head::{
  Coding, Field, Framing, Head, HeadMeta, HeadReader, HeadRefused, Progress, Target, Version,
};
use slates_http::reply::{self, BadField, Body, Status};

use crate::tls::HttpsSession;

/// A reply's fields, each a name and a value, as a decision gives them.
pub type Fields = Vec<(Vec<u8>, Vec<u8>)>;

/// Static reply header slice allowing zero-allocation fixed and streamed responses
/// ([`Connection::decide_fixed_static`], [`Connection::decide_serve_static`]).
pub type StaticFields = &'static [(&'static [u8], &'static [u8])];

/// Prepared cleartext HTTP head for a fixed-length reply ([`Connection::begin_fixed_head`]),
/// allowing the listener to transmit the formatted response head together with body slices in a
/// single vectored socket write (`writev`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FixedHead<'a> {
  /// Formatted HTTP status line, headers, framing (`Content-Length` or `Body::Empty`), optional
  /// `Connection: close`, and terminating empty line.
  pub head: &'a [u8],
  /// Whether wire body bytes must follow `head` (`false` for `HEAD`, bodyless statuses, or `0`).
  pub send_body: bool,
}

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
  /// Like [`Self::AtHead`] when the request body is not yet buffered whole (headers-only, partial
  /// fixed-length, or chunked uploads emit `200 OK` immediately so streaming clients never stall;
  /// A-722, A-948), and resolved to [`Self::Streamed`] inside [`Connection::decide`] when the
  /// complete fixed-length body (or no body) is already buffered in [`Connection::input`], enabling
  /// exact `Content-Length` + cleartext `writev` for warm single-packet Git POSTs without making
  /// `Streamed + defer` representable.
  AtHeadUnlessBuffered,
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
  /// Serve a request carrying no body immediately with fixed-length framing (`Content-Length:
  /// length`, or `Body::Empty` for `204`/`304`, RFC 9110 §8.6), skipping body reading and going
  /// straight to [`Next::Reply`]. Passing `ServeFixed` on a request with a body, `head_only: true`
  /// on a non-`HEAD` request, invalid status/reason, non-zero `length` on bodyless statuses
  /// (`204`/`205`/`304`), or invalid / edge-owned framing/connection fields falls back to a `500
  /// Internal Server Error` staged close before any bytes are written.
  ServeFixed {
    /// The reply's status (`200..=599`).
    status: Status,
    /// The reply's fields, in order.
    fields: Fields,
    /// Whether the reply is the head alone (valid only on `HEAD`; always enforced for `HEAD`).
    head_only: bool,
    /// Exact wire body byte length announced in `Content-Length` (omitted on wire for `HEAD`).
    length: u64,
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
  /// Its version: streaming HTTP/1.1 replies are chunked, streaming HTTP/1.0 ones are framed by
  /// the close, and HTTP/1.0 connections always close after one exchange.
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
  /// The facts `meta` gives.
  fn of_meta(meta: &HeadMeta<'_>) -> Request {
    Request {
      version: meta.version,
      keep_alive: meta.keep_alive,
      framing: meta.framing,
      coding: meta.coding,
      expect_continue: meta.expect_continue,
      head_only: meta.method == HEAD_METHOD,
    }
  }

  /// Whether a body follows the head (a `Content-Length` of zero is none).
  fn has_body(self) -> bool {
    matches!(self.framing, Framing::Chunked)
      || matches!(self.framing, Framing::Length(length) if length > 0)
  }

  /// Whether the connection is kept once this request's exchange ends: HTTP/1.1 and not asked to
  /// close. HTTP/1.0 connections always close after one exchange — streaming HTTP/1.0 replies are
  /// framed by the close, and fixed-length HTTP/1.0 replies emit `Content-Length` with
  /// `Connection: close` because HTTP/1.0 defaults to non-persistent connections (RFC 9112 §9.3).
  fn kept(self) -> bool {
    self.keep_alive && self.version == Version::Http11
  }
}

/// Reply headers stored without heap allocation when supplied as a static slice, or owned when
/// constructed dynamically by a site/service.
#[derive(Debug)]
enum ReplyFields {
  /// Static slice of `(name, value)` byte slices (zero allocation).
  Static(StaticFields),
  /// Owned header list.
  Owned(Fields),
}

impl Default for ReplyFields {
  fn default() -> Self {
    Self::Static(&[])
  }
}

/// A served request's reply.
#[derive(Debug)]
struct Reply {
  /// The head's fields: the decision's, then any the service names as its reply begins; the head is rendered from them
  /// with the reply's first bytes, and they are dropped once it is sent.
  fields: ReplyFields,
  /// Whether the reply is the head alone (`HEAD`).
  head_only: bool,
  /// Whether any of the reply has been sent: the head goes with its first bytes, and a failure after this aborts.
  started: bool,
  /// The head's status: `200` unless a route that decides it after the body names another before any of the reply is
  /// sent.
  status: Status,
  /// When its status is decided.
  mode: StatusMode,
  /// Known exact body byte length when fixed-length framing (`Content-Length`) is selected instead
  /// of streaming chunked / close-delimited framing.
  fixed_len: Option<u64>,
  /// Body bytes already emitted for a fixed-length reply (`fixed_len.is_some()`).
  fixed_sent: u64,
}

/// A reply started: its request, whether wire body bytes are omitted (`HEAD` or bodyless status),
/// and its optional fixed-length total.
struct ReplyBegun {
  request: Request,
  omit_body: bool,
  fixed_len: Option<u64>,
}

/// Byte span `start..end` inside [`Connection::input`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Span {
  start: usize,
  end: usize,
}

impl Span {
  /// Computes the byte span of `slice` within `input[..consumed]` using safe address arithmetic.
  fn of(base: usize, consumed: usize, slice: &[u8]) -> Option<Span> {
    if slice.is_empty() {
      return Some(Span { start: 0, end: 0 });
    }
    let start = slice.as_ptr().addr().checked_sub(base)?;
    let end = start.checked_add(slice.len())?;
    (end <= consumed).then_some(Span { start, end })
  }

  /// Borrows the subslice of `bytes` covered by this span.
  fn slice(self, bytes: &[u8]) -> Option<&[u8]> {
    bytes.get(self.start..self.end)
  }
}

/// Target stored by byte spans into [`Connection::input`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParsedTarget {
  /// Origin or absolute target whose path and optional query lie inside `input`.
  Path { path: Span, query: Option<Span> },
  /// Absolute target with no path component (static `/`), plus optional query inside `input`.
  Root { query: Option<Span> },
  /// Asterisk form (`*`).
  Asterisk,
}

/// Reusable span-indexed capture of the request head parsed in [`Connection::head_step`],
/// eliminating the second full CRLF scan and header parse previously performed by [`Connection::head`].
#[derive(Debug, Default)]
struct ParsedHead {
  method: Span,
  target: Option<ParsedTarget>,
  authority: Option<Span>,
  fields: Vec<(Span, Span)>,
}

impl ParsedHead {
  /// Captures byte spans of `meta` within `input[..consumed]` after `self.fields` has already been
  /// populated in-place during single-pass parsing.
  fn capture_meta(&mut self, base: usize, consumed: usize, meta: &HeadMeta<'_>) -> bool {
    let Some(method) = Span::of(base, consumed, meta.method) else {
      return false;
    };
    let Some(target) = capture_target(base, consumed, meta.target) else {
      return false;
    };
    let authority = match meta.authority {
      Some(authority) => match Span::of(base, consumed, authority) {
        Some(span) => Some(span),
        None => return false,
      },
      None => None,
    };
    if !self
      .fields
      .iter()
      .all(|&(n, v)| n.end <= consumed && v.end <= consumed)
    {
      self.fields.clear();
      return false;
    }
    self.method = method;
    self.target = Some(target);
    self.authority = authority;
    true
  }

  /// Reconstructs [`Head`] directly from `bytes` (`input[..head_len]`) and `request` into
  /// caller-provided `fields` buffer (reusing its existing capacity for zero-allocation keep-alive
  /// turns) without re-scanning or re-validating lines.
  fn materialize_into<'a>(
    &self,
    bytes: &'a [u8],
    request: Request,
    mut fields: Vec<Field<'a>>,
  ) -> Option<Head<'a>> {
    let method = self.method.slice(bytes)?;
    let target = match self.target? {
      ParsedTarget::Path { path, query } => Target::Path {
        path: path.slice(bytes)?,
        query: opt_slice(query, bytes)?,
      },
      ParsedTarget::Root { query } => Target::Path {
        path: ROOT_PATH,
        query: opt_slice(query, bytes)?,
      },
      ParsedTarget::Asterisk => Target::Asterisk,
    };
    let authority = opt_slice(self.authority, bytes)?;
    fields.clear();
    fields.reserve(self.fields.len());
    for &(name, value) in &self.fields {
      fields.push((name.slice(bytes)?, value.slice(bytes)?));
    }
    Some(Head {
      method,
      target,
      version: request.version,
      authority,
      fields,
      framing: request.framing,
      coding: request.coding,
      keep_alive: request.keep_alive,
      expect_continue: request.expect_continue,
    })
  }

  /// Clears captured spans, releasing backing capacity if it spiked above the keep-alive cap.
  fn clear_bounded(&mut self) {
    self.target = None;
    self.authority = None;
    let cap_bytes = self
      .fields
      .capacity()
      .saturating_mul(core::mem::size_of::<(Span, Span)>());
    if cap_bytes > KEEP_ALIVE_BUF_CAP {
      self.fields = Vec::new();
    } else {
      self.fields.clear();
    }
  }

  /// Drops all span storage immediately for idle or closed connections.
  fn release(&mut self) {
    self.target = None;
    self.authority = None;
    self.fields = Vec::new();
  }
}

/// Resolves an optional byte span into an optional borrowed slice of `bytes`.
fn opt_slice(span: Option<Span>, bytes: &[u8]) -> Option<Option<&[u8]>> {
  match span {
    Some(span) => span.slice(bytes).map(Some),
    None => Some(None),
  }
}

/// Captures `target` as a [`ParsedTarget`] relative to `input[..consumed]`.
fn capture_target(base: usize, consumed: usize, target: Target<'_>) -> Option<ParsedTarget> {
  match target {
    Target::Asterisk => Some(ParsedTarget::Asterisk),
    Target::Path { path, query } => {
      let query_span = match query {
        Some(slice) => Some(Span::of(base, consumed, slice)?),
        None => None,
      };
      match Span::of(base, consumed, path) {
        Some(path_span) => Some(ParsedTarget::Path {
          path: path_span,
          query: query_span,
        }),
        None if path == ROOT_PATH => Some(ParsedTarget::Root { query: query_span }),
        None => None,
      }
    }
  }
}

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
  /// Reusable scratch buffer for rendering response heads before TLS sealing.
  head_scratch: Vec<u8>,
  /// Span-indexed parsed head waiting in [`State::Decide`], avoiding a second parse on [`Self::head`].
  parsed: ParsedHead,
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
      head_scratch: Vec::new(),
      parsed: ParsedHead::default(),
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

  /// Whether the undecided request head currently in [`Next::Decide`] carries a request body.
  pub fn has_request_body(&self) -> bool {
    matches!(self.state, State::Decide { request, .. } if request.has_body())
  }

  /// Whether the undecided request head currently in [`Next::Decide`] either carries no body or
  /// already has its complete fixed `Content-Length` body buffered in `self.input` (never `true`
  /// for chunked bodies, partial fixed-length bodies, or outside [`Next::Decide`]).
  pub fn request_body_buffered(&self) -> bool {
    let State::Decide { head_len, request } = self.state else {
      return false;
    };
    match request.framing {
      Framing::None => true,
      Framing::Length(length) => {
        let buffered = self.input.len().saturating_sub(head_len);
        u64::try_from(buffered).is_ok_and(|have| have >= length)
      }
      Framing::Chunked => false,
    }
  }

  /// Borrows the complete identity `Content-Length` request body already buffered in `self.input`
  /// while in [`Next::Decide`] (returns `None` for bodyless, chunked, gzip, `Expect: 100-continue`,
  /// or partial bodies), enabling zero-copy single-packet POST fast paths
  /// ([`Self::decide_fixed_static`]).
  pub fn buffered_body(&self) -> Option<&[u8]> {
    let State::Decide { head_len, request } = self.state else {
      return None;
    };
    if request.coding != Coding::Identity || request.expect_continue {
      return None;
    }
    let Framing::Length(length) = request.framing else {
      return None;
    };
    if length == 0 {
      return None;
    }
    let body_len = usize::try_from(length).ok()?;
    let end = head_len.checked_add(body_len)?;
    self.input.get(head_len..end)
  }

  /// Releases empty/scratch keep-alive buffers when a connection parks idle past its bound so
  /// long-idle keep-alive connections retain zero scratch capacity.
  pub fn release_idle_buffers(&mut self) {
    if self.input.is_empty() {
      self.input = Vec::new();
    }
    if self.output.is_empty() {
      self.output = Vec::new();
    }
    if self.inflated.is_empty() {
      self.inflated = Vec::new();
    }
    self.head_scratch = Vec::new();
    if !matches!(self.state, State::Decide { .. }) {
      self.parsed.release();
    }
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
  /// Parses in a single pass directly into `self.parsed.fields` so keep-alive requests make zero
  /// heap allocations during header parsing.
  fn head_step(&mut self) -> Flow {
    let base = self.input.as_ptr().addr();
    let input_len = self.input.len();
    self.parsed.fields.clear();
    let mut spans_ok = true;
    let parsed_fields = &mut self.parsed.fields;
    let outcome = self
      .reader
      .read_with(&self.input, &mut self.admission, |(name, value)| {
        if !spans_ok {
          return;
        }
        if let (Some(n), Some(v)) = (
          Span::of(base, input_len, name),
          Span::of(base, input_len, value),
        ) {
          parsed_fields.push((n, v));
        } else {
          spans_ok = false;
        }
      });
    match outcome {
      Ok(Progress::Partial) => {
        self.parsed.fields.clear();
        Flow::Stop(Kind::Read)
      }
      Ok(Progress::Complete { value, consumed }) => {
        let request = Request::of_meta(&value);
        if !spans_ok || !self.parsed.capture_meta(base, consumed, &value) {
          self.parsed.clear_bounded();
          self.refuse_staged(Status::INTERNAL_SERVER_ERROR);
          return Flow::Again;
        }
        self.state = State::Decide {
          head_len: consumed,
          request,
        };
        Flow::Stop(Kind::Decide)
      }
      Err(refused) => {
        self.parsed.clear_bounded();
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
    self.head_scratch = Vec::new();
    self.parsed.release();
    Flow::Stop(Kind::Close)
  }

  /// Drops the first `count` input bytes, taking the O(1) `clear` fast path when all bytes are
  /// consumed (the common non-pipelined HTTP/1.1 request case).
  fn consume(&mut self, count: usize) {
    if count >= self.input.len() {
      self.input.clear();
    } else {
      self.input.drain(..count);
    }
  }

  /// The bytes to write to the socket, lent: the caller writes them out, then says so ([`Connection::written`]), so the
  /// connection keeps its buffer for the next (Ada's MEMORY SIZING ruling, A-830: a reply writes no allocation a run).
  pub fn output(&self) -> &[u8] {
    &self.output
  }

  /// The bytes [`Connection::output`] lent were written out: they are cleared and the buffer kept while a reply
  /// streams (A-830: no allocation per chunk). When the connection returns to `State::Head`, small
  /// buffers (`<= KEEP_ALIVE_BUF_CAP`) are retained for keep-alive reuse while oversized spikes are
  /// released immediately.
  pub fn written(&mut self) {
    if matches!(self.state, State::Head) {
      clear_bounded(&mut self.output);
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
  /// Materialized directly from the span index captured during [`Self::head_step`] without
  /// re-scanning or re-parsing `self.input`.
  pub fn head(&self) -> Option<Head<'_>> {
    self.head_with(Vec::new())
  }

  /// Like [`Self::head`], populating caller-owned `fields` (reusing its existing backing capacity)
  /// so keep-alive connection loops materialize request heads with zero heap allocations.
  pub fn head_with<'a>(&'a self, fields: Vec<Field<'a>>) -> Option<Head<'a>> {
    let State::Decide { head_len, request } = self.state else {
      return None;
    };
    let bytes = self.input.get(..head_len)?;
    self.parsed.materialize_into(bytes, request, fields)
  }

  /// The decision on the head [`Next::Decide`] asked about.
  pub fn decide(&mut self, decision: Decision) {
    let State::Decide { head_len, request } = self.state else {
      return;
    };
    let body_buffered = self.request_body_buffered();
    self.parsed.clear_bounded();
    self.consume(head_len);
    match decision {
      Decision::Serve {
        fields,
        head_only,
        status,
        body_room,
      } => {
        let mode = resolve_status_mode(status, body_buffered);
        self.serve_inner(
          request,
          ReplyFields::Owned(fields),
          (head_only, mode, body_room),
        );
      }
      Decision::ServeFixed {
        status,
        fields,
        head_only,
        length,
      } => self.serve_fixed_inner(
        request,
        status,
        ReplyFields::Owned(fields),
        head_only,
        length,
        false,
      ),
      Decision::Refuse { status, fields } => self.refuse(request, status, &fields),
      Decision::RefuseWithBody {
        status,
        fields,
        body,
      } => self.refuse_with_body(request, status, &fields, &body),
    }
  }

  /// Zero-allocation static-header counterpart to [`Decision::Serve`]: transitions out of
  /// [`Next::Decide`] using borrowed static header slices without allocating a `Fields` vector.
  pub fn decide_serve_static(
    &mut self,
    fields: StaticFields,
    head_only: bool,
    status: StatusMode,
    body_room: Option<u64>,
  ) {
    let State::Decide { head_len, request } = self.state else {
      return;
    };
    let body_buffered = self.request_body_buffered();
    self.parsed.clear_bounded();
    self.consume(head_len);
    let mode = resolve_status_mode(status, body_buffered);
    self.serve_inner(
      request,
      ReplyFields::Static(fields),
      (head_only, mode, body_room),
    );
  }

  /// Zero-allocation static-header counterpart to [`Decision::ServeFixed`]: enters [`State::Reply`]
  /// directly with fixed-length framing (`Content-Length: length`, or `Body::Empty` for
  /// `204`/`304`). When `consume_body` is `true`, atomically consumes the complete identity
  /// `Content-Length` body already verified via [`Self::buffered_body`] alongside the head; invalid
  /// arguments fall back to a `500 Internal Server Error` staged close before emitting any bytes.
  pub fn decide_fixed_static(
    &mut self,
    status: Status,
    fields: StaticFields,
    head_only: bool,
    length: u64,
    consume_body: bool,
  ) {
    let State::Decide { head_len, request } = self.state else {
      return;
    };
    let body_len = if consume_body {
      let Some(body) = self.buffered_body() else {
        self.parsed.clear_bounded();
        self.consume(head_len);
        self.refuse_staged(Status::INTERNAL_SERVER_ERROR);
        return;
      };
      body.len()
    } else {
      0
    };
    self.parsed.clear_bounded();
    self.consume(head_len.saturating_add(body_len));
    self.serve_fixed_inner(
      request,
      status,
      ReplyFields::Static(fields),
      head_only,
      length,
      consume_body,
    );
  }

  /// Serves a request: rejects `head_only: true` on non-`HEAD` requests (RFC 9112 §6.3) and
  /// unrenderable or edge-owned framing/connection fields with a `500` staged close before any
  /// bytes are written, sends `100 Continue` to a client waiting for it, and reads its body, if it
  /// has one.
  fn serve_inner(
    &mut self,
    request: Request,
    fields: ReplyFields,
    (head_only, mode, body_room): (bool, StatusMode, Option<u64>),
  ) {
    if (head_only && !request.head_only) || !allows_reply_fields(&fields) {
      self.refuse_staged(Status::INTERNAL_SERVER_ERROR);
      return;
    }
    let mut reply = Reply {
      fields,
      head_only: request.head_only,
      started: false,
      status: Status::OK,
      mode,
      fixed_len: None,
      fixed_sent: 0,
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

  /// Serves a bodyless (or atomically consumed buffered-body) request immediately with fixed-length
  /// framing (`Content-Length: length`, or `Body::Empty` for `204`/`304`), going directly to
  /// [`State::Reply`] for cleartext vectored writing ([`Self::begin_fixed_head`]) or TLS streaming.
  fn serve_fixed_inner(
    &mut self,
    request: Request,
    status: Status,
    fields: ReplyFields,
    head_only: bool,
    length: u64,
    body_consumed: bool,
  ) {
    if (!body_consumed && request.has_body())
      || (head_only && !request.head_only)
      || !allows_reply_fields(&fields)
      || fixed_framing(status, length).is_none()
    {
      self.refuse_staged(Status::INTERNAL_SERVER_ERROR);
      return;
    }
    self.state = State::Reply {
      request,
      reply: Reply {
        fields,
        head_only: request.head_only,
        started: false,
        status,
        mode: StatusMode::Streamed,
        fixed_len: Some(length),
        fixed_sent: 0,
      },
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
    let fields = std::mem::take(&mut reply.fields);
    let framing = streaming_framing(request, Status::OK);
    if !self.emit_validated_head(Status::OK, &fields, framing, !request.kept()) {
      self.refuse_staged(Status::INTERNAL_SERVER_ERROR);
      return false;
    }
    if self.failed() {
      return false;
    }
    reply.started = true;
    true
  }

  /// Renders an HTTP response head once directly into `self.output` on cleartext connections, or
  /// into reusable `self.head_scratch` before sealing on TLS connections, rejecting edge-owned
  /// framing/connection fields before writing anything.
  fn emit_head(&mut self, status: Status, fields: &Fields, framing: Body, close: bool) -> bool {
    if has_owned_framing_pairs(fields) {
      return false;
    }
    self.emit_validated_pairs(status, fields, framing, close)
  }

  /// Renders an HTTP response head whose `fields` have already passed [`allows_reply_fields`].
  fn emit_validated_head(
    &mut self,
    status: Status,
    fields: &ReplyFields,
    framing: Body,
    close: bool,
  ) -> bool {
    match fields {
      ReplyFields::Static(static_fields) => {
        self.emit_validated_pairs(status, static_fields, framing, close)
      }
      ReplyFields::Owned(owned_fields) => {
        self.emit_validated_pairs(status, owned_fields, framing, close)
      }
    }
  }

  /// Renders an HTTP response head for pre-validated `(name, value)` field pairs, pre-reserving
  /// the output buffer on initial use so steady-state keep-alive requests make zero allocations.
  fn emit_validated_pairs<N, V>(
    &mut self,
    status: Status,
    fields: &[(N, V)],
    framing: Body,
    close: bool,
  ) -> bool
  where
    N: AsRef<[u8]>,
    V: AsRef<[u8]>,
  {
    if self.tls.is_none() {
      reserve_head_if_unallocated(&mut self.output, status, fields);
      return reply::write_head(status, fields, framing, close, &mut self.output).is_ok();
    }
    self.head_scratch.clear();
    reserve_head_if_unallocated(&mut self.head_scratch, status, fields);
    if reply::write_head(status, fields, framing, close, &mut self.head_scratch).is_err() {
      return false;
    }
    let Some(session) = &mut self.tls else {
      return true;
    };
    if session
      .send(&self.head_scratch)
      .and_then(|()| session.transmit(&mut self.output))
      .is_err()
    {
      self.end(Ended::Tls);
    }
    clear_bounded(&mut self.head_scratch);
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
    let Some(framing) = refusal_framing(status, body.len(), self.room) else {
      self.refuse_staged(Status::INTERNAL_SERVER_ERROR);
      return;
    };
    if !self.emit_head(status, fields, framing, !keep) {
      self.refuse_staged(Status::INTERNAL_SERVER_ERROR);
      return;
    }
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
    self.head_scratch.clear();
    if refused.reply(&mut self.head_scratch).is_err() {
      self.head_scratch.clear();
      reply::bare(
        refused.status(),
        Body::Length(0),
        true,
        &mut self.head_scratch,
      );
    }
    self.send_head_scratch();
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
    self.head_scratch.clear();
    reply::bare(status, framing, true, &mut self.head_scratch);
    self.send_head_scratch();
    self.close_staged(Ended::Refused(status));
  }

  /// Moves bytes staged in `self.head_scratch` onto the wire (sealing on TLS) and clears scratch.
  fn send_head_scratch(&mut self) {
    match &mut self.tls {
      None => self.output.extend_from_slice(&self.head_scratch),
      Some(session) => {
        if session
          .send(&self.head_scratch)
          .and_then(|()| session.transmit(&mut self.output))
          .is_err()
        {
          self.end(Ended::Tls);
        }
      }
    }
    clear_bounded(&mut self.head_scratch);
  }

  /// Ends the connection in stages: releases unread input, seals `close_notify` after what was
  /// sent, then closes the write side and drains the rest.
  fn close_staged(&mut self, ended: Ended) {
    self.input = Vec::new();
    self.head_scratch = Vec::new();
    self.parsed.release();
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

  /// Readies the connection for the client's next request, whose bytes may already be here; retains
  /// small buffers (`<= KEEP_ALIVE_BUF_CAP`) for zero-allocation HTTP/1.1 keep-alive reuse while
  /// dropping oversized spikes immediately.
  fn next_request(&mut self) {
    self.state = State::Head;
    self.reader = HeadReader::new();
    self.admission = Admission::new(self.room);
    clear_bounded(&mut self.inflated);
    clear_bounded(&mut self.head_scratch);
    self.parsed.clear_bounded();
    if self.input.is_empty() {
      clear_bounded(&mut self.input);
    }
  }

  /// The service took the run of body [`Next::Body`] handed it.
  pub fn body_taken(&mut self) {
    match std::mem::replace(&mut self.pending, Pending::None) {
      Pending::Input { to, .. } => self.consume(to),
      Pending::Inflated => clear_bounded(&mut self.inflated),
      Pending::None => {}
    }
  }

  /// Fields the service names for its reply's head as its reply begins, written after the decision's (the module doc).
  /// Taken only before any of the reply is sent, and only while a reply is under way; a field a reply cannot carry
  /// fails the request `500`, in stages.
  pub fn reply_fields(&mut self, fields: Fields) {
    let State::Reply { reply, .. } = &mut self.state else {
      return;
    };
    if reply.started || fields.is_empty() {
      return;
    }
    if !allows_pairs(&fields) {
      self.fail(Status::INTERNAL_SERVER_ERROR);
      return;
    }
    match &mut reply.fields {
      ReplyFields::Owned(existing) => existing.extend(fields),
      ReplyFields::Static(static_fields) => {
        let mut combined = Vec::with_capacity(static_fields.len().saturating_add(fields.len()));
        for &(name, value) in *static_fields {
          combined.push((name.to_vec(), value.to_vec()));
        }
        combined.extend(fields);
        reply.fields = ReplyFields::Owned(combined);
      }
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
      StatusMode::Streamed | StatusMode::AtHead | StatusMode::AtHeadUnlessBuffered => {
        status == Status::OK
      }
    };
    let length_ok = reply
      .fixed_len
      .is_none_or(|len| fixed_framing(status, len).is_some());
    if taken && length_ok {
      reply.status = status;
      return;
    }
    self.fail(Status::INTERNAL_SERVER_ERROR);
  }

  /// Announces the exact wire body byte length for the reply currently in [`State::Reply`],
  /// switching framing from `Transfer-Encoding: chunked` / `UntilClose` to `Content-Length: length`
  /// (or `Body::Empty` for `204`/`304`). Taken only before any byte of the reply is written;
  /// incompatible status/length combinations fail the request `500` in stages.
  pub fn reply_length(&mut self, length: u64) {
    let State::Reply { reply, .. } = &mut self.state else {
      return;
    };
    if reply.started {
      return;
    }
    if fixed_framing(reply.status, length).is_none() {
      self.fail(Status::INTERNAL_SERVER_ERROR);
      return;
    }
    reply.fixed_len = Some(length);
  }

  /// Whether this connection is ready to transmit a cleartext fixed-length reply through
  /// [`Self::begin_fixed_head`]. Returns `false` on TLS connections, already-started replies
  /// (such as [`StatusMode::AtHead`]), or replies without a fixed length.
  pub fn can_begin_fixed_head(&self) -> bool {
    if self.tls.is_some() || !self.output.is_empty() {
      return false;
    }
    let State::Reply { reply, .. } = &self.state else {
      return false;
    };
    !reply.started
      && reply
        .fixed_len
        .is_some_and(|length| fixed_framing(reply.status, length).is_some())
  }

  /// Renders the response head for a cleartext fixed-length reply directly into `self.output` and
  /// lends it to the listener for a single vectored socket write (`writev`) alongside the fixed
  /// body slices. Returns `None` on TLS connections, already-started replies, or non-fixed replies.
  /// After transmitting the head and body, the listener MUST call [`Self::finish_fixed_write`].
  pub fn begin_fixed_head(&mut self) -> Option<FixedHead<'_>> {
    if self.tls.is_some() || !self.output.is_empty() {
      return None;
    }
    let State::Reply { request, reply } = &mut self.state else {
      return None;
    };
    if reply.started {
      return None;
    }
    let length = reply.fixed_len?;
    let framing = fixed_framing(reply.status, length)?;
    let status = reply.status;
    let close = !request.kept();
    let send_body = !reply.head_only && carries_content(status) && length > 0;
    let fields = std::mem::take(&mut reply.fields);
    if !self.emit_validated_head(status, &fields, framing, close) {
      self.fail(Status::INTERNAL_SERVER_ERROR);
      return None;
    }
    if let State::Reply { reply, .. } = &mut self.state {
      reply.started = true;
    }
    Some(FixedHead {
      head: &self.output,
      send_body,
    })
  }

  /// Checks that emitting `len` wire body bytes stays within the fixed reply's announced
  /// `Content-Length` (or `0` for `HEAD` / bodyless statuses) and advances `reply.fixed_sent`
  /// BEFORE any bytes are written. On overflow or overrun, fails cleanly with `500 Internal Server
  /// Error` when the response head has not yet been written (`!reply.started`), or aborts
  /// immediately via [`Self::abort_fixed_write`] once started so no overrun bytes ever reach a
  /// keep-alive stream. Used uniformly by both TLS (`send_fixed_chunk`) and cleartext direct fixed
  /// writes.
  pub fn admit_fixed_chunk(&mut self, len: usize) -> bool {
    let Ok(add) = u64::try_from(len) else {
      self.fail_or_abort_fixed();
      return false;
    };
    let State::Reply { reply, .. } = &mut self.state else {
      return false;
    };
    let Some(length) = reply.fixed_len else {
      return false;
    };
    let expected = if !reply.head_only && carries_content(reply.status) {
      length
    } else {
      0
    };
    let Some(next) = reply.fixed_sent.checked_add(add) else {
      self.fail_or_abort_fixed();
      return false;
    };
    if next > expected {
      self.fail_or_abort_fixed();
      return false;
    }
    reply.fixed_sent = next;
    true
  }

  /// Answers a clean `500 Internal Server Error` if the fixed reply's head has not been written
  /// yet, or aborts immediately (dropping any staged cleartext head) once started.
  fn fail_or_abort_fixed(&mut self) {
    let started = matches!(&self.state, State::Reply { reply, .. } if reply.started);
    if started {
      self.abort_fixed_write();
    } else {
      self.fail(Status::INTERNAL_SERVER_ERROR);
    }
  }

  /// Aborts an in-flight fixed-length reply (on socket write failure — including `HEAD` or
  /// zero-length replies — or on an over-length chunk), releasing any staged cleartext head in
  /// `self.output` and transitioning immediately to [`Ended::Aborted`].
  pub fn abort_fixed_write(&mut self) {
    if self.tls.is_none() {
      clear_bounded(&mut self.output);
    }
    self.abort_started();
  }

  /// Completes a cleartext fixed-length reply started with [`Self::begin_fixed_head`], releasing
  /// `self.output` (reusing small buffers up to [`KEEP_ALIVE_BUF_CAP`]), verifying that every
  /// expected wire body byte was admitted via [`Self::admit_fixed_chunk`], and transitioning to
  /// the next keep-alive request or clean connection close. Returns `true` iff the reply completed
  /// cleanly without aborting.
  pub fn finish_fixed_write(&mut self) -> bool {
    clear_bounded(&mut self.output);
    let State::Reply { request, reply } = &self.state else {
      return false;
    };
    if self.tls.is_some() || !reply.started {
      return false;
    }
    let Some(length) = reply.fixed_len else {
      return false;
    };
    let expected = if !reply.head_only && carries_content(reply.status) {
      length
    } else {
      0
    };
    let kept = request.kept();
    if reply.fixed_sent != expected {
      self.abort_started();
      false
    } else if kept {
      self.next_request();
      true
    } else {
      self.state = State::Closing;
      true
    }
  }

  /// Starts the reply if not yet started, rendering its head once directly onto the wire (or TLS
  /// scratch), and returns the reply's framing metadata. Returns `None` outside [`State::Reply`]
  /// or if rendering/TLS failed.
  fn begin_reply(&mut self) -> Option<ReplyBegun> {
    let (request, status, fixed_len, omit_body, need_head) = match &self.state {
      State::Reply { request, reply } => (
        *request,
        reply.status,
        reply.fixed_len,
        reply.head_only || !carries_content(reply.status),
        !reply.started,
      ),
      _ => return None,
    };
    if need_head {
      let fields = match &mut self.state {
        State::Reply { reply, .. } => std::mem::take(&mut reply.fields),
        _ => return None,
      };
      let Ok(framing) = reply_framing(request, status, fixed_len) else {
        self.fail(Status::INTERNAL_SERVER_ERROR);
        return None;
      };
      if !self.emit_validated_head(status, &fields, framing, !request.kept()) {
        self.fail(Status::INTERNAL_SERVER_ERROR);
        return None;
      }
      if self.failed() {
        return None;
      }
      if let State::Reply { reply, .. } = &mut self.state {
        reply.started = true;
      }
    }
    Some(ReplyBegun {
      request,
      omit_body,
      fixed_len,
    })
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

  /// The service's next bytes of its reply: the head before the first, raw bytes when a fixed
  /// [`Self::reply_length`] was set, or each run chunked (HTTP/1.1) / as-is (HTTP/1.0) otherwise;
  /// nothing past the head of a `HEAD` or bodyless reply.
  pub fn reply(&mut self, data: &[u8]) {
    let Some(begun) = self.begin_reply() else {
      return;
    };
    if begun.omit_body || data.is_empty() {
      return;
    }
    match begun.fixed_len {
      Some(_) => self.send_fixed_chunk(data),
      None => self.send_run(begun.request.version, data),
    }
  }

  /// Emits one raw slice of a fixed-length reply (cleartext or TLS), aborting cleanly via
  /// [`Self::admit_fixed_chunk`] before sending if the service would exceed its announced
  /// `Content-Length`.
  fn send_fixed_chunk(&mut self, data: &[u8]) {
    if !self.admit_fixed_chunk(data.len()) {
      return;
    }
    self.send(data);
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

  /// The service's reply has ended: the head if none of the reply was sent, the last chunk (for
  /// chunked HTTP/1.1 replies alone — never for fixed `Content-Length` replies), then the next
  /// request or the connection's end.
  pub fn reply_end(&mut self) {
    let Some(begun) = self.begin_reply() else {
      return;
    };
    if let Some(total) = begun.fixed_len {
      let sent = match &self.state {
        State::Reply { reply, .. } => reply.fixed_sent,
        _ => 0,
      };
      if !begun.omit_body && sent != total {
        self.abort_started();
        return;
      }
    } else if !begun.omit_body && begun.request.version == Version::Http11 {
      self.send(reply::LAST_CHUNK);
    }
    if self.failed() {
      return;
    }
    if begun.request.kept() {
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

/// Format: static root path `/` returned by `slates_http::head` for an absolute URI with no path
/// component (RFC 9110 §4.2.3).
const ROOT_PATH: &[u8] = b"/";

/// Derived: keep-alive buffer retention ceiling per connection (`slates_http::MAX_LINE`, RFC 9112
/// §3 single-line bound = 8000 B); covers HTTP request/response heads and small wire replies
/// (`info/refs`, `ls-refs`, Mercurial metadata) without retaining oversized bulk/pack buffers across
/// idle keep-alive turns.
pub const KEEP_ALIVE_BUF_CAP: usize = slates_http::MAX_LINE;

/// Format: framing and connection field names owned by the edge across both served and refused
/// heads (RFC 9112 §6.1, §6.3, §9.6).
const OWNED_FRAMING_FIELDS: [&[u8]; 3] = [b"content-length", b"transfer-encoding", b"connection"];

/// Format: upper bound on static HTTP/1.1 response head framing bytes (`HTTP/1.1 200 \r\n`,
/// `Content-Length: <u64::MAX>\r\n`, `Connection: close\r\n`, and terminating `\r\n`).
const HEAD_FRAMING_OVERHEAD: usize = 72;

/// Format: separator and line-ending bytes per rendered HTTP header field (`": "` + `"\r\n"`,
/// RFC 9112 §5).
const FIELD_SEPARATOR_BYTES: usize = 4;

/// Resolves [`StatusMode::AtHeadUnlessBuffered`] into [`StatusMode::Streamed`] when the complete
/// request body is already buffered, or [`StatusMode::AtHead`] otherwise.
fn resolve_status_mode(status: StatusMode, body_buffered: bool) -> StatusMode {
  match status {
    StatusMode::AtHeadUnlessBuffered if body_buffered => StatusMode::Streamed,
    StatusMode::AtHeadUnlessBuffered => StatusMode::AtHead,
    other => other,
  }
}

/// Pre-reserves an unallocated response head buffer once per connection so the first head render
/// avoids multiple small reallocations while steady-state keep-alive requests reuse the buffer.
fn reserve_head_if_unallocated<N, V>(buf: &mut Vec<u8>, status: Status, fields: &[(N, V)])
where
  N: AsRef<[u8]>,
  V: AsRef<[u8]>,
{
  if buf.capacity() != 0 {
    return;
  }
  let mut estimate = HEAD_FRAMING_OVERHEAD.saturating_add(status.reason.len());
  for (name, value) in fields {
    estimate = estimate
      .saturating_add(name.as_ref().len())
      .saturating_add(value.as_ref().len())
      .saturating_add(FIELD_SEPARATOR_BYTES);
  }
  buf.reserve(estimate);
}

/// Clears `buf` while retaining small capacity (`<= KEEP_ALIVE_BUF_CAP`) for keep-alive reuse, or
/// drops oversized backing allocations immediately.
fn clear_bounded(buf: &mut Vec<u8>) {
  if buf.capacity() > KEEP_ALIVE_BUF_CAP {
    *buf = Vec::new();
  } else {
    buf.clear();
  }
}

/// Whether `fields` carries a framing or connection field that the edge itself emits on a head.
fn has_owned_framing_pairs<N, V>(fields: &[(N, V)]) -> bool
where
  N: AsRef<[u8]>,
{
  fields.iter().any(|(name, _)| {
    OWNED_FRAMING_FIELDS
      .iter()
      .any(|reserved| name.as_ref().eq_ignore_ascii_case(reserved))
  })
}

/// Whether `fields` contains no edge-owned framing/connection headers and every field passes
/// [`slates_http::reply::fields_valid`] (RFC 9110 §5.5, §5.6.2; zero allocations).
fn allows_pairs<N, V>(fields: &[(N, V)]) -> bool
where
  N: AsRef<[u8]>,
  V: AsRef<[u8]>,
{
  !has_owned_framing_pairs(fields) && reply::fields_valid(fields)
}

/// Whether `fields` contains no edge-owned framing/connection headers and every field is valid.
fn allows_reply_fields(fields: &ReplyFields) -> bool {
  match fields {
    ReplyFields::Static(static_fields) => allows_pairs(static_fields),
    ReplyFields::Owned(owned_fields) => allows_pairs(owned_fields),
  }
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

/// Validates `status` and fixed body `length` against RFC 9110 §6.4.1, §8.6, and §15.3.6.
fn fixed_framing(status: Status, length: u64) -> Option<Body> {
  if !(Status::OK.code..=LAST_CODE).contains(&status.code) || !valid_reason(status.reason) {
    return None;
  }
  match status.code {
    NO_CONTENT | NOT_MODIFIED => (length == 0).then_some(Body::Empty),
    RESET_CONTENT => (length == 0).then_some(Body::Length(0)),
    _ => Some(Body::Length(length)),
  }
}

/// Validates `status` and `body_len` against RFC 9110 §6.4.1, §8.6, and §15.3.6 and the
/// connection's `room` bound, returning the reply framing or `None` when the refusal must fall back
/// to `500 Internal Server Error`.
fn refusal_framing(status: Status, body_len: usize, room: u64) -> Option<Body> {
  let len = u64::try_from(body_len).ok().filter(|len| *len <= room)?;
  fixed_framing(status, len)
}

/// Framing for a streaming (non-fixed-length) reply.
fn streaming_framing(request: Request, status: Status) -> Body {
  match request.version {
    _ if status.code == NO_CONTENT => Body::Empty,
    Version::Http11 => Body::Chunked,
    Version::Http10 => Body::UntilClose,
  }
}

/// Framing for a reply with optional fixed length `fixed_len`.
fn reply_framing(
  request: Request,
  status: Status,
  fixed_len: Option<u64>,
) -> Result<Body, BadField> {
  match fixed_len {
    Some(length) => fixed_framing(status, length).ok_or(BadField),
    None => Ok(streaming_framing(request, status)),
  }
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

#[cfg(test)]
#[path = "tests/connection.rs"]
mod tests;
