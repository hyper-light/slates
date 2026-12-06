//! git's receive-pack behind the HTTP edge (A-654 part 3; §4.17.2 "A push" and "Transports" item 1; gitprotocol-http's
//! smart service): `GET <repo>/info/refs?service=git-receive-pack` answered with the push driver's advertisement, and a
//! `POST <repo>/git-receive-pack` answered as `git receive-pack --stateless-rpc` answers one, through the one driver
//! both edges call (`crate::git_push::ReceivePack`, A-654 part 2): the hook gate, the quarantine, the policy through
//! A-644 part 2's check point, the verdicts over the shard's greens and A-635's append with A-662's store, git's report.
//!
//! **The shard, lent a step at a time** ([`ShardLender`]). Each of the driver's calls is one step on the repository's
//! owner shard, where the site moved the connection (A-625 part 3), and holds nothing of the shard after it returns; the
//! exchange keeps the driver between the edge's turns and is lent the shard's state afresh for each step, so a push never
//! holds its shard across a wait. The request's body goes to the driver a run at a time as it arrives, charged to the
//! push's room, what its shard could admit (A-704); once the body has ended the push is answered a step at a time (A-665 part 3): the shard yielded
//! between the turns of a hook's view's sealing, and a hook run off the shard's step, its answer handed back in a step
//! of its own. What the push wrote is given back a pkt-line's room at a time (`slates_git::pktline::MAX_LEN`), as
//! upload-pack's answer is, so no reply run is longer. A hook runs until it ends or the client goes: the edge's signal of
//! its client gone ([`ClientGone`], the connection's socket closing while the push is answered) ends its run, and what
//! the hook would have judged is refused (A-665 part 4). The daemon's presenter shows no hook's view yet
//! (`crate::git_push::Unpresented`), so a push whose repository configures a git hook is refused `hook not run`.
//!
//! **Versions.** receive-pack answers protocol version 0 whatever the client asks, as git's own does: `receive-pack.c`
//! (git 2.50.1, `cmd_receive_pack`) ignores a request for version 2 ("push support for protocol v2 has not been
//! implemented yet") and writes `version 1` before its advertisement to a client asking version 1, as this one does; the
//! site writes the `# service=` prelude for every version but 2, as `http-backend.c`'s `get_info_refs` does. Stock git's
//! client asks version 0 for a push (`remote-curl.c`'s `discover_refs` falls back from version 2 for any service but
//! upload-pack).
//!
//! **Refusals.** The reply's head, `200`, is written before the push's body is read, as `http-backend` writes its own
//! (A-722's `StatusMode::AtHead`), so no step's refusal can be a status. One refused while the body is read cuts the
//! connection short, as git's own does when its receive-pack dies while `http-backend` still pipes it the body. One
//! refused once the body is read whole (its checks, its seal, its decision, its homing or landing, the wait for its
//! records) ends the reply in git's words instead: [`crate::git_push::words`], the SSH site's wording, on band 3, git's
//! band for a fatal error after which the stream ends (`sideband.c`'s "remote error"), when the client asked its answer
//! multiplexed, or as git's report of a refused pack, `unpack <words>` and each command `ng` with them, when it asked a
//! report without side-band-64k (`crate::git_push::ReceivePack::refused_report`); the reply ended cleanly either way,
//! counted [`PUSH_REFUSED_AFTER_BODY`]. A refusal there once cut
//! the connection too, which stock git reads as curl's error 18 with no word of why: a whole-history push of git/git
//! refused past its room in its answer, 6 of 6 cut at 57 to 63 s (w-interop, 2026-11-21). A command's own refusal is no
//! failure: the report answers it, as `http-backend`'s does. A request that asks nothing (a flush alone, the probe stock
//! git's client posts before a large push to learn whether it may, `remote-curl.c`'s `probe_rpc`) is answered with no
//! report, as git's receive-pack writes none for it. Any other push whose reply would end having given nothing (a
//! refusal before its first command was read, so neither side-band nor a command to report is known) is failed
//! instead, counted [`PUSH_ENDED_EMPTY`] and logged with the bytes it read, and every refusal after the body is logged
//! with its cause: an empty `200` is what stock git reads as "unexpected disconnect while reading sideband packet" with
//! no word of why, and the edge counted it completed (main 01a20182's gate 4, run 45363070862, 2026-11-24).

