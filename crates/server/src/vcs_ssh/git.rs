//! git's upload-pack behind the SSH edge (A-651 part 2; §4.17.2 "A fetch" and "Transports" item 2): A-640 part 2's one
//! entry point, `slates_git::upload::serve`, driven over an SSH session's standard input and output, the repository's
//! store lent a step at a time by the HTTP edge's [`StoreLender`] (A-625 part 3), so both edges reach a store one way.
//!
//! **The session.** Over SSH, upload-pack speaks first: the advertisement (`Asked::Advertise`) is written as soon as the
//! command starts. Then each request is accumulated incrementally from complete pkt-lines as the client's bytes arrive
//! (A-948: each complete pkt-line before the terminating flush is drained from the channel's input buffer into a
//! shard-bounded accumulator and reported in [`Stepped::consumed`] so the SSH edge emits `SSH_MSG_CHANNEL_WINDOW_ADJUST`
//! for partial-clone promisor fetches larger than the 256 KiB channel window, stopping strictly at the flush boundary so
//! pipelined bytes of the next request stay untouched), then served (`Asked::Request`) and answered. A flush alone ends
//! the session (`Answer::ends_session`), and the command exits 0. A request upload-pack refuses is answered in git's
//! words (`ERR`, or band 3 under `sideband-all`) and then ends the session with git's `die` status, 128, as git's own
//! server dies on such a request (`serve.c` at `e1ec09b2`: "invalid command", "unknown capability") \[C\]; bytes that are
//! no pkt-lines are handed to upload-pack whole (within the shard's room), which answers them so. The end of the client's
//! input before a request's first packet is whole ends the session, 0; its end inside a request is refused in git's words
//! with `die`'s status, as git's reader is gentle on the end of its input only until it has peeked a request's first
//! packet (`serve.c` `process_request` clears `PACKET_READ_GENTLE_ON_EOF` then, and `pkt-line.c` `get_packet_data` dies
//! at a later short read) \[C\].
//!
//! **Protocols.** A session is served at protocol v2, which git's client speaks over SSH by default (slates-git's
//! `upload` module doc: since git 2.26), asking for it through `GIT_PROTOCOL`, the session channel's one `env`. A
//! session at v0 or v1 is refused at its start, before any advertisement: an `ERR` line naming v2, the way upload-pack
//! refuses a request, then `die`'s status. slates-git answers those protocols statelessly, a whole request at a time as
//! smart HTTP sends them (A-640 part 3), but a v0 client over SSH negotiates in rounds on one stream, sending its wants
//! once and its haves round by round, so a stateless answer to its second round would have lost its wants. That session
//! is owed (GAPS).
//!
//! **Bounds.** Each request's answer is admitted what the repository's shard could admit when it began (the lender's
//! `room`, A-713; A-855: never one region, since its walk's tables grow with the repository), as the HTTP edge admits
//! one, and answered in turns as it does (A-745:
//! a fetch's pack's objects chosen within the shard's step quantum as the answer is written). An answer is written
//! one whole pkt-line's room a step (`pktline::MAX_LEN`, the format's own limit), and the edge steps the command again only
//! once that step's bytes have gone to the channel, so the output held is a packet at most. The unconsumed input held is
//! at most the channel's window, while an in-progress request's accumulated pkt-lines are bounded by the repository's
//! shard room ([`StoreLender::room`], A-948) and charged live against `ShardBudget` across concurrent seats
//! ([`StoreLender::charge_request`], [`StoreLender::release_request`]), refusing with git's `die` status past it while
//! still allowing a standalone session-ending `0000` flush to exit 0 under transient `shard < 4`.
//!
//! **git's keepalive** (A-722's on the fetch, as the HTTP edge's `vcs_http::git::upload`). An answer's step may write
//! nothing: its pack's objects still being chosen after the `packfile` section's head is written, or its source framing
//! nothing new. Once the answer has been silent for the keepalive interval (git's own five seconds,
//! `crate::config::GIT_KEEPALIVE_NS`, unless the site is given another), the step writes git's keepalive where the answer
//! may carry one (`Answer::write_keepalive`: inside a banded pack's section, as git's `create_pack_file` writes `0005\1`
//! while `pack-objects` is silent). Between requests the session waits on its client, and writes nothing.
//!
//! **The store.** A repository whose store the lender does not hold is not served (the site's not-served words). A
//! store that goes away mid-session ends it in the same words. A-662 holds each repository's store on its owner shard,
//! and the daemon's lender lends it from that map (`crate::vcs_store::upload::ShardStores`, A-682): each request's step
//! with the refs the session's principal may read, each step after it with the objects alone.

use slates_db::catalog::{Principal, RepositoryId};
use slates_git::Admission;
use slates_git::http::Version;
use slates_git::pktline::{self, MAX_LEN};
use slates_git::upload::{self, Answer, Asked, PackSource, Served, Written};

use super::site::{ClientGone, Command, GIT_DIE_STATUS, Next, Refused, Stepped};
use crate::vcs_http::git::StoreLender;
use crate::vcs_http::git::upload::{
  RequestChargeRefused, release_request_buffer, reserve_request_bytes, trim_request_buffer,
};

/// Format: git's error packet's prefix (gitprotocol-pack: an `ERR` pkt-line, whose reason the client shows).
const ERR: &[u8] = b"ERR ";

/// Why a session at protocol v0 or v1 is refused (the module doc's protocols), as its client shows it.
const VERSION_REFUSED: &[u8] =
  b"upload-pack serves protocol v2 alone over SSH: ask for it with git -c protocol.version=2";

/// What the session does once the answer being written has ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum After {
  /// Read the next request.
  Next,
  /// End the session: the request was a flush alone.
  End,
  /// End it as git's server dies: the request was refused.
  Die,
}

/// The words a session whose store is not held here ends with.
fn unheld() -> Refused {
  Refused {
    stderr: b"fatal: git-upload-pack is not served yet\n".to_vec(),
    exit_status: GIT_DIE_STATUS,
  }
}

/// The words git's reader dies with when its input ends inside a request (`pkt-line.c` `get_packet_data`).
fn hung_up() -> Refused {
  Refused {
    stderr: b"fatal: the remote end hung up unexpectedly\n".to_vec(),
    exit_status: GIT_DIE_STATUS,
  }
}

/// The words a session whose incoming request exceeds its shard's derived room ends with (A-948).
fn past_room() -> Refused {
  Refused {
    stderr: b"fatal: upload-pack: the request needs more room than the server admits\n".to_vec(),
    exit_status: GIT_DIE_STATUS,
  }
}

/// What `UploadCommand::serve` is answering (A-948: avoids cloning `self.request` across retries).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServeKind {
  /// The initial protocol-v2 capability advertisement.
  Advertise,
  /// The protocol-v2 command request currently stored in `UploadCommand::request`.
  Request,
}

/// Outcome of draining complete pkt-lines from the channel input buffer into [`IncomingRequest`].
enum Drain {
  /// Reached `Packet::Flush` ending a non-empty request; the integer is the bytes drained from `input`.
  Complete(usize),
  /// Malformed pkt-line bytes were drained into the request for upload-pack to answer `ERR`.
  Malformed(usize),
  /// Zero or more complete prefix pkt-lines were drained; awaiting more bytes or EOF.
  Partial(usize),
}

/// Outcome of scanning `UploadCommand::input` for the next protocol-v2 request (A-948).
enum Scan {
  /// A complete request ending at `Packet::Flush` (or malformed bytes to be refused by upload-pack),
  /// carrying the shard room queried once when this request began and the live budget bytes charged.
  Ready {
    request: Vec<u8>,
    consumed: usize,
    room: u64,
    charged: u64,
  },
  /// A standalone session-ending `0000` flush packet: exits 0 cleanly without encoding or forking.
  EndSession { consumed: usize },
  /// Only prefix packets were drained; awaiting more input or EOF.
  Partial { consumed: usize },
}

