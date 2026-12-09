//! Mercurial's HTTP version 1 served (A-650 part 1; §4.17.3 "The wire surface"; 7.2's `wireprotoserver.py`
//! `handlewsgirequest`, `_callhttp`, `_httpresponsetype` and `httpv1protocolhandler` \[C\]): a request's command and
//! arguments read through A-569's codecs ([`crate::http`]), the command answered as the session answers it (its
//! dispatch over the HTTP transport, [`session`]), and the answer framed as 7.2 frames it over HTTP.
//!
//! **A request.** Its command is the query's last `cmd` field; its arguments are read by 7.2's spec for the command
//! from the query and either the body's front (`X-HgArgs-Post`) or the numbered `X-HgArg-<N>` headers. One naming no
//! command of 7.2's table is answered as 7.2 answers a wire request it cannot serve ("requested wire protocol command
//! is not available over HTTP"); a request that is no wire request at all (hgweb's pages) is its caller's to route.
//!
//! **An answer** (`_callhttp`). A string is `application/mercurial-0.1`, as it is. An error is `application/hg-error`,
//! its words the body, ended by a line end as 7.2 forwards an abort (`exc.message + b'\n'`), or 7.2's own words where
//! 7.2 has them. A stream (`getbundle`'s) is `application/mercurial-0.2` to a client that reads `0.2` and names an
//! engine this crate writes: a byte giving the engine's name's length, the name, then the stream as that engine
//! compresses it; to any other client, `application/mercurial-0.1` compressed by zlib, which every client inflates
//! (`_httpresponsetype`). The abort part 7.2 answers a refused bundle2 request with goes uncompressed to a `0.2`
//! client, as 7.2 sends it. Every answer here is a `200`: hgweb's statuses (401, 403, 404, 405) are decided by the
//! caller from the request's head, before this module is asked.
//!
//! **Compression is the caller's** ([`Compressor`]): the engine among those the client reads, in the client's order,
//! and the level within the engine's range, which §4.17.3 learns from the connection's delivery rate and the
//! repository's own compression speed and ratio. An engine the client does not read is refused, never sent. Every
//! byte of an answer is charged to the request's admission before it is made, a compressed stream's at its engine's
//! documented bound ([`compression::bound`]).
//!
//! **A push** (A-680 part 2b; 7.2's `wireprotov1server.unbundle` and `_callhttp`). [`unbundle_request`] reads
//! `unbundle`'s `heads` argument by its spec and takes the body after any arguments there as the bundle; the caller
//! lands the push (`crate::push`'s steps over the repository it holds) and [`pushed`] frames what it came to as 7.2
//! frames each answer of `unbundle`: a bundle2 reply (accepted, or holding its error part) in
//! `application/mercurial-0.1` as it is, with no engine whatever the client reads (`streamreslegacy`); a refusal before
//! the bundle2 was processed as `pusherr` in `0.1` (`0`, a line end, the words, a line end); a bundle1 in 7.2's
//! `bundle2required` words, out of band.
//!
//! **A `pushkey`** (A-758, [`super::keys`]) is landed as a push of one advisory `pushkey` part through the same caller:
//! [`pushkey_request`] reads its four arguments and writes that push, or answers a namespace no key is moved in at once,
//! and [`pushkeyed`] frames what the push came to as the command's string in `application/mercurial-0.1` (`1` or `0`,
//! then any words for the client). A `batch` holding a `pushkey` call is answered by its caller a call at a time
//! ([`batch_request`], [`session::Batch`]), the call's push landed between its neighbours, and only over `POST`, as
//! 7.2 checks a batched call's `push` permission.
//!
//! **Stricter than 7.2, on purpose.** A named argument the request lacks, or post arguments that are not a length
//! within the body, is answered out of band, where 7.2's `KeyError` and `int()` end in a `500`; so is a `heads` item
//! that is not hexadecimal, where 7.2's `bin` fails.
//!
//! **Differs from 7.2, on purpose.** Over HTTP 7.2 captures what its server prints while it takes a push (`adding
//! changesets`, `added 1 changesets with 1 changes to 1 files`; `exchange.unbundle`'s `captureoutput` for a `remote:http`
//! URL) into `output` parts of the reply, which its client prints after `remote:`. They are its progress words, not the
//! push's answer: no part a client acts on, so a reply here carries none of them, as a push over SSH here prints none.