use slates_git::http::{Service, Version};
use slates_git::pktline::{self, MAX_LEN, Packet};
use slates_git::receive::{Received, Refusal};
use slates_git::sideband::{self, Band};
use slates_http::reply::Status;

use super::{GitServices, ServiceRefused, Start};
use crate::git_push::words::{self, NOT_SERVED};
use crate::git_push::{Answering, PushFailed, ReceivePack, Unpresented};
use crate::state::ShardState;
use crate::vcs_http::{ClientGone, Exchange, Failed};

/// Format: git's keepalive under `side-band-64k`: a pkt-line of band 1 alone, no data (`receive-pack.c`'s `"0005\1"`),
/// which a client's demultiplexer reads and passes over.
const KEEPALIVE: &[u8] = b"0005\x01";

/// Format: the line git's receive-pack writes before its advertisement to a client asking protocol version 1
/// (`receive-pack.c`, `cmd_receive_pack`).
const VERSION_1: &[u8] = b"version 1\n";

/// Counter: pushes refused once their body was read whole, whose reply ended in git's words (the module doc,
/// "Refusals").
pub(crate) const PUSH_REFUSED_AFTER_BODY: &str = "vcs_http.git.push_refused_after_body";

/// Counter: pushes whose reply would have ended with nothing given though they were no probe (a request of no command):
/// failed instead, so the client sees its connection cut, and logged with what the push took (main 01a20182's gate 4,
/// 2026-11-24). Zero in every correct use.
pub(crate) const PUSH_ENDED_EMPTY: &str = "vcs_http.git.push_ended_empty";

/// Where receive-pack is lent its repository's owner shard's state, afresh for each step of a push (the module doc); the
/// SSH site's receive-pack is lent it the same way (`crate::vcs_ssh`'s `receive`, A-683).
pub(crate) trait ShardLender {
  /// Runs `step` over the shard's state; none when it is not lent (no state on this thread, the shard fenced, or its
  /// state lent already).
  fn lend<R>(&mut self, step: impl FnOnce(&mut ShardState) -> R) -> Option<R>;
}

/// The daemon's lender: the state of the shard the exchange runs on, the repository's own once the site has moved its
/// connection there (A-625 part 3). Whenever a lent step advances this partition's DB sequence or yielded-repository
/// count (e.g., an HTTP or SSH `git-receive-pack` commit), the owner partition's shared read-cache generation is
/// invalidated synchronously before returning so no concurrent reader on any shard observes pre-push refs or packs.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ThisShard;

impl ShardLender for ThisShard {
  fn lend<R>(&mut self, step: impl FnOnce(&mut ShardState) -> R) -> Option<R> {
    let mut mutated = false;
    let out = crate::state::with_state(|state| {
      let before = (state.db.next_seq(), state.yielded_repositories.len());
      let out = step(state);
      let after = (state.db.next_seq(), state.yielded_repositories.len());
      mutated = after != before;
      out
    })?;
    if mutated {
      super::cache::invalidate_this_partition();
    }
    Some(out)
  }
}

/// git's receive-pack through the push driver on the shard `lender` lends, each push admitted what its shard could
/// admit (`crate::vcs_share::room`, A-704, A-724), never the edge's request room. upload-pack is not its half: it answers `503` for it
/// ([`super::Halves`] pairs the two).
#[derive(Clone, Debug)]
pub(crate) struct ReceiveServices<L> {
  /// Where the shard's state is lent.
  lender: L,
  /// How long a push's answer may write nothing before git's keepalive is written (`DaemonConfig::git_keepalive_ns`).
  keepalive_ns: u64,
}