/// Format: Git's 4-byte `0000` flush packet, allowed to end an SSH session cleanly even when
/// transient shard room is below four bytes (A-948).
const SESSION_FLUSH: &[u8] = b"0000";

/// One Git protocol-v2 request being accumulated from the SSH channel within the repository
/// shard's room (A-948): draining complete pkt-lines incrementally lets the edge emit
/// `SSH_MSG_CHANNEL_WINDOW_ADJUST` past the 256 KiB channel window while charging the live shard
/// budget across concurrent seats.
struct IncomingRequest {
  /// Complete pkt-lines accumulated for the current request, never crossing its terminating flush.
  bytes: Vec<u8>,
  /// Shard room snapshot queried once from [`StoreLender::room`] when this request began.
  limit: u64,
  /// Remaining shard-derived request admission (`Admission::new(shard)`).
  room: Admission,
  /// Live shard-budget bytes charged via [`StoreLender::charge_request`] for `self.bytes`.
  charged: u64,
}

impl IncomingRequest {
  /// Starts an empty request accumulator bounded by `shard` bytes.
  fn new(shard: u64) -> Self {
    Self {
      bytes: Vec::new(),
      limit: shard,
      room: Admission::new(shard),
      charged: 0,
    }
  }

  /// Drops buffered bytes and returns any live shard-budget charge to `lender`.
  fn release_charge<L: StoreLender>(&mut self, lender: &mut L) {
    release_request_buffer(lender, &mut self.bytes, &mut self.charged);
  }

  /// Charges `count` bytes to `self.room` and actual `Vec::capacity()` growth to `lender`, and
  /// moves `input[..count]` into `self.bytes`.
  fn take_prefix<L: StoreLender>(
    &mut self,
    lender: &mut L,
    input: &mut Vec<u8>,
    count: usize,
  ) -> Result<(), Refused> {
    if count == 0 {
      return Ok(());
    }
    let len = u64::try_from(count).unwrap_or(u64::MAX);
    self.room.charge(len).map_err(|_| past_room())?;
    let max_cap = usize::try_from(self.limit).unwrap_or(usize::MAX);
    reserve_request_bytes(lender, &mut self.bytes, &mut self.charged, count, max_cap).map_err(
      |refused| match refused {
        RequestChargeRefused::BudgetExceeded => past_room(),
        RequestChargeRefused::StateUnlent => unheld(),
      },
    )?;
    self
      .bytes
      .extend_from_slice(input.get(..count).unwrap_or_default());
    input.drain(..count);
    Ok(())
  }

  /// Drains a terminating flush packet at the end of a non-empty request (standalone session-ending
  /// `0000` flushes are fast-pathed in [`UploadCommand::scan_request`] before creating
  /// [`IncomingRequest`] or querying [`StoreLender::room`], A-948).
  fn drain_flush<L: StoreLender>(
    &mut self,
    lender: &mut L,
    input: &mut Vec<u8>,
    at: usize,
    took: usize,
  ) -> Result<Drain, Refused> {
    let total = at.saturating_add(took);
    self.take_prefix(lender, input, total)?;
    Ok(Drain::Complete(total))
  }

  /// Whether `count` bytes would exceed the remaining shard admission.
  fn exceeds_room(&self, count: usize) -> bool {
    u64::try_from(count).unwrap_or(u64::MAX) > self.room.left()
  }

  /// Drains `at` complete prefix bytes and verifies any remaining partial packet fits in `self.room`.
  fn finish_partial<L: StoreLender>(
    &mut self,
    lender: &mut L,
    input: &mut Vec<u8>,
    at: usize,
  ) -> Result<Drain, Refused> {
    self.take_prefix(lender, input, at)?;
    if self.exceeds_room(input.len()) {
      return Err(past_room());
    }
    Ok(Drain::Partial(at))
  }

  /// Drains complete pkt-lines of the current request from `input` without crossing `Packet::Flush`.
  fn drain_from<L: StoreLender>(
    &mut self,
    lender: &mut L,
    input: &mut Vec<u8>,
  ) -> Result<Drain, Refused> {
    let base_offset = u64::try_from(self.bytes.len()).unwrap_or(u64::MAX);
    let mut at = 0usize;
    loop {
      let rest = input.get(at..).unwrap_or_default();
      let offset = base_offset.saturating_add(u64::try_from(at).unwrap_or(u64::MAX));
      match pktline::read(rest, offset) {
        Ok(None) => return self.finish_partial(lender, input, at),
        Ok(Some((pktline::Packet::Flush, took))) => {
          return self.drain_flush(lender, input, at, took);
        }
        Ok(Some((_, took))) => {
          at = at.saturating_add(took);
          if self.exceeds_room(at) {
            return Err(past_room());
          }
        }
        Err(_) => {
          let total = input.len();
          self.take_prefix(lender, input, total)?;
          return Ok(Drain::Malformed(total));
        }
      }
    }
  }
}

/// One upload-pack session over SSH (the module doc).
pub(crate) struct UploadCommand<L: StoreLender> {
  /// Where the store is lent.
  lender: L,
  /// The repository.
  repository: RepositoryId,
  /// The session's principal: the refs each request's step is lent are the ones it may read.
  reader: Principal,
  /// The protocol version the client asked for (`GIT_PROTOCOL`).
  version: Version,
  /// The client's input held, not yet consumed.
  input: Vec<u8>,
  /// In-progress protocol-v2 request accumulated from complete pkt-lines within the shard's room (A-948).
  incoming: Option<IncomingRequest>,
  /// Whether the client's input has ended.
  input_ended: bool,
  /// What the command wrote that the channel has not taken.
  out: Vec<u8>,
  /// Whether the advertisement was made.
  advertised: bool,
  /// Whether the store's versions were readied for a fetch (A-718): once, before the session's first fetch.
  readied: bool,
  /// The answer being written.
  answer: Option<Answer<<L::Packs as PackSource>::Pack>>,
  /// The generation a request's answer began on, held until the answer is written (A-745 rule 4).
  generation: Option<L::Hold>,
  /// The admission of the request it answers, lent to each step of its writing (A-653 continued (4)).
  admission: Admission,
  /// What follows it.
  after: After,
  /// How long an answer may write nothing before git's keepalive is written (the module doc).
  keepalive_ns: u64,
  /// When the session last wrote.
  last_written_ns: u64,
  /// The windows its answer brought back and has not let go (A-864 piece 3).
  resident: crate::vcs_http::git::upload::Resident,
  /// Bounded pipelined `Away`-window prefetch queue shared with HTTP Git upload-pack (W12-D),
  /// boxed lazily when streaming a pack to keep `ToolCommand::Upload` lean for idle/ref sessions.
  prefetch: Option<Box<crate::vcs_store::upload::PackPrefetch>>,
  /// The window a paused negotiation brought back in `read_through_held`, pinned until the next
  /// `write_answer` turn reads it (`vcs_store::read_through::Reading`).
  reading: crate::vcs_store::read_through::Reading,
  /// The request its answer answers, kept to make it again (A-864's readers).
  request: Vec<u8>,
  /// Live shard-budget bytes charged via [`StoreLender::charge_request`] for `self.request` (A-948).
  charged_request: u64,
  /// The room its answer was made within.
  admitted: u64,
  /// The let-go window its answer was last held for, until it writes again (A-864's readers' progress).
  last_away: Option<slates_git::store::packed::Waited>,
  /// What its answers have learned of the link (A-859 part A): nothing until a write of an answer waits for the client.
  pacing: crate::vcs_store::upload::Pacing,
  /// When its answer began to wait for room (A-855), until the room grows or its patience runs out.
  held_since: Option<u64>,
}