use super::Refusal;
use super::getbundle::{Answering, Store};
use super::keys;
use super::session::{
  self, Answer, BUNDLE2_REQUIRED, Batch, Refused, Transport, dispatch, spec_of,
};
use crate::compression::{self, Engine};
use crate::http::{self, MEDIA_TYPE_ERROR, MEDIA_TYPE_V1, MEDIA_TYPE_V2, ProtocolCaps, Request};
use crate::push::Outcome;
use crate::push::check::{self, HeadsArgument, HeadsArgumentRefusal};
use crate::push::reply::Reply;
use crate::read::to_u64;
use crate::{Admission, PastAdmission};

/// Format: the protocol capability a client that reads `application/mercurial-0.2` sends (`X-HgProto`).
const READS_V2: &[u8] = b"0.2";

/// Format: the line end that ends an error's words, as 7.2 forwards an abort over HTTP (`exc.message + b'\n'`).
const LINE_END: u8 = b'\n';

/// Format: the bytes before an `application/mercurial-0.2` body's engine name: the one byte giving its length
/// (`genversion2`).
const V2_LENGTH_BYTE: u64 = 1;

/// Format: the commands 7.2's table marks `push` (`wireprotov1server`'s `permission=b'push'`); every other command it
/// holds is `pull`.
const PUSH_COMMANDS: [&[u8]; 2] = [b"pushkey", b"unbundle"];

/// Format: the command a push's bundle is sent with, and the argument its spec names (`unbundle`, `heads`).
pub const UNBUNDLE: &[u8] = b"unbundle";
/// Format: see [`UNBUNDLE`].
const HEADS: &[u8] = b"heads";

/// Format: the command a batch is sent as, and the argument its spec names (`batch`, `cmds`).
pub const BATCH: &[u8] = b"batch";
/// Format: see [`BATCH`].
const CMDS: &[u8] = b"cmds";

/// Format: the bytes `pusherr` frames its words with (`0` and a line end before them, a line end after).
const PUSH_ERROR_FRAMING: u64 = 3;

/// What a command asks of its caller's principal, as 7.2's table states it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
  /// A read: every command but the two that push.
  Pull,
  /// A push: `pushkey` and `unbundle`.
  Push,
}

/// The permission `command` needs, `None` for a name 7.2's table lacks: a request naming such a command, or none, is
/// no wire request, and 7.2 hands it to hgweb.
pub fn permission(command: &[u8]) -> Option<Permission> {
  spec_of(command).map(|_| {
    if PUSH_COMMANDS.contains(&command) {
      Permission::Push
    } else {
      Permission::Pull
    }
  })
}

/// The command a request's query names, decoded: its last `cmd` field, as hgweb reads it; `None` where it names none.
/// The query's decoded fields are charged to `admission`, and freed.
pub fn command(query: &[u8], admission: &mut Admission) -> Result<Option<Vec<u8>>, http::Refusal> {
  let mut buffer = Vec::new();
  let request = Request {
    query,
    headers: &[],
    body: &[],
  };
  let fields = http::fields(&request, admission, &mut buffer)?;
  Ok(fields.command().map(<[u8]>::to_vec))
}

/// A stream answer's media type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Media {
  /// `application/mercurial-0.1`: zlib, the one engine every client inflates.
  V1,
  /// `application/mercurial-0.2`: the engine its header names.
  V2,
}

/// A stream answer's compression: its engine and the level it compresses at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Compression {
  /// The engine.
  pub engine: Engine,
  /// The level, within the engine's [`Engine::levels`].
  pub level: i32,
}

/// What chooses a stream answer's compression (§4.17.3 "Learned tunables", the response compression's row).
pub trait Compressor {
  /// The compression for a stream of `length` bytes answered in `media`, its engine one of `engines` (the client's
  /// order: those it names that this crate writes, or zlib alone for `application/mercurial-0.1`).
  fn choose(&mut self, media: Media, engines: &[Engine], length: u64) -> Compression;
}

/// An HTTP answer: its media type and body, and the refusal an error or an abort reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answered {
  /// The media type: the reply's `Content-Type`.
  pub media_type: &'static [u8],
  /// The body.
  pub body: Vec<u8>,
  /// Why the request was refused, where the answer is an error or an abort.
  pub refused: Option<Refused>,
}