/// A homing or a landing in flight (R2), awaited no longer than the answer may stay silent (`silent_until`): what it
/// carried, or none once the silence is up (its keepalive is written, and the wait goes on at the next turn).
async fn carried_within(
  waiting: &mut slates_rt::sync::ChannelReceiver<crate::git_push::Carried>,
  silent_until: Option<u64>,
) -> Result<Option<crate::git_push::Carried>, Cut> {
  let unavailable = || Cut::Unserved;
  let Some(until) = silent_until else {
    return waiting.recv().await.map(Some).map_err(|_| unavailable());
  };
  let left = until.saturating_sub(slates_rt::futures::now_ns());
  match slates_rt::futures::within(left, waiting.recv()).await {
    Ok(Some(Ok(carried))) => Ok(Some(carried)),
    Ok(None) => Ok(None),
    Ok(Some(Err(_))) | Err(_) => Err(unavailable()),
  }
}

/// A push's report held until its records are held at f + 1 (§4.8's commit rule; A-724 piece 8c): the report, what the
/// push received (its `ng` report is made from it, should the barrier give up), and the barrier's wait.
struct HeldReport {
  report: Vec<u8>,
  received: Box<Received>,
  waited: crate::state_log::Waited,
}

/// The report held until the push's records are held at f + 1: given once they are (true); once a whole window passes
/// with nothing it waits for moving (`crate::state_log::Waited`), each command it applied reported `ng <ref> unable to
/// commit` in its stead (`git_push::uncommitted_report`), never a cut connection; or, once `silent_until` passes, left
/// for the next turn (false) so git's keepalive is written meanwhile (R2).
async fn held_report_given<L: ShardLender>(
  lender: &mut L,
  repository: slates_db::catalog::RepositoryId,
  (held_report, given): (&mut Option<HeldReport>, &mut Vec<u8>),
  silent_until: Option<u64>,
) -> Result<bool, Cut> {
  let unavailable = || Cut::Unserved;
  let budget = crate::fleet::live_budget();
  loop {
    if lender
      .lend(|state| crate::state_log::names_committed(state, repository))
      .ok_or_else(unavailable)?
    {
      if let Some(held) = held_report.take() {
        given.extend_from_slice(&held.report);
      }
      return Ok(true);
    }
    let reading = lender
      .lend(|state| crate::state_log::barrier_reading(state, repository))
      .ok_or_else(unavailable)?;
    let expired = held_report
      .as_mut()
      .is_none_or(|held| held.waited.expired(reading));
    if expired {
      let _ = lender.lend(|state| {
        state.count(crate::state_log::PUSH_UNCOMMITTED, 1);
        crate::state_log::log_uncommitted(state, repository);
      });
      if let Some(held) = held_report.take() {
        given.extend_from_slice(&crate::git_push::uncommitted_report(&held.received));
      }
      return Ok(true);
    }
    if silent_until.is_some_and(|until| slates_rt::futures::now_ns() >= until) {
      return Ok(false);
    }
    slates_rt::futures::sleep(budget.poll_interval_ns.max(1))
      .await
      .map_err(|_| unavailable())?;
  }
}

impl<L> ReceiveServices<L> {
  /// receive-pack over the state `lender` lends, git's keepalive written after `keepalive_ns` of a silent answer.
  pub(crate) fn new(lender: L, keepalive_ns: u64) -> Self {
    Self {
      lender,
      keepalive_ns,
    }
  }
}

impl<L: ShardLender + Clone> GitServices for ReceiveServices<L> {
  type Exchange = Receive<L>;