impl<L: StoreLender> UploadCommand<L> {
  /// A session of `reader` over the store of `repository` that `lender` lends, at protocol `version`, each request's
  /// answer admitted what its stores' shard could admit when it began (A-855); git's keepalive written after
  /// `keepalive_ns` of a silent answer.
  pub(crate) fn new(
    lender: L,
    (repository, reader): (RepositoryId, Principal),
    version: Version,
    keepalive_ns: u64,
  ) -> Self {
    Self {
      lender,
      repository,
      reader,
      version,
      input: Vec::new(),
      incoming: None,
      input_ended: false,
      out: Vec::new(),
      advertised: false,
      readied: false,
      answer: None,
      generation: None,
      admission: Admission::new(0),
      after: After::Next,
      keepalive_ns,
      last_written_ns: slates_rt::futures::now_ns(),
      resident: crate::vcs_http::git::upload::Resident::new(),
      prefetch: None,
      reading: crate::vcs_store::read_through::Reading::default(),
      request: Vec::new(),
      charged_request: 0,
      admitted: 0,
      last_away: None,
      pacing: crate::vcs_store::upload::Pacing::default(),
      held_since: None,
    }
  }

  /// Answers `asked` over the lent store in turns (A-745: a fetch's pack's objects chosen as the answer is written),
  /// within a fresh admission of what its repository's shard could admit now (A-855), kept for the
  /// answer's writing; refused when the store is no longer held.
  /// Answers `asked` as [`UploadCommand::serve_once`] does, made again while a read of it met a let-go window, once the
  /// window is back (A-864's readers; main 01a20182's r52): nothing of it is written yet. The same window met twice with
  /// none brought back between ends the retries, the refusal answered.
  async fn serve(&mut self, kind: ServeKind, mut room: Option<u64>) -> Result<(), Refused> {
    let mut last = None;
    // The window the last bring-back put back, pinned until the answer made again has read it.
    let mut reading = crate::vcs_store::read_through::Reading::default();
    loop {
      let pre_admitted = room.take();
      let away = self.serve_once(kind, pre_admitted)?;
      reading.read();
      let Some(waited) = away.filter(|waited| last != Some(*waited)) else {
        return Ok(());
      };
      let Some(held) = self.lender.bring_back(waited).await else {
        return Ok(());
      };
      reading.hold(held);
      last = Some(waited);
    }
  }

  /// A turn of an answer held for a let-go window its read met before its pack (A-864's readers): the window brought back
  /// and pinned until the next turn reads it; resumed in place when paused in `choosing`,
  /// otherwise rebuilt over the same generation passing over what it wrote (A-855's rule).
  async fn read_through_held(
    &mut self,
    waited: slates_git::store::packed::Waited,
  ) -> Result<(), Refused> {
    let Self {
      lender,
      version,
      request,
      answer,
      generation,
      admitted,
      admission,
      reading,
      last_away,
      ..
    } = self;
    let Some(made) = answer.as_mut() else {
      return Ok(());
    };
    // The window brought back, pinned until the answer made again below (or next turn on resume) has read it.
    let brought = if *last_away == Some(waited) || generation.is_none() {
      None
    } else {
      lender.bring_back(waited).await
    };
    let Some(held_reading) = brought else {
      made.give_up();
      return Ok(());
    };
    *last_away = Some(waited);
    if made.resume_away() {
      reading.hold(held_reading);
      return Ok(());
    }
    let skip = made.written();
    let mut again_room = Admission::new(*admitted);
    let Some(held) = generation.as_ref() else {
      return Ok(());
    };
    let again = lender
      .lend_held(held, |served, packs| {
        let _waiting = crate::vcs_store::WaitingScope::enter(served.repository);
        upload::serve_in_turns(
          served,
          *version,
          Asked::Request(request.as_slice()),
          packs,
          &mut again_room,
        )
        .holding()
        .skip_written(skip)
      })
      .ok_or_else(unheld)?;
    *made = again;
    *admission = again_room;
    Ok(())
  }

  /// A turn of an answer held past its room (A-855; the HTTP edge's `Upload::wait_for_room`): where its repository's shard
  /// now gives more room than it was admitted, the request answered again within it over the same generation, passing
  /// over what it wrote ([`Answer::skip_written`]), counted `vcs_http.git.answered_again`; else a wait of a keepalive's
  /// interval at most, until [`crate::vcs_share::wait::PATIENCE_NS`] has passed, when it gives up and its refusal is
  /// answered as it was before.
  async fn wait_for_room(&mut self) -> Result<(), Refused> {
    let Self {
      lender,
      repository,
      version,
      admission,
      request,
      answer,
      generation,
      keepalive_ns,
      admitted,
      held_since,
      ..
    } = self;
    let Some(made) = answer.as_mut() else {
      return Ok(());
    };
    let now = slates_rt::futures::now_ns();
    let room = lender.room(*repository).unwrap_or(0);
    if room > *admitted
      && let Some(held) = generation.as_ref()
    {
      let skip = made.written();
      let mut wider = Admission::new(room);
      let again = lender
        .lend_held(held, |served, packs| {
          let _waiting = crate::vcs_store::WaitingScope::enter(served.repository);
          upload::serve_in_turns(
            served,
            *version,
            Asked::Request(request.as_slice()),
            packs,
            &mut wider,
          )
          .holding()
          .skip_written(skip)
        })
        .ok_or_else(unheld)?;
      *made = again;
      *admission = wider;
      *admitted = room;
      *held_since = None;
      let _ = crate::state::with_state_counted(|state| {
        state.count(crate::vcs_http::git::upload::ANSWERED_AGAIN, 1);
      });
      return Ok(());
    }
    let patience_ns = crate::vcs_share::wait::PATIENCE_NS;
    let since = *held_since.get_or_insert(now);
    let waited = now.saturating_sub(since);
    if waited >= patience_ns {
      made.give_up();
      return Ok(());
    }
    // A sleep the runtime refuses (no timer here) ends the wait early: the next turn asks again.
    let _ =
      slates_rt::futures::sleep((*keepalive_ns).min(patience_ns.saturating_sub(waited))).await;
    Ok(())
  }