/// Answers `request` from `store` (the module doc): `capabilities` advertising `header_line` as `httpheader`, a stream
/// compressed as `compressor` chooses, everything held charged to `admission`.
pub fn answer(
  store: &impl Store,
  request: &Request<'_>,
  header_line: u64,
  compressor: &mut impl Compressor,
  admission: &mut Admission,
) -> Answered {
  match begin(store, request, header_line, compressor, admission) {
    Begun::Answered(answered) => answered,
    Begun::Streamed(mut streamed) => {
      let mut body = Vec::new();
      loop {
        match streamed.step(store, admission, &mut body) {
          // A step that asks the changeset store between steps cannot be answered whole (`Store::stored_now`).
          Ok(true) if crate::render::StoreWants::wants(&*streamed).is_some() => {
            return error(Refused::Serve(super::Refusal::Store {
              what: "a file revision read from the changeset store between steps",
            }));
          }
          Ok(true) => {}
          Ok(false) => {
            return Answered {
              media_type: streamed.media_type(),
              body,
              refused: None,
            };
          }
          Err(refused) => return error(refused),
        }
      }
    }
  }
}

/// What [`begin`] began: an answer made whole, or a `getbundle`'s, made a slice at a time.
pub enum Begun {
  /// An answer made whole.
  Answered(Answered),
  /// A `getbundle`'s answer, streamed.
  Streamed(Box<Streamed>),
}

/// A `getbundle`'s answer over HTTP made a slice at a time (A-745; §4.17.1 "A fetch's answer"): its media type known
/// when it begins, its body made by [`Streamed::step`], each step lent the served view anew and a room of its own, the
/// stream compressed as it is made ([`compression::StreamCompressor`]).
pub struct Streamed {
  /// The media type.
  media_type: &'static [u8],
  /// The body's `0.2` header, until the first step writes it.
  head: Option<Vec<u8>>,
  /// The stream's compressor.
  compressor: compression::StreamCompressor,
  /// Its engine, whose bound is charged before each slice is compressed.
  engine: Engine,
  /// Cumulative uncompressed bytes fed into the compressor so the caller's learned estimator can
  /// measure both compression ratio and throughput (bytes/ns).
  plain_bytes: u64,
  /// A slice made and not yet compressed, its bound refused: compressed first by the next step, within its room.
  pending: Option<(Vec<u8>, bool)>,
  /// Reusable buffer for uncompressed answer slices so `Streamed::step` does not allocate per turn.
  scratch: Vec<u8>,
  /// Mathematically exact HTTP response body byte length when known before the first byte
  /// (uncompressed `stream_out` or `stream2` over a sized repository), enabling exact
  /// `Content-Length` without chunked encoding (LR-3).
  exact_wire_len: Option<u64>,
  /// The answer.
  answering: session::Producing,
}