  fn start(&mut self, start: &Start<'_>) -> Result<Receive<L>, ServiceRefused> {
    if start.service != Service::ReceivePack {
      return Err(ServiceRefused::Unavailable);
    }
    let mut given = Vec::new();
    if start.advertise && start.version == Version::V1 {
      pktline::write(Packet::Data(VERSION_1), &mut given)
        .map_err(|_| ServiceRefused::Unwritable)?;
    }
    let who = (start.principal, start.repository.id);
    let asked = start.advertise;
    let push = self
      .lender
      .lend(|state| ReceivePack::start(state, who, asked, &mut given, Unpresented))
      .ok_or(ServiceRefused::Unavailable)?
      .map_err(refused)?;
    Ok(Receive {
      lender: self.lender.clone(),
      name: start.repository.name.clone(),
      push,
      advertise: start.advertise,
      given,
      sent: 0,
      answering: false,
      keepalive_ns: self.keepalive_ns,
      last_written_ns: slates_rt::futures::now_ns(),
      carrying: None,
      held_report: None,
      intake: None,
    })
  }
}

/// One receive-pack exchange: the advertisement, or one push whose request's body is read as it arrives and answered
/// once it has ended (the module doc).
pub(crate) struct Receive<L> {
  /// Where the shard's state is lent.
  lender: L,
  /// The repository's name, for a refusal's words.
  name: String,
  /// The push, between the edge's turns.
  push: ReceivePack,
  /// Whether the exchange is the advertisement.
  advertise: bool,
  /// What is given back: the advertisement, written as the push started, or the report, written as it is answered.
  given: Vec<u8>,
  /// How much of it the edge has been given.
  sent: usize,
  /// Whether the push is still being answered as its reply is given: a push under side-band-64k whose answer wrote
  /// nothing for its keepalive interval, answered in the reply's turns, git's keepalive written between (A-722: a long push
  /// answered nothing until its report, and a client's read gave up on the silence, the load-only edge tests).
  answering: bool,
  /// How long the answer may write nothing before git's keepalive is written.
  keepalive_ns: u64,
  /// When the exchange last wrote: its head, or an interim keepalive while its body was read.
  last_written_ns: u64,
  /// The push's homing or its changeset's landing, carried off the shard's step by a task of its own
  /// (`crate::git_push::carry`), its outcome awaited across the answer's turns, so the wait writes git's keepalive (R2:
  /// a homing or a store's flush that outlasted the client's read window left the answer silent).
  carrying: Option<slates_rt::sync::ChannelReceiver<crate::git_push::Carried>>,
  /// The push's report, written and held back until its records are held at `f + 1` (A-724 piece 8c's commit rule), and
  /// when that wait began: given then, git's keepalive written meanwhile (R2).
  held_report: Option<HeldReport>,
  /// Per-repository FIFO push intake guard acquired on the first body chunk and released once
  /// intake completes, hits a slow/overdue peer, launches a hook, or drops.
  intake: Option<crate::vcs_share::turns::IntakeGuard>,
}

impl<L: ShardLender> Exchange for Receive<L> {
  /// Releases the repository's intake gate if the peer stalled past its learned read wait bound,
  /// so a slow or paused client never head-of-line blocks sibling pushes.
  fn body_overdue(&mut self) {
    self.intake = None;
  }

  /// git's keepalive while the push's pack is still being read (A-722; the module doc): once its commands show
  /// side-band-64k, whenever the keepalive interval has passed since the exchange last wrote.
  fn interim(&mut self, out: &mut Vec<u8>) {
    if self.advertise || !self.push.side_band() {
      return;
    }
    let now = slates_rt::futures::now_ns();
    if now.saturating_sub(self.last_written_ns) >= self.keepalive_ns {
      out.extend_from_slice(KEEPALIVE);
      self.last_written_ns = now;
    }
  }