  /// Answers `kind` once over the lent store (the module doc): the let-go window a read of its refused answer met, if
  /// one did. When `pre_admitted` is `Some(room)`, reuses the shard room already queried when the request began (A-948).
  fn serve_once(
    &mut self,
    kind: ServeKind,
    pre_admitted: Option<u64>,
  ) -> Result<Option<slates_git::store::packed::Waited>, Refused> {
    let Self {
      lender,
      repository,
      reader,
      version,
      answer,
      generation,
      admission,
      after,
      admitted,
      request: kept,
      charged_request,
      ..
    } = self;
    // A-855 & A-948: an answer is admitted what its repository's shard admits it (A-724's share),
    // never one region: its walk's tables grow with the repository's objects and wants (A-745 rule
    // 1), past a region's room at git/git's 1,019 tags. When reusing the pre-charge shard snapshot
    // queried before `IncomingRequest` charged `charged_request`, subtract `charged_request` so
    // `charged_request + answer_room <= shard` and `wait_for_room`'s `room > *admitted` compares
    // apples-to-apples against post-charge `lender.room()`.
    let answer_room = match (kind, pre_admitted) {
      (ServeKind::Request, Some(room)) => room.saturating_sub(*charged_request),
      (_, Some(room)) => room,
      (_, None) => lender.room(*repository).ok_or_else(unheld)?,
    };
    *admission = Admission::new(answer_room);
    *admitted = answer_room;
    let asked = match kind {
      ServeKind::Advertise => Asked::Advertise,
      ServeKind::Request => Asked::Request(kept.as_slice()),
    };
    let answered = |served: &Served<'_>, packs: &mut L::Packs, admission: &mut Admission| {
      let waiting = crate::vcs_store::WaitingScope::enter(served.repository);
      let made = upload::serve_in_turns(served, *version, asked, packs, admission);
      // A-855: a fetch's negotiation run past its room is held, not answered, until the room grows (`wait_for_room`).
      let made = match asked {
        Asked::Request(_) => made.holding(),
        Asked::Advertise => made,
      };
      let away = waiting.take().filter(|_| made.refusal().is_some());
      (made, away)
    };
    let (made, away) = match kind {
      ServeKind::Advertise => lender.lend((*repository, reader), |served, packs| {
        answered(served, packs, admission)
      }),
      ServeKind::Request => {
        let held = lender.hold(*repository, reader).ok_or_else(unheld)?;
        let made = lender.lend_held(&held, |served, packs| answered(served, packs, admission));
        *generation = Some(held);
        made
      }
    }
    .ok_or_else(unheld)?;
    *after = if made.ends_session() {
      After::End
    } else {
      After::Next
    };
    *answer = Some(made);
    Ok(away)
  }

  /// A turn of the answer being written ([`Command::step`]): prepares pack windows through the
  /// unified `PackPrefetch` pipeline, runs one step of the answer ([`UploadCommand::write_answer`]),
  /// and kicks the next prefetch batch before yielding to the SSH socket write.
  async fn answer_turn(&mut self) -> Result<Stepped, Refused> {
    if let Some(pack) = self.answer.as_mut().and_then(Answer::pack_source_mut) {
      let prefetch = self.prefetch.get_or_insert_with(Box::default);
      self
        .lender
        .prepare_pack_turn(pack, &mut self.resident, prefetch)
        .await;
    }
    let (next, more) = self.write_answer()?;
    if let Some(pack) = self.answer.as_ref().and_then(Answer::pack_source) {
      let prefetch = self.prefetch.get_or_insert_with(Box::default);
      self
        .lender
        .kick_pack_prefetch(pack, &self.resident, prefetch, more)
        .await;
    }
    Ok(Stepped { consumed: 0, next })
  }

  /// Writes one step of the answer, a whole pkt-line's room at most; returns what follows and
  /// whether the active pack stream has more bytes ready to prefetch.
  fn write_answer(&mut self) -> Result<(Next, bool), Refused> {
    let Self {
      lender,
      repository,
      answer,
      generation,
      admission,
      out,
      after,
      keepalive_ns,
      last_written_ns,
      last_away,
      resident,
      prefetch,
      reading,
      request,
      charged_request,
      pacing,
      ..
    } = self;
    let Some(made) = answer.as_mut() else {
      return Ok((Next::More, false));
    };
    let before = out.len();
    let streaming_pack = made.pack_source().is_some();
    let step = |served: &Served<'_>, packs: &mut L::Packs| {
      let _waiting = crate::vcs_store::WaitingScope::enter(served.repository);
      let mut spent = packs.turn();
      made.write_within(served, packs, admission, out, MAX_LEN, &mut spent)
    };
    let written = match generation.as_ref() {
      Some(held) if streaming_pack => lender.lend_held_objects(held, step),
      Some(held) => lender.lend_held(held, step),
      None => lender.lend_objects(*repository, step),
    }
    .ok_or_else(unheld)?;
    reading.read();
    if let Some(held) = generation.as_ref() {
      lender.wrote(
        held,
        u64::try_from(out.len().saturating_sub(before)).unwrap_or(u64::MAX),
      );
    }
    let now = slates_rt::futures::now_ns();
    if out.len() > before {
      *last_away = None;
    }
    if out.len() > before
      || (now.saturating_sub(*last_written_ns) >= *keepalive_ns && made.write_keepalive(out))
    {
      *last_written_ns = now;
    }
    // A-864's readers (main 01a20182's r227: the re-lift's SSH fetch of git/git ended mid-answer): an answer held for a
    // let-go window its pack's choice met, its sections written, is kept, not dropped as written; the next step brings
    // the window back and makes it again past what it wrote (`read_through_held`), as the HTTP edge does.
    // A-855: an answer held for room, its keepalive written meanwhile, is kept for `wait_for_room`.
    let held = made.held_away().is_some() || made.held().is_some();
    if written == Written::More || held {
      return Ok((Next::More, written == Written::More && !held));
    }
    // A refusal is the answer's to say, as it is made or as it is written (a pack's choice refused midway): its session
    // dies as git's upload-pack dies.
    if made.refusal().is_some() && matches!(after, After::Next) {
      *after = After::Die;
    }
    *answer = None;
    *pacing = crate::vcs_store::upload::Pacing::default();
    release_request_buffer(lender, request, charged_request);
    if let Some(mut queue) = prefetch.take() {
      lender.release_pack_prefetch(&mut queue);
    }
    // The answer is written: unpin (and let go if no sibling work is live on this repository)
    // before giving back its generation so the last fetch's idle give-back sees zero pins left.
    lender.let_go_finished(*repository, resident, generation.is_some());
    *generation = None;
    let next = match after {
      After::Next => Next::More,
      After::End => Next::Exited(0),
      After::Die => Next::Exited(GIT_DIE_STATUS),
    };
    Ok((next, false))
  }

  /// Refuses a session at protocol v0 or v1 at its start (the module doc's protocols): one `ERR` packet, written as
  /// upload-pack writes a refusal, then git's `die` status. A line too long for a packet, which these words never are,
  /// is refused in the same words on standard error.
  fn refuse_version(&mut self) -> Result<Stepped, Refused> {
    let line = [ERR, VERSION_REFUSED].concat();
    pktline::write(pktline::Packet::Data(&line), &mut self.out).map_err(|_too_long| Refused {
      stderr: [b"fatal: ".as_slice(), VERSION_REFUSED, b"\n"].concat(),
      exit_status: GIT_DIE_STATUS,
    })?;
    Ok(Stepped {
      consumed: 0,
      next: Next::Exited(GIT_DIE_STATUS),
    })
  }

  /// Fast-paths a standalone session-ending `0000` flush (whole or split prefix) before querying
  /// [`StoreLender::room`] or allocating [`IncomingRequest`] (A-948).
  fn scan_standalone_flush(&mut self) -> Option<Scan> {
    if self.incoming.is_some() {
      return None;
    }
    if self.input.starts_with(SESSION_FLUSH) {
      self.input.drain(..SESSION_FLUSH.len());
      return Some(Scan::EndSession {
        consumed: SESSION_FLUSH.len(),
      });
    }
    if self.input.len() < SESSION_FLUSH.len() && SESSION_FLUSH.starts_with(&self.input) {
      return Some(Scan::Partial { consumed: 0 });
    }
    None
  }

  /// Scans complete pkt-lines from `self.input` into `self.incoming` within the shard's room (A-948).
  fn scan_request(&mut self) -> Result<Scan, Refused> {
    if self.input.is_empty() {
      return Ok(Scan::Partial { consumed: 0 });
    }
    if let Some(scan) = self.scan_standalone_flush() {
      return Ok(scan);
    }
    let mut incoming = match self.incoming.take() {
      Some(incoming) => incoming,
      None => {
        let shard = self.lender.room(self.repository).ok_or_else(unheld)?;
        IncomingRequest::new(shard)
      }
    };
    match incoming.drain_from(&mut self.lender, &mut self.input) {
      Ok(Drain::Complete(consumed) | Drain::Malformed(consumed)) => Ok(Scan::Ready {
        request: incoming.bytes,
        consumed,
        room: incoming.limit,
        charged: incoming.charged,
      }),
      Ok(Drain::Partial(consumed)) => {
        self.incoming = Some(incoming);
        Ok(Scan::Partial { consumed })
      }
      Err(refused) => {
        incoming.release_charge(&mut self.lender);
        self.input.clear();
        Err(refused)
      }
    }
  }

  /// Installs a scanned request and its live shard-budget charge before any `.await` (cancellation-safe
  /// by construction) and serves it without cloning `request` (A-948).
  async fn serve_ready(
    &mut self,
    request: Vec<u8>,
    room: u64,
    charged: u64,
  ) -> Result<(), Refused> {
    release_request_buffer(
      &mut self.lender,
      &mut self.request,
      &mut self.charged_request,
    );
    self.request = request;
    self.charged_request = charged;
    trim_request_buffer(
      &mut self.lender,
      &mut self.request,
      &mut self.charged_request,
    );
    // A-718: the store's versions derived and encoded once, before the session's first incremental
    // or unpacked fetch is answered; listings and fresh packed clones avoid foreground blocking
    // and trigger bounded background derivation instead.
    if !self.readied && crate::vcs_http::git::upload::fetches(self.version, &self.request) {
      let unpacked = self.lender.has_unpacked_objects(self.repository);
      if crate::vcs_http::git::upload::needs_encode(self.version, &self.request, room, unpacked) {
        self.readied = true;
        self.lender.encode(self.repository).await;
      } else {
        self.lender.derive_behind(self.repository);
      }
    }
    if let Err(refused) = self.serve(ServeKind::Request, Some(room)).await {
      release_request_buffer(
        &mut self.lender,
        &mut self.request,
        &mut self.charged_request,
      );
      return Err(refused);
    }
    Ok(())
  }

  /// Serves the next whole request the input begins with, draining partial complete pkt-lines as
  /// they arrive so the SSH channel window advances past 256 KiB (A-948).
  async fn next_request(&mut self) -> Result<Stepped, Refused> {
    match self.scan_request()? {
      Scan::Ready {
        request,
        consumed,
        room,
        charged,
      } => {
        self.serve_ready(request, room, charged).await?;
        Ok(Stepped {
          consumed,
          next: Next::More,
        })
      }
      Scan::EndSession { consumed } => {
        if !self.lender.holds(self.repository) {
          return Err(unheld());
        }
        self.incoming = None;
        release_request_buffer(
          &mut self.lender,
          &mut self.request,
          &mut self.charged_request,
        );
        Ok(Stepped {
          consumed,
          next: Next::Exited(0),
        })
      }
      Scan::Partial { .. } if self.input_ended => self.ended(),
      Scan::Partial { consumed } => Ok(Stepped {
        consumed,
        next: Next::Input,
      }),
    }
  }

  /// The client's input ended before a whole request (the module doc): the session ended, 0, while the request's first
  /// packet is short; refused with git's `die` status once it is whole, in its reader's words.
  fn ended(&mut self) -> Result<Stepped, Refused> {
    let started = if let Some(mut incoming) = self.incoming.take() {
      let non_empty = !incoming.bytes.is_empty();
      incoming.release_charge(&mut self.lender);
      non_empty
    } else {
      false
    };
    if started || matches!(pktline::read(&self.input, 0), Ok(Some(_))) {
      return Err(hung_up());
    }
    Ok(Stepped {
      consumed: 0,
      next: Next::Exited(0),
    })
  }
}