std::thread_local! {
  /// Non-vacuity counter: uncompressed [`Streamed::step`] calls written directly into `out`
  /// without an intermediate `self.scratch` copy or double room charge.
  static UNCOMPRESSED_DIRECT_WRITES: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Non-vacuity counter: total `Engine::Uncompressed` direct writes executed by [`Streamed::step`]
/// on this thread.
pub fn uncompressed_direct_writes() -> u64 {
  UNCOMPRESSED_DIRECT_WRITES.with(core::cell::Cell::get)
}

impl crate::render::StoreWants for Streamed {
  fn wants(&self) -> Option<&crate::render::Want> {
    self.answering.wants()
  }

  fn give_rows(&mut self, rows: Vec<Vec<Option<crate::render::StoredRevision>>>) {
    self.answering.give_rows(rows);
  }

  fn give_chunks(&mut self, chunks: Vec<Vec<u8>>) {
    self.answering.give_chunks(chunks);
  }

  fn give_chunks_flat(&mut self, chunks: crate::render::FlatChunks) {
    self.answering.give_chunks_flat(chunks);
  }

  fn give_texts(&mut self, texts: Vec<Vec<u8>>) {
    self.answering.give_texts(texts);
  }

  fn texts_past(&mut self) {
    self.answering.texts_past();
  }

  fn reads_tags(&self) -> bool {
    self.answering.reads_tags()
  }

  fn reads_logs(&self) -> bool {
    self.answering.reads_logs()
  }
}

impl Streamed {
  /// Its stream clone's steps and reads by stage since the last take ([`session::Producing::take_stream_tally`]).
  pub fn take_stream_tally(&mut self) -> Option<crate::render::StageTally> {
    self.answering.take_stream_tally()
  }

  /// Peeks the next contiguous batch of stored chunk places needed after the currently buffered
  /// chunk batch is consumed, bounded to `room` bytes (and `u32::MAX`), without mutating state.
  pub fn peek_next_chunks(&self, room: u64) -> Option<Vec<crate::render::StoredPlace>> {
    self.answering.peek_next_chunks(room)
  }

  /// Configures cooperative gathering continuation and pipelined chunk-batch sizing for live
  /// async shard turns ([`crate::render::Streaming::set_stream_pacing`]).
  pub fn set_stream_pacing(
    &mut self,
    cooperative_yield: Option<(fn() -> bool, u64)>,
    chunk_batch_cap: Option<u64>,
  ) {
    self
      .answering
      .set_stream_pacing(cooperative_yield, chunk_batch_cap);
  }

  /// Mathematically exact HTTP response body byte length when known upfront for an uncompressed
  /// stream (`stream_out` or `stream2` over a sized repository), or `None` when compressed or
  /// dynamic so `Content-Length` can never mismatch emitted bytes (LR-3).
  pub fn exact_wire_len(&self) -> Option<u64> {
    if self.engine != Engine::Uncompressed {
      return None;
    }
    self.exact_wire_len
  }

  /// Estimated total HTTP response body bytes once a stream clone's count stage completes
  /// (`Counted::Served`), including any `application/mercurial-0.2` engine header
  /// (`1 + engine.wire_name().len()`) and outer compression bound, used to pre-size
  /// `BulkRecorder` cleanly within shard admission ceilings.
  pub fn stream_byte_hint(&self) -> Option<u64> {
    let payload = self.answering.stream_byte_hint()?;
    let v2_head = if self.media_type == MEDIA_TYPE_V2 {
      V2_LENGTH_BYTE.saturating_add(to_u64(self.engine.wire_name().len()))
    } else {
      0
    };
    Some(v2_head.saturating_add(compression::bound(self.engine, payload)))
  }

  /// Extracts one ready stored chunk batch from a changegroup walk (`W12-A2b` `BulkPool` seam).
  pub fn take_decode_batch(
    &mut self,
    budget: super::getbundle::DecodeBudget,
    step_copy: crate::render::StepCopy,
  ) -> Option<super::getbundle::PendingDecodeBatch> {
    self.answering.take_decode_batch(budget, step_copy)
  }

  /// Installs a [`super::getbundle::DecodedChunkBatch`] produced on the `decode_chunks_batch` seam.
  pub fn give_decoded_batch(&mut self, batch: super::getbundle::DecodedChunkBatch) {
    self.answering.give_decoded_batch(batch);
  }

  /// The answer's media type: the reply's `Content-Type`.
  pub fn media_type(&self) -> &'static [u8] {
    self.media_type
  }

  /// The compression engine chosen for this streamed answer.
  pub fn engine(&self) -> Engine {
    self.engine
  }

  /// Cumulative uncompressed bytes handed to the compressor across all steps so far.
  pub fn plain_bytes(&self) -> u64 {
    self.plain_bytes
  }

  /// Appends the body's next slice to `out`, what it makes charged to `room`: whether more follow. Refused, the body
  /// cannot be finished, and its owner ends the reply unfinished.
  pub fn step(
    &mut self,
    store: &impl Store,
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refused> {
    if let Some(head) = self.head.take() {
      out.extend_from_slice(&head);
    }
    if self.engine == Engine::Uncompressed && self.pending.is_none() {
      let before_out = out.len();
      let more = self
        .answering
        .step(store, room, out)
        .map_err(Refused::Serve)?;
      let written = to_u64(out.len().saturating_sub(before_out));
      self.plain_bytes = self.plain_bytes.saturating_add(written);
      if written > 0 {
        UNCOMPRESSED_DIRECT_WRITES.with(|count| count.set(count.get().saturating_add(1)));
      }
      return Ok(more);
    }
    let (mut plain, more) = match self.pending.take() {
      Some(pending) => pending,
      None => {
        let mut plain = core::mem::take(&mut self.scratch);
        plain.clear();
        let stepped = self
          .answering
          .step(store, room, &mut plain)
          .map_err(Refused::Serve);
        let more = match stepped {
          Ok(more) => more,
          Err(err) => {
            self.scratch = plain;
            return Err(err);
          }
        };
        (plain, more)
      }
    };
    if let Err(past) = room.charge(compression::bound(self.engine, to_u64(plain.len()))) {
      self.pending = Some((plain, more));
      return Err(Refused::from(past));
    }
    self.plain_bytes = self.plain_bytes.saturating_add(to_u64(plain.len()));
    let put = self
      .compressor
      .put(&plain, out)
      .map_err(Refused::Compression);
    plain.clear();
    self.scratch = plain;
    put?;
    if !more {
      self.compressor.finish(out).map_err(Refused::Compression)?;
    }
    Ok(more)
  }
}

/// Answers `request` from `store` as [`answer`] does, but a `getbundle` whose answer begins is handed back to be made a
/// slice at a time ([`Streamed`], A-745); everything held charged to `admission`.
pub fn begin(
  store: &impl Store,
  request: &Request<'_>,
  header_line: u64,
  compressor: &mut impl Compressor,
  admission: &mut Admission,
) -> Begun {
  let mut buffer = Vec::new();
  let fields = match http::fields(request, admission, &mut buffer) {
    Ok(fields) => fields,
    Err(refusal) => return Begun::Answered(error(Refused::Http(refusal))),
  };
  let named = fields
    .command()
    .and_then(|command| spec_of(command).map(|spec| (command, spec)));
  let Some((command, spec)) = named else {
    return Begun::Answered(not_available());
  };
  let arguments = match fields.arguments(spec, admission) {
    Ok(arguments) => arguments,
    Err(refusal) => return Begun::Answered(error(Refused::Http(refusal))),
  };
  let transport = Transport::Http { header_line };
  if command == b"stream_out"
    && let Some((index, _)) = store.revlogs()
  {
    // 7.2's `streamreslegacy`: the revlogs as they are, in `application/mercurial-0.1`, never compressed.
    return Begun::Streamed(Box::new(Streamed {
      media_type: MEDIA_TYPE_V1,
      head: None,
      compressor: compression::StreamCompressor::Uncompressed,
      engine: Engine::Uncompressed,
      exact_wire_len: crate::render::exact_v1_wire_len(index),
      plain_bytes: 0,
      pending: None,
      scratch: Vec::new(),
      answering: session::Producing::Revlogs(Box::default()),
    }));
  }
  if command == b"lookup"
    && let Some(key) = arguments.get(spec, b"key")
  {
    // A name that reaches the tags reads the heads' `.hgtags` from the changeset store first (A-767 C1, main's ruling
    // (A)), between steps; its answer is 7.2's string answer, `application/mercurial-0.1` uncompressed.
    match session::lookup_begun(store, key, transport, admission) {
      Ok(Some(looking)) => {
        return Begun::Streamed(Box::new(Streamed {
          media_type: MEDIA_TYPE_V1,
          head: None,
          compressor: compression::StreamCompressor::Uncompressed,
          engine: Engine::Uncompressed,
          exact_wire_len: None,
          plain_bytes: 0,
          pending: None,
          scratch: Vec::new(),
          answering: looking,
        }));
      }
      Ok(None) => {}
      Err(refusal) => return Begun::Answered(error(Refused::Serve(refusal))),
    }
  }
  if command == b"getbundle" {
    let asked = session::getbundle_asked(&arguments);
    let (answered, refused) = match Answering::begin(store, &asked, admission) {
      Ok(answering) => {
        let prefer_uncompressed = answering.is_stream2();
        let answering = session::Producing::Bundle(Box::new(answering));
        return match streaming(
          answering,
          prefer_uncompressed,
          request,
          compressor,
          admission,
        ) {
          Ok(streamed) => Begun::Streamed(Box::new(streamed)),
          Err(refused) => Begun::Answered(error(refused)),
        };
      }
      Err(refusal) => session::getbundle_refused(refusal, transport),
    };
    return Begun::Answered(answered_of(
      (answered, refused),
      request,
      compressor,
      admission,
    ));
  }
  let answered = dispatch(store, transport, command, spec, &arguments, admission);
  Begun::Answered(answered_of(answered, request, compressor, admission))
}

/// A `getbundle`'s answer begun: its media and compression chosen as [`streamed`] chooses them for a stream whose
/// length is not known (or uncompressed when `prefer_uncompressed` holds, e.g. `STREAM2` stream clones whose
/// revlog payloads are sent raw as in Mercurial 7.2), and its `0.2` header made.
fn streaming(
  mut answering: session::Producing,
  prefer_uncompressed: bool,
  request: &Request<'_>,
  compressor: &mut impl Compressor,
  admission: &mut Admission,
) -> Result<Streamed, Refused> {
  let caps = http::protocol_caps(request, admission)?;
  let unknown = u64::MAX;
  let (media, choice) = if caps.has(READS_V2) {
    let engines = readable(&caps, admission)?;
    if engines.is_empty() {
      let choice = if prefer_uncompressed {
        Compression {
          engine: Engine::Zlib,
          level: 0,
        }
      } else {
        compressor.choose(Media::V1, &[Engine::Zlib], unknown)
      };
      (Media::V1, choice)
    } else if prefer_uncompressed && engines.contains(&Engine::Uncompressed) {
      (
        Media::V2,
        Compression {
          engine: Engine::Uncompressed,
          level: 0,
        },
      )
    } else {
      let choice = compressor.choose(Media::V2, &engines, unknown);
      if !engines.contains(&choice.engine) {
        return Err(Refused::EngineNotRead {
          engine: choice.engine,
        });
      }
      (Media::V2, choice)
    }
  } else {
    let choice = if prefer_uncompressed {
      Compression {
        engine: Engine::Zlib,
        level: 0,
      }
    } else {
      compressor.choose(Media::V1, &[Engine::Zlib], unknown)
    };
    (Media::V1, choice)
  };
  if media == Media::V1 && choice.engine != Engine::Zlib {
    return Err(Refused::EngineNotRead {
      engine: choice.engine,
    });
  }
  let mut head = Vec::new();
  let media_type = match media {
    Media::V1 => MEDIA_TYPE_V1,
    Media::V2 => {
      http::encode_v2_header(choice.engine.wire_name(), &mut head).map_err(|_| {
        Refused::EngineNotRead {
          engine: choice.engine,
        }
      })?;
      MEDIA_TYPE_V2
    }
  };
  let compressor = compression::StreamCompressor::new(choice.engine, choice.level)
    .map_err(Refused::Compression)?;
  if let session::Producing::Bundle(bundle) = &mut answering {
    bundle.set_compression_engine(choice.engine);
  }
  let exact_wire_len = if choice.engine == Engine::Uncompressed {
    answering
      .exact_wire_len()
      .and_then(|len| u64::try_from(head.len()).ok()?.checked_add(len))
  } else {
    None
  };
  Ok(Streamed {
    media_type,
    head: Some(head),
    compressor,
    engine: choice.engine,
    exact_wire_len,
    plain_bytes: 0,
    pending: None,
    scratch: Vec::new(),
    answering,
  })
}

/// A session's answer and its refusal as an HTTP answer: a stream compressed as `compressor` chooses.
fn answered_of(
  (answered, refused): (Answer, Option<Refused>),
  request: &Request<'_>,
  compressor: &mut impl Compressor,
  admission: &mut Admission,
) -> Answered {
  match answered {
    Answer::Bytes(body) => Answered {
      media_type: MEDIA_TYPE_V1,
      body,
      refused,
    },
    Answer::Legacy(body) => Answered {
      media_type: MEDIA_TYPE_V1,
      body,
      refused,
    },
    Answer::OutOfBand(words) => Answered {
      media_type: MEDIA_TYPE_ERROR,
      body: ended(words),
      refused,
    },
    Answer::Stream {
      stream,
      prefer_uncompressed,
    } => match streamed(&stream, prefer_uncompressed, request, compressor, admission) {
      Ok((media_type, body)) => Answered {
        media_type,
        body,
        refused,
      },
      Err(refused) => error(refused),
    },
  }
}

/// What an HTTP `unbundle` brings (the module doc's push): its `heads` argument, read by `unbundle`'s spec from the query
/// and the `X-HgArg` headers or the body's front, and its bundle, the body after any arguments there; or, out of band,
/// the answer to arguments that cannot be read. Everything read is charged to `admission`.
pub fn unbundle_request<'r>(
  request: &Request<'r>,
  admission: &mut Admission,
) -> Result<(HeadsArgument, &'r [u8]), Answered> {
  let mut buffer = Vec::new();
  let fields = http::fields(request, admission, &mut buffer)
    .map_err(|refusal| error(Refused::Http(refusal)))?;
  let spec = spec_of(UNBUNDLE).ok_or_else(not_available)?;
  let arguments = fields
    .arguments(spec, admission)
    .map_err(|refusal| error(Refused::Http(refusal)))?;
  let value = arguments
    .get(spec, HEADS)
    .ok_or_else(|| error(Refused::MissingArgument { name: HEADS }))?;
  let heads = check::heads_argument(value, admission).map_err(|refusal| {
    error(match refusal {
      HeadsArgumentRefusal::NotHex { at } => Refused::Serve(Refusal::NodeList { at }),
      HeadsArgumentRefusal::PastAdmission(past) => Refused::from(past),
    })
  })?;
  let bundle = http::payload(request).map_err(|refusal| error(Refused::Http(refusal)))?;
  Ok((heads, bundle))
}