  async fn body(&mut self, run: &[u8]) -> Result<(), Failed> {
    // An advertisement's request is a `GET`, whose body asks nothing: `http-backend` reads none for it.
    if self.advertise {
      return Ok(());
    }
    if !run.is_empty() && self.intake.is_none() {
      self.intake = Some(crate::vcs_share::turns::take_intake(self.push.repository()).await);
    }
    let Self { lender, push, .. } = self;
    // Refused while its body is read, a side-band push's reply has begun (its head, a keepalive), so the client sees the
    // connection end: the cause is logged here, as nothing else names it.
    let Some(taken) = push.input_pipelined(lender, run).await else {
      slates_machine::log_line!("slates-server: a push's body was refused: its shard was not lent");
      return Err(Failed(Status::SERVICE_UNAVAILABLE));
    };
    taken.map(|_| ()).map_err(|failure| {
      slates_machine::log_line!("slates-server: a push's body was refused: {failure:?}");
      failed(failure)
    })
  }

  async fn body_end(&mut self, gone: ClientGone<'_>) -> Result<(), Failed> {
    if self.advertise {
      return Ok(());
    }
    let Self { lender, push, .. } = self;
    let ended = match push.end_pipelined(lender).await {
      Some(Ok(_)) => Ok(()),
      Some(Err(failure)) => Err(Cut::Failed(failure)),
      None => Err(Cut::Unserved),
    };
    if let Err(cut) = ended {
      self.cut(cut);
      return Ok(());
    }
    // A push under side-band-64k is answered here until its answer would have been silent for git's keepalive interval
    // since the exchange last wrote (its head, or a keepalive while its body was read), then in the reply's turns with
    // the keepalive between (the module doc); one without is answered here whole, as nothing can be written to it but
    // its report. Either way a refusal from here on ends the reply in git's words (the module doc, "Refusals").
    let silent_until = self
      .push
      .side_band()
      .then(|| self.last_written_ns.saturating_add(self.keepalive_ns));
    match self.answer_until(gone, silent_until).await {
      Ok(answered) => self.answering = !answered,
      Err(cut) => {
        self.cut(cut);
        return Ok(());
      }
    }
    self.intake = None;
    // Not answered within the interval: its keepalive is due now, the reply's first run (R2: it was written only after
    // the reply's own interval more, so the first byte after the body came two intervals in, 10 s, the client's patience
    // in the edge tests, which failed 18 of 18 under load).
    if self.answering && self.sent >= self.given.len() {
      self.given.extend_from_slice(KEEPALIVE);
    }
    Ok(())
  }

  async fn reply(&mut self, out: &mut Vec<u8>, gone: ClientGone<'_>) -> Result<bool, Failed> {
    if self.sent >= self.given.len() && self.answering {
      let silent_until = slates_rt::futures::now_ns().saturating_add(self.keepalive_ns);
      match self.answer_until(gone, Some(silent_until)).await {
        Ok(answered) => {
          self.answering = !answered;
          if !answered && self.sent >= self.given.len() {
            self.given.extend_from_slice(KEEPALIVE);
          }
        }
        Err(cut) => self.cut(cut),
      }
    }
    let rest = self.given.get(self.sent..).unwrap_or_default();
    let run = rest.get(..MAX_LEN).unwrap_or(rest);
    out.extend_from_slice(run);
    self.sent = self.sent.saturating_add(run.len());
    let more = self.answering || self.sent < self.given.len();
    if !more && self.ended_empty() {
      return Err(Failed(Status::INTERNAL_SERVER_ERROR));
    }
    Ok(more)
  }
}

/// Why a push whose body was read whole was refused (the module doc, "Refusals").
enum Cut {
  /// The driver refused it.
  Failed(PushFailed),
  /// Its shard was not lent, its carrying task could not be made or answered, or its records were not held at `f + 1`
  /// within the commit's budget.
  Unserved,
}

impl<L: ShardLender> Receive<L> {
  /// Whether the reply, ending now, gave nothing in all though it answered a push that was no probe: a `200` with an
  /// empty body, which stock git reads as "unexpected disconnect while reading sideband packet" with no word of why, and
  /// the edge as completed (main 01a20182's gate 4, 2026-11-24). The reply is failed instead, so the client sees its
  /// connection cut and the edge logs it; counted [`PUSH_ENDED_EMPTY`] and logged here with what the push took.
  fn ended_empty(&mut self) -> bool {
    if !self.given.is_empty() || self.advertise || self.push.asked_nothing() {
      return false;
    }
    let read = self.push.read_bytes();
    let _ = self.lender.lend(|state| state.count(PUSH_ENDED_EMPTY, 1));
    slates_machine::log_line!(
      "slates-server: a push to {} would have ended its reply with nothing given ({read} bytes read): failed",
      self.name
    );
    true
  }