impl<L: StoreLender> Drop for UploadCommand<L> {
  fn drop(&mut self) {
    self.reading.read();
    if let Some(mut queue) = self.prefetch.take() {
      self.lender.release_pack_prefetch(&mut queue);
    }
    if let Some(mut incoming) = self.incoming.take() {
      incoming.release_charge(&mut self.lender);
    }
    release_request_buffer(
      &mut self.lender,
      &mut self.request,
      &mut self.charged_request,
    );
    if !self.resident.is_empty() {
      self.lender.let_go_finished(
        self.repository,
        &mut self.resident,
        self.generation.is_some(),
      );
    }
  }
}

impl<L: StoreLender> Command for UploadCommand<L> {
  fn input(&mut self, run: &[u8]) -> Result<(), Refused> {
    self.input.extend_from_slice(run);
    Ok(())
  }

  fn input_end(&mut self) {
    self.input_ended = true;
  }

  async fn step(&mut self, _gone: ClientGone<'_>) -> Result<Stepped, Refused> {
    // A-864's readers: an answer held for a let-go window is made again once it is back.
    if let Some(waited) = self.answer.as_ref().and_then(|made| made.held_away()) {
      self.read_through_held(waited).await?;
      return Ok(Stepped {
        consumed: 0,
        next: Next::More,
      });
    }
    // A-855: an answer held for room waits for it, a keepalive's interval at a time, then writes (git's keepalive while
    // it waits; its answer once made again within the wider room, or its refusal once its patience runs out).
    if self
      .answer
      .as_ref()
      .is_some_and(|made| made.held().is_some())
    {
      self.wait_for_room().await?;
    }
    if self.answer.is_some() {
      return self.answer_turn().await;
    }
    if !self.advertised {
      self.advertised = true;
      if !matches!(self.version, Version::V2) {
        return self.refuse_version();
      }
      self.serve(ServeKind::Advertise, None).await?;
      return Ok(Stepped {
        consumed: 0,
        next: Next::More,
      });
    }
    self.next_request().await
  }

  fn output(&self) -> (&[u8], &[u8]) {
    (&[], &self.out)
  }

  fn sent(&mut self, _stderr: usize, stdout: usize) {
    self.out.drain(..stdout.min(self.out.len()));
  }

  /// A write of the connection while a request's answer is written (A-859 part A / W12-D on SSH,
  /// sharing the unified [`crate::vcs_http::git::upload::pace_git_write`] path with HTTP
  /// upload-pack); an advertisement's write (`self.generation.is_none()`) teaches nothing.
  fn paced(&mut self, sent: crate::vcs_store::upload::Sent) {
    if self.answer.is_none() || self.generation.is_none() {
      return;
    }
    crate::vcs_http::git::upload::pace_git_write(&mut self.pacing, &mut self.lender, sent);
  }
}

#[cfg(test)]
#[path = "tests/git.rs"]
mod tests;

#[cfg(test)]
mod w12d_ssh_tests {
  use super::UploadCommand;
  use crate::vcs_ssh::site::{ClientGone, Command, Next};
  use crate::vcs_store::read_through;
  use crate::vcs_store::upload::{
    DIRECT_PACK_BYPASS_WINDOWS, DIRECT_PACK_STREAMS, PREFETCH_OVERLAP_HITS, ShardStores,
    w12d_tests::{extract_v2_pack, setup_away_pack_daemon, v2_fetch_req},
  };
  use slates_git::http::Version;