/// What an HTTP `pushkey` brings (the module doc's `pushkey`): the push it is landed as, its arguments read by the
/// command's spec as `unbundle`'s are; or the answer made at once, to arguments that cannot be read or to a namespace
/// no key is moved in. Everything read and written is charged to `admission`.
pub fn pushkey_request(
  request: &Request<'_>,
  admission: &mut Admission,
) -> Result<Vec<u8>, Answered> {
  let mut buffer = Vec::new();
  let fields = http::fields(request, admission, &mut buffer)
    .map_err(|refusal| error(Refused::Http(refusal)))?;
  let spec = spec_of(keys::COMMAND).ok_or_else(not_available)?;
  let arguments = fields
    .arguments(spec, admission)
    .map_err(|refusal| error(Refused::Http(refusal)))?;
  let asked = keys::request(&arguments, spec).map_err(error)?;
  let refusal = match keys::bundle(&asked, admission) {
    Ok(bundle) => return Ok(bundle),
    Err(refusal) => refusal,
  };
  Err(match keys::refused(refusal, &asked, admission) {
    Ok(body) => Answered {
      media_type: MEDIA_TYPE_V1,
      body,
      refused: Some(Refused::Pushkey(refusal)),
    },
    Err(past) => error(Refused::from(past)),
  })
}