  /// Ends the reply to a push refused once its body was read whole, `cut`, in git's words (the module doc, "Refusals"):
  /// on band 3 after what was given already, when the client asked its answer multiplexed, and otherwise as the report
  /// `unpack <words>` with each command `ng`, when it asked a report; nothing more is answered.
  fn cut(&mut self, cut: Cut) {
    self.answering = false;
    self.carrying = None;
    self.held_report = None;
    self.intake = None;
    let _ = self
      .lender
      .lend(|state| state.count(PUSH_REFUSED_AFTER_BODY, 1));
    // Logged with what the push took, since the client reads only the words below, if any (gate 4: a push refused before
    // its first command was read had none to give, and nothing named it).
    let cause = match &cut {
      Cut::Failed(failure) => format!("{failure:?}"),
      Cut::Unserved => "its shard not lent or its records not held".to_owned(),
    };
    slates_machine::log_line!(
      "slates-server: a push to {} ({:?}) was refused after its body ({} bytes read, side-band {}): {cause}",
      self.name,
      self.push.repository(),
      self.push.read_bytes(),
      self.push.side_band()
    );
    let words = match cut {
      Cut::Failed(failure) => words::failed(&failure, &self.name),
      Cut::Unserved => NOT_SERVED.to_owned(),
    };
    if self.push.side_band() {
      sideband::write(Band::Error, words.as_bytes(), &mut self.given);
    } else if let Some(report) = self.push.refused_report(&words) {
      self.given.extend_from_slice(&report);
    }
  }

  /// Answers the push a step at a time until it is answered (whether it is), or, once `silent_until` passes on the
  /// shard's clock with nothing new to give, until its next turn (A-722's keepalive): each step takes its repository's
  /// turn on the shard and keeps it through the yield after, so a repository's pushes share one turn a round (A-724,
  /// `crate::vcs_share::turns`); a hook runs off the shard, its repository's other pushes taking their turns meanwhile.
  async fn answer_until(
    &mut self,
    gone: ClientGone<'_>,
    silent_until: Option<u64>,
  ) -> Result<bool, Cut> {
    // The client's going ends a hook's run alone, and no hook runs off unix.
    #[cfg(not(unix))]
    let _ = gone;
    let unavailable = || Cut::Unserved;
    let Self {
      lender,
      push,
      given,
      sent,
      carrying,
      held_report,
      intake,
      ..
    } = self;
    #[cfg(not(unix))]
    let _ = intake;
    let repository = push.repository();
    loop {
      if !finish_carrying(lender, push, carrying, silent_until).await? {
        return Ok(false);
      }
      if held_report.is_some() {
        return held_report_given(lender, repository, (held_report, given), silent_until).await;
      }
      if !resolve_waiting_deltas(lender, push, repository, silent_until).await? {
        return Ok(false);
      }
      let turn = crate::vcs_share::turns::take(repository).await;
      let before = given.len();
      let step = lender
        .lend(|state| push.answer_step_paced(state, given, silent_until))
        .ok_or_else(unavailable)?
        .map_err(Cut::Failed)?;
      match step {
        Answering::Answered(received) => {
          drop(turn);
          // Synchronously bump this partition's shared read-cache generation before returning the
          // push reply so no concurrent reader on any shard observes pre-push refs or packs.
          super::cache::invalidate_this_partition();
          if finish_answered(
            lender,
            repository,
            (received, before, silent_until),
            (held_report, given),
          )
          .await?
          {
            return Ok(true);
          }
        }
        Answering::Turned => {
          if !finish_turned(lender, push, carrying, (*sent, given.len(), silent_until)).await? {
            return Ok(false);
          }
          turn.yield_holding().await;
        }
        #[cfg(unix)]
        Answering::Hook(call) => {
          // A hook runs off the shard: its repository's other pushes take their turns and intakes meanwhile.
          drop(turn);
          *intake = None;
          let answer = call.run(gone.gone()).await;
          lender
            .lend(|state| push.hook_ran(state, answer, given))
            .ok_or_else(unavailable)?
            .map_err(Cut::Failed)?;
        }
      }
    }
  }
}

