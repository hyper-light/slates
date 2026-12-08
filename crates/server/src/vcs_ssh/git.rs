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

  /// A write of the connection while an answer is written (A-859 part A / W12-D on SSH, sharing
  /// the unified [`crate::vcs_http::git::upload::pace_git_write`] path with HTTP upload-pack).
  fn paced(&mut self, sent: crate::vcs_store::upload::Sent) {
    if self.answer.is_none() {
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
}