/// The answer to a `pushkey` over HTTP that the push driver came to `outcome` on (the module doc's `pushkey`): the
/// command's string in `application/mercurial-0.1`, charged to `admission` first.
pub fn pushkeyed(outcome: &Outcome, admission: &mut Admission) -> Answered {
  match keys::answer(outcome, admission) {
    Ok(body) => Answered {
      media_type: MEDIA_TYPE_V1,
      body,
      refused: None,
    },
    Err(past) => error(Refused::from(past)),
  }
}

/// What an HTTP `batch` brings (the module doc's `pushkey`): its calls, read by `batch`'s spec as any request's
/// arguments are, for its caller to answer a call at a time ([`session::Batch`]), landing a `pushkey` call's push between
/// them; or the answer to arguments that cannot be read. Everything read is charged to `admission`.
pub fn batch_request(request: &Request<'_>, admission: &mut Admission) -> Result<Batch, Answered> {
  let mut buffer = Vec::new();
  let fields = http::fields(request, admission, &mut buffer)
    .map_err(|refusal| error(Refused::Http(refusal)))?;
  let spec = spec_of(BATCH).ok_or_else(not_available)?;
  let arguments = fields
    .arguments(spec, admission)
    .map_err(|refusal| error(Refused::Http(refusal)))?;
  let cmds = arguments.get(spec, CMDS).unwrap_or_default();
  Batch::begin(cmds, admission).map_err(error)
}