/// Holds or commits an answered push report at `f + 1` (§4.8's commit rule; A-724 piece 8c).
/// Returns `Ok(true)` when the report is finalized in `given`, or `Ok(false)` when stashed in
/// `held_report` to continue under keepalive pacing.
async fn finish_answered<L: ShardLender>(
  lender: &mut L,
  repository: slates_db::catalog::RepositoryId,
  (received, before, silent_until): (Box<slates_git::receive::Received>, usize, Option<u64>),
  (held_report, given): (&mut Option<HeldReport>, &mut Vec<u8>),
) -> Result<bool, Cut> {
  if silent_until.is_some() {
    let mark = lender
      .lend(|state| crate::state_log::push_progress(state, repository))
      .ok_or(Cut::Unserved)?;
    *held_report = Some(HeldReport {
      report: given.split_off(before),
      received,
      waited: crate::state_log::Waited::new(mark),
    });
    return Ok(false);
  }
  if !crate::state_log::names_committed_within(repository).await {
    given.truncate(before);
    given.extend_from_slice(&crate::git_push::uncommitted_report(&received));
  }
  Ok(true)
}

/// Settles one [`Answering::Turned`] step: brings back any let-go window, launches any requested
/// homing/landing carry, and returns `Ok(false)` when a keepalive or pending output should flush.
async fn finish_turned<L: ShardLender>(
  lender: &mut L,
  push: &mut ReceivePack,
  carrying: &mut Option<slates_rt::sync::ChannelReceiver<crate::git_push::Carried>>,
  (sent, given_len, silent_until): (usize, usize, Option<u64>),
) -> Result<bool, Cut> {
  push.bring_back_waited().await;
  if let Some(asked) = push.take_homing() {
    *carrying = Some(spawn_homing(lender, asked)?);
  }
  let due = silent_until.is_some_and(|until| slates_rt::futures::now_ns() >= until);
  Ok(!(due || sent < given_len && silent_until.is_some()))
}

/// Awaits any in-flight homing or changeset landing (R2) within `silent_until`, handing its
/// outcome back to `push` on the owner shard; returns `Ok(false)` when a keepalive is due.
async fn finish_carrying<L: ShardLender>(
  lender: &mut L,
  push: &mut ReceivePack,
  carrying: &mut Option<slates_rt::sync::ChannelReceiver<crate::git_push::Carried>>,
  silent_until: Option<u64>,
) -> Result<bool, Cut> {
  if let Some(waiting) = carrying.as_mut() {
    let Some(carried) = carried_within(waiting, silent_until).await? else {
      return Ok(false);
    };
    *carrying = None;
    lender
      .lend(|state| push.homed(state, carried))
      .ok_or(Cut::Unserved)?;
  }
  Ok(true)
}

/// Drives deferred multi-shard waiting-delta resolution while `push.is_resolving()`, returning
/// `Ok(true)` once resolution completes or `Ok(false)` when `silent_until` expires so a side-band
/// keepalive is flushed.
async fn resolve_waiting_deltas<L: ShardLender>(
  lender: &mut L,
  push: &mut ReceivePack,
  repository: slates_db::catalog::RepositoryId,
  silent_until: Option<u64>,
) -> Result<bool, Cut> {
  while push.is_resolving() {
    let turn = crate::vcs_share::turns::take(repository).await;
    let done = push
      .resolve_step_pipelined(lender)
      .await
      .ok_or(Cut::Unserved)?
      .map_err(Cut::Failed)?;
    drop(turn);
    if !done && silent_until.is_some_and(|until| slates_rt::futures::now_ns() >= until) {
      return Ok(false);
    }
  }
  Ok(true)
}