  /// W12-D R1 P3 #5: SSH Git upload-pack (`vcs_ssh::git::UploadCommand`) shares the exact same
  /// `PackPrefetch` bypass pipeline (`direct_pack_bypass_windows >= 8`, `prefetch_overlap_hits > 0`,
  /// `BROUGHT_BACK == 0`) and leaks 0 `ShardBudget` bytes on mid-flight drop.
  #[test]
  fn r1_p3_ssh_git_uses_pack_prefetch_bypass_and_zero_leak_drop() {
    let (_dir, daemon, repo_id, commit_id, expected_pack, win_ids) =
      setup_away_pack_daemon("w12d-ssh", 24, 100_000);
    let (tx, rx) = std::sync::mpsc::channel();
    let req = v2_fetch_req(commit_id, true);
    crate::daemon::observe_first(&daemon, move |state| {
      let brought_before = state
        .refusals
        .get(read_through::BROUGHT_BACK)
        .copied()
        .unwrap_or(0);
      let task = slates_rt::futures::spawn(async move {
        let owner = crate::git_push::tests::owner();
        let mut cmd = UploadCommand::new(
          ShardStores,
          (repo_id, owner.clone()),
          Version::V2,
          5_000_000_000,
        );
        let gone = ClientGone::never();
        loop {
          let stepped = cmd.step(gone).await.unwrap();
          let len = cmd.output().1.len();
          if len > 0 {
            cmd.sent(0, len);
          }
          if matches!(stepped.next, Next::Input) {
            break;
          }
        }
        cmd.input(&req).unwrap();
        cmd.input(b"0000").unwrap();
        cmd.input_end();
        let mut wire = Vec::new();
        loop {
          let stepped = cmd.step(gone).await.unwrap();
          let out = cmd.output().1.to_vec();
          if !out.is_empty() {
            cmd.sent(0, out.len());
            wire.extend_from_slice(&out);
          }
          if matches!(stepped.next, Next::Exited(_)) {
            break;
          }
        }
        let stats = crate::state::with_state(|s| {
          let c = |k: &str| s.refusals.get(k).copied().unwrap_or(0);
          (
            c(DIRECT_PACK_STREAMS),
            c(DIRECT_PACK_BYPASS_WINDOWS),
            c(PREFETCH_OVERLAP_HITS),
            c(read_through::BROUGHT_BACK) - brought_before,
          )
        })
        .unwrap();
        let before = crate::state::with_state(|s| s.store.budget.committed()).unwrap();
        {
          let mut cmd2 =
            UploadCommand::new(ShardStores, (repo_id, owner), Version::V2, 5_000_000_000);
          loop {
            let stepped = cmd2.step(gone).await.unwrap();
            let len = cmd2.output().1.len();
            if len > 0 {
              cmd2.sent(0, len);
            }
            if matches!(stepped.next, Next::Input) {
              break;
            }
          }
          cmd2.input(&req).unwrap();
          let _ = cmd2.step(gone).await.unwrap();
          let _ = cmd2.step(gone).await.unwrap();
          let len = cmd2.output().1.len();
          if len > 0 {
            cmd2.sent(0, len);
          }
        }
        let after = crate::state::with_state(|s| s.store.budget.committed()).unwrap();
        let _ = tx.send((wire, stats, before, after));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (wire, (dp_streams, dp_bypass, overlap, brought), before, after) =
      rx.recv().expect("ssh test finished");
    daemon.stop();
    assert_eq!(
      extract_v2_pack(&wire),
      expected_pack,
      "SSH Path A byte-exact"
    );
    assert_eq!(dp_streams, 1, "SSH Path A fired");
    assert!(
      dp_bypass >= u64::try_from(win_ids.len()).unwrap(),
      "SSH bypassed ContentStore: {dp_bypass} vs {}",
      win_ids.len()
    );
    assert!(overlap > 0, "SSH prefetch overlap non-vacuous: {overlap}");
    assert_eq!(brought, 0, "SSH Path A zero bring_back churn");
    assert_eq!(
      after, before,
      "SSH mid-flight drop leaks 0 ShardBudget bytes"
    );
  }

  /// Helper: drives SSH `UploadCommand` past the initial protocol-v2 advertisement to `Next::Input`.
  async fn drive_ssh_advertise(cmd: &mut UploadCommand<ShardStores>, gone: ClientGone<'_>) {
    loop {
      let stepped = cmd.step(gone).await.unwrap();
      let len = cmd.output().1.len();
      if len > 0 {
        cmd.sent(0, len);
      }
      if matches!(stepped.next, Next::Input) {
        break;
      }
    }
  }

  /// Helper: runs one SSH `UploadCommand::step` and drains stdout into `wire`.
  async fn step_ssh_collect(
    cmd: &mut UploadCommand<ShardStores>,
    gone: ClientGone<'_>,
    wire: &mut Vec<u8>,
  ) -> Next {
    let stepped = cmd.step(gone).await.unwrap();
    let out = cmd.output().1.to_vec();
    if !out.is_empty() {
      cmd.sent(0, out.len());
      wire.extend_from_slice(&out);
    }
    stepped.next
  }

  /// W12-D R2 P2 Blocker #1: mixed resident window 1 + `Away` window 0 and windows 2..N on SSH.
  /// Turn 1 consumes window 0 into `Streamed::written` (`cursor_idx = 1`); Turn 2 runs
  /// `prepare_direct_pack_turn` (queuing window 2 ahead of unpinned resident window 1) while
  /// serving 65,520 B from `Streamed::written`; evicting unpinned window 1 via `let_go_read`
  /// before Turn 3 must NOT abort the clone with `FragmentUnreadable` — the stream must fetch
  /// window 1 ahead of window 2 and emit a byte-exact pack with exit status 0.
  #[test]
  fn r2_blocker1_ssh_evicted_unpinned_resident_cursor_completes_byte_exact() {
    let (_dir, daemon, repo_id, commit_id, expected_pack, win_ids) =
      setup_away_pack_daemon("w12d-r2-b1", 24, 100_000);
    let win0 = win_ids[0];
    let win1 = win_ids[1];
    let win2 = win_ids[2];
    let pack_len = u64::try_from(expected_pack.len()).unwrap();
    let req = v2_fetch_req(commit_id, true);
    let (tx, rx) = std::sync::mpsc::channel();
    crate::daemon::observe_first(&daemon, move |state| {
      let pack_root = state
        .vcs_stores
        .git_ref(repo_id)
        .and_then(|(_, g)| g.repository.single_pack().map(|(id, _)| id))
        .expect("single pack");
      let window_bytes = state.vcs_stores.content().unwrap().window();
      let win_u64 = u64::try_from(window_bytes).unwrap();
      let task = slates_rt::futures::spawn(async move {
        // Bring back ONLY window 1, then drop its pin so window 1 is resident & unpinned.
        let brought1 = read_through::bring_back_window(slates_git::store::packed::Waited {
          pack: pack_root,
          len: pack_len,
          offset: win_u64,
        })
        .await
        .expect("bring back win1")
        .expect("win1 was away");
        drop(brought1);
        let initial_state = crate::state::with_state(|s| {
          let c = s.vcs_stores.content().unwrap();
          (c.is_away(&win0), !c.is_away(&win1), c.is_away(&win2))
        })
        .unwrap();
        let owner = crate::git_push::tests::owner();
        let mut cmd = UploadCommand::new(ShardStores, (repo_id, owner), Version::V2, 5_000_000_000);
        let gone = ClientGone::never();
        drive_ssh_advertise(&mut cmd, gone).await;
        cmd.input(&req).unwrap();
        cmd.input(b"0000").unwrap();
        cmd.input_end();
        let mut wire = Vec::new();
        // Step until Turn 1 consumes Window 0 into `pack.written` (`cursor.offset == win_u64`).
        loop {
          let next = step_ssh_collect(&mut cmd, gone, &mut wire).await;
          assert!(!matches!(next, Next::Exited(_)), "unexpected early exit");
          let cursor_off = cmd
            .answer
            .as_ref()
            .and_then(|a| a.pack_source())
            .and_then(|p| p.direct_pack_cursor())
            .map(|c| c.offset);
          if cursor_off == Some(win_u64) {
            break;
          }
        }
        // Turn 2: runs `prepare_direct_pack_turn` at `cursor_idx == 1` (queuing Window 2 ahead of
        // unpinned resident Window 1) while serving 65,520 B from `pack.written`.
        let next2 = step_ssh_collect(&mut cmd, gone, &mut wire).await;
        assert!(!matches!(next2, Next::Exited(_)), "turn 2 must continue");
        // Evict unpinned resident Window 1 between Turn 2 and Turn 3 (simulating `let_go_landed`).
        let evicted_ok = crate::state::with_state(|s| {
          let _ = crate::vcs_store::let_go_read(s, &win1);
          s.vcs_stores.content().unwrap().is_away(&win1)
        })
        .unwrap();
        let exit_code = loop {
          if let Next::Exited(code) = step_ssh_collect(&mut cmd, gone, &mut wire).await {
            break code;
          }
        };
        let _ = tx.send((initial_state, evicted_ok, exit_code, wire));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let ((w0_away, w1_res, w2_away), evicted_ok, exit_code, wire) =
      rx.recv().expect("r2 blocker1 finished");
    daemon.stop();
    assert!(
      w0_away && w1_res && w2_away,
      "initial mixed state: w0_away={w0_away} w1_res={w1_res} w2_away={w2_away}"
    );
    assert!(evicted_ok, "window 1 must be evicted before turn 3");
    assert_eq!(exit_code, 0, "SSH clone must complete cleanly with exit 0");
    assert_eq!(
      extract_v2_pack(&wire),
      expected_pack,
      "SSH pack output must be byte-exact after evicted resident cursor"
    );
  }

  /// W12-D R2 P2 Blocker #2 & P3 #2: on SSH when Window 1 fails while `Streamed::written` still
  /// holds remaining bytes from Window 0, `reject_direct_window()` must immediately transition
  /// the upload to refused, clear speculative prefetch slots, short-circuit waiting on Window 2,
  /// and prevent `kick_pack_prefetch` / `prepare_pack_turn` from falling through to Path B.
  #[test]
  fn r2_blocker2_ssh_rejected_direct_window_does_not_fall_through_to_path_b() {
    let (_dir, daemon, repo_id, commit_id, expected_pack, _win_ids) =
      setup_away_pack_daemon("w12d-r2-b2", 24, 100_000);
    let pack_len = u64::try_from(expected_pack.len()).unwrap();
    let req = v2_fetch_req(commit_id, true);
    let (tx, rx) = std::sync::mpsc::channel();
    crate::daemon::observe_first(&daemon, move |state| {
      let pack_root = state
        .vcs_stores
        .git_ref(repo_id)
        .and_then(|(_, g)| g.repository.single_pack().map(|(id, _)| id))
        .expect("single pack");
      let window_bytes = state.vcs_stores.content().unwrap().window();
      let win_u64 = u64::try_from(window_bytes).unwrap();
      let task = slates_rt::futures::spawn(async move {
        // Keep Window 0 resident while Windows 1..N are Away so Turn 1 buffers Window 0 in
        // `pack.written` (`cursor_idx = 1`) and Window 1 hits `TEST_UNANSWERED` immediately.
        let brought0 = read_through::bring_back_window(slates_git::store::packed::Waited {
          pack: pack_root,
          len: pack_len,
          offset: 0,
        })
        .await
        .expect("bring back win0")
        .expect("win0 was away");
        let owner = crate::git_push::tests::owner();
        let mut cmd = UploadCommand::new(ShardStores, (repo_id, owner), Version::V2, 5_000_000_000);
        let gone = ClientGone::never();
        drive_ssh_advertise(&mut cmd, gone).await;
        cmd.input(&req).unwrap();
        cmd.input(b"0000").unwrap();
        cmd.input_end();
        let mut wire = Vec::new();
        read_through::TEST_PATIENCE_NS.with(|c| c.set(15_000_000));
        read_through::TEST_UNANSWERED.with(|c| c.set(true));
        // Step until Turn 1 consumes resident Window 0 (`cursor_idx = 1`, `pack.written` holds
        // ~196 KiB remaining) and Turn 2 rejects Window 1 while `pack.written` still drains.
        loop {
          let next = step_ssh_collect(&mut cmd, gone, &mut wire).await;
          assert!(!matches!(next, Next::Exited(_)), "turn 1 must continue");
          let cursor_off = cmd
            .answer
            .as_ref()
            .and_then(|a| a.pack_source())
            .and_then(|p| p.direct_pack_cursor())
            .map(|c| c.offset);
          if cursor_off == Some(win_u64) {
            break;
          }
        }
        // Turn 2 rejects Window 1 while `pack.written` still holds bytes; check no Path B
        // upcoming windows remain and no speculative prefetch budget is re-charged.
        let _ = step_ssh_collect(&mut cmd, gone, &mut wire).await;
        let (upcoming_after_reject, reads_after_reject) = cmd
          .answer
          .as_ref()
          .and_then(|a| a.pack_source())
          .map(|p| {
            let upcoming = crate::state::with_state(|s| {
              p.upcoming_pack_windows(s.vcs_stores.content().unwrap(), 4)
                .len()
            })
            .unwrap_or(0);
            let reads = p.pack_reads();
            (upcoming, reads.0.is_some() || reads.1.is_some())
          })
          .unwrap_or((0, false));
        let exit_code = loop {
          if let Next::Exited(code) = step_ssh_collect(&mut cmd, gone, &mut wire).await {
            break code;
          }
        };
        drop(brought0);
        read_through::TEST_UNANSWERED.with(|c| c.set(false));
        read_through::TEST_PATIENCE_NS.with(|c| c.set(0));
        let stats = crate::state::with_state(|s| {
          let c = |k: &str| s.refusals.get(k).copied().unwrap_or(0);
          (
            c(read_through::UNANSWERED),
            c(crate::vcs_store::upload::RESIDENT_REFUSED),
          )
        })
        .unwrap();
        let _ = tx.send((upcoming_after_reject, reads_after_reject, exit_code, stats));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (upcoming, has_reads, exit_code, (unanswered, resident_refused)) =
      rx.recv().expect("r2 blocker2 finished");
    daemon.stop();
    assert_eq!(
      upcoming, 0,
      "rejected DirectPack must return 0 upcoming_pack_windows (no Path B fallthrough)"
    );
    assert!(
      !has_reads,
      "rejected DirectPack must return (None, None) from pack_reads"
    );
    assert!(
      unanswered <= 1,
      "rejected DirectPack must stop at <= 1 UNANSWERED attempt (no Path B re-launch or Window 2 wait), got {unanswered}"
    );
    assert_eq!(
      resident_refused, 1,
      "rejected DirectPack must record exactly 1 RESIDENT_REFUSED, got {resident_refused}"
    );
    assert_ne!(exit_code, 0, "failed window must abort SSH session");
  }

  /// W12-D R2 P2 Blocker #3: Turn 1–2 run with full budget so `kick_direct_pack_prefetch`
  /// completes Windows 2 & 3 (`256 KiB + ~32 KiB < 512 KiB per_slot`) to `Ready` in `PackPrefetch`,
  /// then a sibling drains `state.store.budget.admittable()` to `0` (`depth == 0`). Fixed
  /// `prepare_direct_pack_turn` must drain `Ready` Window 2 and release speculative Window 3 and
  /// `layout` back to `ShardBudget` before falling back to `read_ahead` for Window 3 so the whole
  /// pack finishes byte-exact with zero self-inflicted `OverBudget` / `FragmentUnreadable`.
  #[test]
  fn r2_blocker3_depth_zero_drains_ready_slot_and_releases_speculative_budget() {
    let (_dir, daemon, repo_id, commit_id, expected_pack, win_ids) =
      setup_away_pack_daemon("w12d-r2-b3", 8, 100_000);
    assert_eq!(win_ids.len(), 4, "expect 4-window pack: {}", win_ids.len());
    let req = v2_fetch_req(commit_id, true);
    let (tx, rx) = std::sync::mpsc::channel();
    crate::daemon::observe_first(&daemon, move |state| {
      let window_bytes = state.vcs_stores.content().unwrap().window();
      let win_u64 = u64::try_from(window_bytes).unwrap();
      let task = slates_rt::futures::spawn(async move {
        let owner = crate::git_push::tests::owner();
        let mut cmd = UploadCommand::new(ShardStores, (repo_id, owner), Version::V2, 5_000_000_000);
        let gone = ClientGone::never();
        drive_ssh_advertise(&mut cmd, gone).await;
        cmd.input(&req).unwrap();
        cmd.input(b"0000").unwrap();
        cmd.input_end();
        let mut wire = Vec::new();
        let (ahead_before, brought_before) = crate::state::with_state(|s| {
          let c = |k: &str| s.refusals.get(k).copied().unwrap_or(0);
          (
            c(crate::vcs_store::upload::AHEAD_BROUGHT),
            c(read_through::BROUGHT_BACK),
          )
        })
        .unwrap();
        // Drive past Turn 1 (consumes Window 0, supplies Window 1, kicks Windows 2 & 3).
        for _ in 0..3 {
          let next = step_ssh_collect(&mut cmd, gone, &mut wire).await;
          assert!(!matches!(next, Next::Exited(_)));
        }
        // Deterministically await completion of in-flight prefetch Windows 2 & 3 (zero sleeps),
        // then run one more SSH turn before draining budget to `0`.
        let awaited = slates_rt::futures::within(5_000_000_000, async {
          cmd
            .prefetch
            .as_mut()
            .expect("prefetch active")
            .wait_in_flight_for_test()
            .await;
        })
        .await;
        assert!(
          matches!(awaited, Ok(Some(()))),
          "prefetch slots 2 & 3 must finish deterministically"
        );
        let next = step_ssh_collect(&mut cmd, gone, &mut wire).await;
        assert!(!matches!(next, Next::Exited(_)));
        // Sibling drains ALL remaining `state.store.admittable()` (including pool claimable) to
        // `0` (`depth == 0` when Window 2 is reached because Ready Windows 2+3 hold ~288 KiB < 512 KiB!).
        let drain_hold = crate::state::with_state(|s| {
          let avail = s.store.admittable();
          assert!(avail > 0);
          assert!(s.store.grow(avail).is_ok());
          avail
        })
        .unwrap();
        let mut extra_drain = 0_u64;
        let mut drained_after_w1 = false;
        let exit_code = loop {
          let next = step_ssh_collect(&mut cmd, gone, &mut wire).await;
          let cursor_off = cmd
            .answer
            .as_ref()
            .and_then(|a| a.pack_source())
            .and_then(|p| p.direct_pack_cursor())
            .map(|c| c.offset);
          if !drained_after_w1 && cursor_off == Some(win_u64.saturating_mul(2)) {
            // Window 1 just consumed (`reconcile_handed` freed 256 KiB); drain it too so Window 2
            // starts with EXACTLY `admittable == 0` while `Ready` Windows 2 & 3 sit in `prefetch`!
            drained_after_w1 = true;
            let more_avail = crate::state::with_state(|s| {
              let avail = s.store.admittable();
              if avail > 0 && s.store.grow(avail).is_ok() {
                avail
              } else {
                0
              }
            })
            .unwrap();
            extra_drain = extra_drain.saturating_add(more_avail);
          }
          if let Next::Exited(code) = next {
            break code;
          }
        };
        assert!(
          drained_after_w1,
          "must hit Window 1 -> Window 2 boundary with admittable == 0"
        );
        let (resident_refused, ahead_delta, brought_delta) = crate::state::with_state(|s| {
          let c = |k: &str| s.refusals.get(k).copied().unwrap_or(0);
          (
            c(crate::vcs_store::upload::RESIDENT_REFUSED),
            c(crate::vcs_store::upload::AHEAD_BROUGHT).saturating_sub(ahead_before),
            c(read_through::BROUGHT_BACK).saturating_sub(brought_before),
          )
        })
        .unwrap();
        let _ = crate::state::with_state(|s| {
          s.store.budget.release(slates_mem::budget::Reservation {
            bytes: drain_hold.saturating_add(extra_drain),
          });
        });
        let _ = tx.send((
          exit_code,
          wire,
          resident_refused,
          ahead_delta,
          brought_delta,
        ));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (exit_code, wire, resident_refused, ahead_delta, brought_delta) =
      rx.recv().expect("r2 blocker3 finished");
    daemon.stop();
    assert_eq!(
      exit_code, 0,
      "depth==0 fallback must finish cleanly with exit 0 (not OverBudget/FragmentUnreadable)"
    );
    assert_eq!(
      resident_refused, 0,
      "depth==0 fallback must not fail with self-inflicted OverBudget/RESIDENT_REFUSED"
    );
    assert!(
      ahead_delta > 0 && brought_delta > 0,
      "depth==0 fallback non-vacuity: expected AHEAD_BROUGHT > 0 and BROUGHT_BACK > 0, got ({ahead_delta}, {brought_delta})"
    );
    assert_eq!(
      extract_v2_pack(&wire),
      expected_pack,
      "depth==0 fallback must stream byte-exact pack"
    );
  }

  /// W12-D R2 P4 #1: `UploadCommand::paced` during the initial protocol-v2 advertisement
  /// (`self.generation.is_none()`) must teach nothing to `LinkPrice` (symmetry with HTTP
  /// `Upload::sent`'s `!self.advertise` guard).
  #[test]
  fn r2_p4_ssh_paced_ignores_advertisement_writes() {
    let (_dir, daemon, repo_id, _commit_id, _expected_pack, _win_ids) =
      setup_away_pack_daemon("w12d-r2-p4", 2, 4_096);
    let (tx, rx) = std::sync::mpsc::channel();
    crate::daemon::observe_first(&daemon, move |_state| {
      let task = slates_rt::futures::spawn(async move {
        let owner = crate::git_push::tests::owner();
        let mut cmd = UploadCommand::new(ShardStores, (repo_id, owner), Version::V2, 5_000_000_000);
        let gone = ClientGone::never();
        // Step 1 creates the advertisement `Answer` with `self.generation == None`.
        let _ = cmd.step(gone).await.unwrap();
        assert!(cmd.answer.is_some() && cmd.generation.is_none());
        let before = crate::state::with_state(|s| {
          (
            s.vcs_stores.git_link.exchange(s.config.git_rates),
            s.refusals
              .get(crate::vcs_store::upload::LINK_LEARNED)
              .copied()
              .unwrap_or(0),
          )
        })
        .unwrap();
        cmd.paced(crate::vcs_store::upload::Sent {
          bytes: 64 << 10,
          ns: 500_000_000,
          waited: true,
        });
        let after = crate::state::with_state(|s| {
          (
            s.vcs_stores.git_link.exchange(s.config.git_rates),
            s.refusals
              .get(crate::vcs_store::upload::LINK_LEARNED)
              .copied()
              .unwrap_or(0),
          )
        })
        .unwrap();
        let _ = tx.send((before, after));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (before, after) = rx.recv().expect("r2 p4 finished");
    daemon.stop();
    assert_eq!(
      after, before,
      "SSH advertisement write must never teach LinkPrice"
    );
  }
}