/// A batch's answer over HTTP: a string in `application/mercurial-0.1`, as any command's string is; a refusal of the
/// batch, out of band.
pub fn batched(answer: Result<Vec<u8>, Refused>) -> Answered {
  match answer {
    Ok(body) => Answered {
      media_type: MEDIA_TYPE_V1,
      body,
      refused: None,
    },
    Err(refused) => error(refused),
  }
}

/// The answer to a push over HTTP (the module doc's push): a reply in `application/mercurial-0.1` as it is, its length
/// charged to `admission` before it is written; a refusal before the bundle2 was processed as `pusherr`; a bundle1 in
/// 7.2's `bundle2required` words. A refused push reports [`Refused::Push`]; its words are in its answer.
pub fn pushed(outcome: &Outcome, admission: &mut Admission) -> Answered {
  match outcome {
    Outcome::Accepted(reply) => replied(reply, None, admission),
    Outcome::Refused(reply) => replied(reply, Some(Refused::Push), admission),
    Outcome::Unprocessed(words) => push_error(words, admission),
    Outcome::Bundle1 => Answered {
      media_type: MEDIA_TYPE_ERROR,
      body: BUNDLE2_REQUIRED.to_vec(),
      refused: Some(Refused::Serve(Refusal::NoBundle2)),
    },
  }
}

/// A push's reply in `0.1`, as it is, charged first; `refused` reports a reply holding an error part.
fn replied(reply: &Reply, refused: Option<Refused>, admission: &mut Admission) -> Answered {
  let unencodable = || {
    error(Refused::Serve(Refusal::Unencodable {
      what: "a push's reply",
    }))
  };
  let Ok(length) = reply.encoded_len() else {
    return unencodable();
  };
  if let Err(past) = admission.charge(length) {
    return error(Refused::from(past));
  }
  let mut body = Vec::new();
  match reply.encode(&mut body) {
    Ok(()) => Answered {
      media_type: MEDIA_TYPE_V1,
      body,
      refused,
    },
    Err(_) => unencodable(),
  }
}