/// Spawns a detached task carrying `asked` off the shard's step and returns its outcome channel.
fn spawn_homing<L: ShardLender>(
  lender: &mut L,
  asked: crate::git_push::Carry,
) -> Result<slates_rt::sync::ChannelReceiver<crate::git_push::Carried>, Cut> {
  let unavailable = || Cut::Unserved;
  let (origin, shards) = lender
    .lend(|state| (state.shard, state.shards.clone()))
    .ok_or_else(unavailable)?;
  let (sent_back, outcome) = slates_rt::sync::channel(1).map_err(|_| unavailable())?;
  slates_rt::futures::spawn_detached(async move {
    let carried = crate::git_push::carry(origin, &shards, asked).await;
    let _ = sent_back.try_send(carried);
  })
  .map_err(|_| unavailable())?;
  Ok(outcome)
}

/// Why the driver did not start a push, as the site refuses it (the module doc, "Refusals").
fn refused(failure: PushFailed) -> ServiceRefused {
  match failure {
    PushFailed::NotFound | PushFailed::NotGit => ServiceRefused::NoRepository,
    PushFailed::NoStore => ServiceRefused::Unavailable,
    PushFailed::Policy(_) => ServiceRefused::Unreadable,
    PushFailed::Exchange(_) | PushFailed::Unchecked => ServiceRefused::Unwritable,
    // Past a share or the snapshot's room (A-724 piece 3b): retryable, so the site's unavailable.
    PushFailed::Unlanded(_) | PushFailed::PastShare { .. } | PushFailed::PastSnapshot { .. } => {
      ServiceRefused::Unavailable
    }
  }
}

/// The status a push refused while its body is read fails with: the connection is cut short whatever it is, since the
/// reply's head is out (the module doc, "Refusals").
fn failed(failure: PushFailed) -> Failed {
  Failed(match failure {
    PushFailed::NotFound | PushFailed::NotGit => Status::NOT_FOUND,
    PushFailed::NoStore => Status::SERVICE_UNAVAILABLE,
    PushFailed::Policy(_) => Status::INTERNAL_SERVER_ERROR,
    PushFailed::Unchecked => Status::BAD_REQUEST,
    PushFailed::Unlanded(_) => Status::SERVICE_UNAVAILABLE,
    // Past a share or the snapshot's room (A-724 piece 3b): retryable once other pushes end or the slot grows, never
    // `413`, which says the push is too large for the server whatever else happens.
    PushFailed::PastShare { .. } | PushFailed::PastSnapshot { .. } => Status::SERVICE_UNAVAILABLE,
    PushFailed::Exchange(refusal) => exchange_status(refusal),
  })
}

/// The status of an exchange receive-pack refused: the client's request for what git's protocol does not allow, the
/// push's room or the system's memory for what it would take, the server for what it could not write.
fn exchange_status(refusal: Refusal) -> Status {
  match refusal {
    Refusal::PktLine(_)
    | Refusal::Truncated { .. }
    | Refusal::UnexpectedPacket { .. }
    | Refusal::Command { .. }
    | Refusal::Shallow { .. }
    | Refusal::Capabilities { .. }
    | Refusal::ObjectFormat { .. }
    | Refusal::PushCert { .. } => Status::BAD_REQUEST,
    Refusal::PastAdmission(_) => Status::CONTENT_TOO_LARGE,
    Refusal::AllocationRefused { .. } => Status::SERVICE_UNAVAILABLE,
    Refusal::Advertisement(_) | Refusal::LineTooLong { .. } => Status::INTERNAL_SERVER_ERROR,
  }
}

#[cfg(test)]
#[path = "../tests/receive.rs"]
mod tests;