/// 7.2's `pusherr` in `0.1` for `words`, charged first.
fn push_error(words: &[u8], admission: &mut Admission) -> Answered {
  if let Err(past) = admission.charge(to_u64(words.len()).saturating_add(PUSH_ERROR_FRAMING)) {
    return error(Refused::from(past));
  }
  let mut body = Vec::new();
  http::encode_push_error(words, &mut body);
  Answered {
    media_type: MEDIA_TYPE_V1,
    body,
    refused: Some(Refused::Push),
  }
}

/// The error answer for `refused`: its words, ended by a line end.
fn error(refused: Refused) -> Answered {
  Answered {
    media_type: MEDIA_TYPE_ERROR,
    body: ended(session::message(&refused)),
    refused: Some(refused),
  }
}

/// The answer to a request naming no command 7.2's table holds: 7.2's words, as 7.2 writes them.
fn not_available() -> Answered {
  let refused = Refused::NotAvailable;
  Answered {
    media_type: MEDIA_TYPE_ERROR,
    body: session::message(&refused),
    refused: Some(refused),
  }
}

/// `words` ended by a line end, unless they end with one.
fn ended(mut words: Vec<u8>) -> Vec<u8> {
  if words.last() != Some(&LINE_END) {
    words.push(LINE_END);
  }
  words
}

/// A stream's media type and body (the module doc): `0.2` in the chosen engine to a client that reads it and names one
/// this crate writes (uncompressed where 7.2 prefers that), else `0.1` in zlib.
fn streamed(
  stream: &[u8],
  prefer_uncompressed: bool,
  request: &Request<'_>,
  compressor: &mut impl Compressor,
  admission: &mut Admission,
) -> Result<(&'static [u8], Vec<u8>), Refused> {
  let caps = http::protocol_caps(request, admission)?;
  let length = to_u64(stream.len());
  if caps.has(READS_V2) {
    if prefer_uncompressed {
      let plain = Compression {
        engine: Engine::Uncompressed,
        level: 0,
      };
      return framed(stream, Media::V2, plain, admission);
    }
    let engines = readable(&caps, admission)?;
    if !engines.is_empty() {
      let choice = compressor.choose(Media::V2, &engines, length);
      return chosen(stream, Media::V2, choice, &engines, admission);
    }
  }
  let zlib = [Engine::Zlib];
  let choice = compressor.choose(Media::V1, &zlib, length);
  chosen(stream, Media::V1, choice, &zlib, admission)
}

/// The engines a `0.2` client reads that this crate writes, in its order (`clientcompressionsupport`), charged.
fn readable(caps: &ProtocolCaps, admission: &mut Admission) -> Result<Vec<Engine>, PastAdmission> {
  admission.charge_items::<Engine>(caps.engines().count())?;
  Ok(caps.engines().filter_map(Engine::for_wire_name).collect())
}

/// The stream framed in `choice`, refused where its engine is not one of `engines`.
fn chosen(
  stream: &[u8],
  media: Media,
  choice: Compression,
  engines: &[Engine],
  admission: &mut Admission,
) -> Result<(&'static [u8], Vec<u8>), Refused> {
  if !engines.contains(&choice.engine) {
    return Err(Refused::EngineNotRead {
      engine: choice.engine,
    });
  }
  framed(stream, media, choice, admission)
}

/// The stream compressed in `choice` behind `media`'s header, its bound charged first.
fn framed(
  stream: &[u8],
  media: Media,
  choice: Compression,
  admission: &mut Admission,
) -> Result<(&'static [u8], Vec<u8>), Refused> {
  let name = choice.engine.wire_name();
  let header = match media {
    Media::V1 => 0,
    Media::V2 => V2_LENGTH_BYTE.saturating_add(to_u64(name.len())),
  };
  admission
    .charge(header.saturating_add(compression::bound(choice.engine, to_u64(stream.len()))))?;
  let mut body = Vec::new();
  let media_type = match media {
    Media::V1 => MEDIA_TYPE_V1,
    Media::V2 => {
      http::encode_v2_header(name, &mut body).map_err(|_| Refused::EngineNotRead {
        engine: choice.engine,
      })?;
      MEDIA_TYPE_V2
    }
  };
  compression::compress(choice.engine, choice.level, stream, &mut body)
    .map_err(Refused::Compression)?;
  Ok((media_type, body))
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;
