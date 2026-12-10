//! git's receive-pack behind the SSH edge (A-683, A-654's SSH call; §4.17.2 "A push" and "Transports" item 2): A-654
//! part 2's driver ([`ReceivePack`], the one both edges call) run over an SSH session's standard input and output on
//! the repository's owner shard, as the HTTP site runs it (`crate::vcs_http::git`'s `receive`, A-654 part 3).
//!
//! **The shard, lent a step at a time** (the HTTP site's [`ShardLender`]; in the daemon its `ThisShard`, the state of
//! the shard the connection runs on). Each of the driver's calls is one step on the repository's owner shard and holds
//! nothing of the shard after it returns; the command keeps the driver between the edge's turns and is lent the shard's
//! state afresh for each step, so a push never holds its shard across the edge's awaits, as the driver asks of its
//! callers. Both edges lend the shard through the one seam, so a push meets its shard alike over SSH and over HTTPS.
//!
//! **The session**, as git's own receive-pack runs over SSH \[C: git v2.50.1 `builtin/receive-pack.c`,
//! `cmd_receive_pack`, lines 2558-2649; the copy `docs/wip/research/vcs-servers.md` §5.9 pins\]. receive-pack speaks
//! first: its advertisement is written as the command starts, after a `version 1` line for a client that asked for
//! protocol v1 through `GIT_PROTOCOL`, while a client that asked for v2 is answered at v0, as git answers it ("push
//! support for protocol v2 has not been implemented yet, so ignore the request to use v2 and fallback to using v0").
//! The client's bytes are handed to the driver as they arrive, its request and then its pack, the driver keeping only
//! what the push holds (A-620's session). Once the driver has read the push whole and checked it, it decides it and
//! writes git's report, and the command exits 0 whatever each command's outcome, as git's does: a refused ref is the
//! report's to say. A request of no command, a flush alone (git's push of nothing to update), is answered with nothing,
//! as git's is. The client's end of input checks a push whose pack was cut short, which the report answers with git's
//! `unpack` words; the end of a request cut short is refused, as git's reader refuses it.
//!
//! **A pack read beside the shard** (A-983). A pack past the driver's promotion point is inflated on a helper's thread,
//! which ends it after the step that handed its last bytes over. git's client then sends nothing more, not even its
//! channel's EOF: it waits for the report. So while the helper holds bytes it has not read through, the push can step
//! again without its client ([`Next::More`]), and that step waits for what the helper comes to and for the client both,
//! whichever is first: more of the client's bytes go to the session at once, so reading them overlaps the helper's work,
//! and a client gone ends the connection at once, the push dropped with its helper's job. Waiting for the client's input
//! alone there left both sides waiting for good.
//!
//! **The answer, a step at a time** (A-665 part 3), as the HTTP site answers it: each of the command's steps is one of
//! the driver's answer steps, so a turn of a hook's view sealed is a step and the edge yields the shard between steps,
//! and a hook runs off the shard's step, what it answered handed back in a lend of its own. The daemon's presenter shows
//! no hook's view yet (`crate::git_push::Unpresented`), so a push whose repository configures a git hook is refused
//! `hook not run` until the presenter shows one; a hook's run ends once the edge's signal says the client has gone
//! (`super::site::ClientGone`), as the HTTP site's does.
//!
//! **Refusals**, each on standard error with git's `die` status, as git's receive-pack dies: a repository gone since
//! the site found it, in the site's words for a missing one (git's own after `enter_repo`, line 2547); a store not
//! held here, or a shard whose state is not lent (no state on this thread, the shard fenced, or its state lent
//! already), in the site's words for a service not served, as the HTTP site answers both `503`; a policy git's matcher
//! cannot read, in the site's words for it; and an exchange the driver refused, in git's own words where git dies with
//! fixed ones \[C: git v2.50.1 `pkt-line.c` lines 158, 371, 433, 450 and 458, sha256 `a8a3cf58e3026ddd…`;
//! `receive-pack.c` lines 2052, 2111, 2143 and 2164\], without the bytes git quotes after some, which the driver has
//! read and the command no longer holds, and in slates' words where git has none (a push past its room, memory the
//! system refused).
//!
//! **Bounds.** The client's input held is at most the channel's window, which the session refuses to exceed; each step
//! hands all of it to the driver, which keeps what it must within the push's room (what its shard could admit, A-704), and the window is given back. The step that ends the pack checks the whole push
//! and the next decides it, each within that room: the driver's own steps. The advertisement and the report are written
//! whole: a line a ref the pusher may read, and a line a command.
//!
//! **Where.** The driver runs where the connection is served, on the shard whose own partition the site found the
//! repository on (`crate::vcs_http::daemon_edge::ShardRepositories`): the repository's owner, since the edge moves a
//! connection whose `exec` names a repository another shard holds to that shard before the site dispatches it (A-651
//! part 4, as the HTTP edge moves one), and the command, made there, is lent that shard's state.

use core::task::Poll;

use slates_db::catalog::{Principal, RepositoryId};
use slates_git::http::Version;
use slates_git::pktline::{self, Packet};

use super::site::{ClientGone, Command, GIT_DIE_STATUS, Next, Refused, Stepped};
use crate::git_push::words::{self, HUNG_UP, NOT_SERVED};
use crate::git_push::{Answering, InflateTurn, PushFailed, ReceivePack, Unpresented};
use crate::state::ShardState;
use crate::vcs_http::git::ShardLender;

/// Format: the line git's receive-pack writes before its advertisement to a client that asked for protocol v1
/// (`receive-pack.c` line 2571).
const VERSION_ONE: &[u8] = b"version 1\n";

/// One receive-pack session over SSH (the module doc), its shard's state lent by `S`.
pub(crate) struct ReceiveCommand<S> {
  /// Where the shard's state is lent.
  lender: S,
  /// Who pushes.
  principal: Principal,
  /// The repository.
  repository: RepositoryId,
  /// The repository's name, for a refusal's words.
  name: String,
  /// The protocol version the client asked for (`GIT_PROTOCOL`).
  version: Version,
  /// The push, once started.
  push: Option<ReceivePack>,
  /// Whether the driver has read the push whole and checked it, so it waits for its answer.
  checked: bool,
  /// The repository's turn on the shard, kept from an answer's step through the edge's yield after it (A-724,
  /// `crate::vcs_share::turns`).
  turn: Option<crate::vcs_share::turns::Turn>,
  /// The client's input held, not yet handed to the driver.
  input: Vec<u8>,
  /// Whether the client's input has ended.
  input_ended: bool,
  /// What the command wrote that the channel has not taken.
  out: Vec<u8>,
}

impl<S: ShardLender> ReceiveCommand<S> {
  /// A push of `principal`'s to the repository `repository` named `name`, at protocol `version`, its
  /// shard's state lent by `lender`; the push's room is the driver's (`crate::vcs_share::room`, A-704, A-724).
  pub(crate) fn new(
    lender: S,
    principal: Principal,
    (repository, name): (RepositoryId, String),
    version: Version,
  ) -> Self {
    Self {
      lender,
      principal,
      repository,
      name,
      version,
      push: None,
      checked: false,
      turn: None,
      input: Vec::new(),
      input_ended: false,
      out: Vec::new(),
    }
  }

  /// Starts the push (the module doc's session): `version 1` for a v1 client, then the driver's advertisement.
  fn start(&mut self) -> Result<Stepped, Refused> {
    if self.version == Version::V1 {
      pktline::write(Packet::Data(VERSION_ONE), &mut self.out)
        .map_err(|_too_long| died(&self.exchange_failed()))?;
    }
    let Self {
      lender,
      principal,
      repository,
      out,
      ..
    } = self;
    let started = lent(lender, |state| {
      ReceivePack::start(state, (&*principal, *repository), true, out, Unpresented)
    })?;
    self.push = Some(started.map_err(|failed| refused(failed, &self.name))?);
    Ok(Stepped {
      consumed: 0,
      next: self.waiting(),
    })
  }

  /// What the push waits for while it reads: another step when input is held, has ended, the push is checked, or its
  /// pack is still being read beside the shard (the module doc); the client's input otherwise.
  fn waiting(&self) -> Next {
    let inflating = self.push.as_ref().is_some_and(ReceivePack::is_inflating);
    if self.checked || self.input_ended || !self.input.is_empty() || inflating {
      Next::More
    } else {
      Next::Input
    }
  }

  /// The step of a push with no input to hand over: what its pack, read beside the shard, comes to next is taken as it
  /// comes, unless the client is heard first (the module doc).
  async fn read_beside(&mut self, gone: ClientGone<'_>) -> Result<Stepped, Refused> {
    let next = match self.push.as_mut().filter(|push| push.is_inflating()) {
      None => Next::Input,
      Some(push) => {
        let turn = push
          .inflate_turn(&mut self.lender, heard(gone))
          .await
          .ok_or_else(|| died(NOT_SERVED))?
          .map_err(|failed| refused(failed, &self.name))?;
        match turn {
          InflateTurn::Taken(checked) => {
            self.checked = checked;
            self.waiting()
          }
          InflateTurn::Interrupted(Heard::Sent) => Next::More,
          // The edge's own read meets the client's end and ends the connection.
          InflateTurn::Interrupted(Heard::Gone) => Next::Input,
        }
      }
    };
    Ok(Stepped { consumed: 0, next })
  }

  /// The words of a failure of the exchange's own writing, which a short line never meets.
  fn exchange_failed(&self) -> String {
    format!("{}: the advertisement could not be written", self.name)
  }
}

impl<S: ShardLender> Command for ReceiveCommand<S> {
  fn input(&mut self, run: &[u8]) -> Result<(), Refused> {
    self.input.extend_from_slice(run);
    Ok(())
  }

  fn input_end(&mut self) {
    self.input_ended = true;
  }

  async fn step(&mut self, gone: ClientGone<'_>) -> Result<Stepped, Refused> {
    let Some(push) = self.push.as_mut() else {
      return self.start();
    };
    if self.checked {
      // The turn kept through the edge's yield is given back, then taken again behind the repository's other pushes.
      drop(self.turn.take());
      // The push's names and pack homed in the region, then landed on the node's store, before its record names them
      // (A-724 piece 8c; A-767 C5), off the shard's step.
      if let Some(asked) = push.take_homing() {
        let (origin, shards) = lent(&mut self.lender, |state| {
          (state.shard, state.shards.clone())
        })?;
        let carried = crate::git_push::carry(origin, &shards, asked).await;
        lent(&mut self.lender, |state| push.homed(state, carried))?;
        return Ok(Stepped {
          consumed: 0,
          next: Next::More,
        });
      }
      if push.is_resolving() {
        let turn = crate::vcs_share::turns::take(self.repository).await;
        let _ = push
          .resolve_step_pipelined(&mut self.lender)
          .await
          .ok_or_else(|| died(NOT_SERVED))?
          .map_err(|failed| refused(failed, &self.name))?;
        self.turn = Some(turn);
        return Ok(Stepped {
          consumed: 0,
          next: Next::More,
        });
      }
      let turn = crate::vcs_share::turns::take(self.repository).await;
      let (next, kept) = answer_step(
        &mut self.lender,
        push,
        (&mut self.out, &self.name),
        (gone, turn),
      )
      .await?;
      self.turn = kept;
      return Ok(Stepped { consumed: 0, next });
    }
    if !self.input.is_empty() {
      let consumed = self.input.len();
      let input = core::mem::take(&mut self.input);
      self.checked = push
        .input_pipelined(&mut self.lender, &input)
        .await
        .ok_or_else(|| died(NOT_SERVED))?
        .map_err(|failed| refused(failed, &self.name))?;
      return Ok(Stepped {
        consumed,
        next: self.waiting(),
      });
    }
    if self.input_ended {
      self.checked = ended_pipelined(&mut self.lender, push, &self.name).await?;
      return Ok(Stepped {
        consumed: 0,
        next: Next::More,
      });
    }
    self.read_beside(gone).await
  }

  fn output(&self) -> (&[u8], &[u8]) {
    (&[], &self.out)
  }

  fn sent(&mut self, _stderr: usize, stdout: usize) {
    self.out.drain(..stdout.min(self.out.len()));
  }
}

/// How the client was heard while a step waited on something of its own ([`heard`]).
enum Heard {
  /// It may have sent more: whatever it sent is kept for the edge's session.
  Sent,
  /// It has gone.
  Gone,
}

/// Resolves once the edge has something of its client's to take up while a step waits on something of its own. `gone`'s
/// watch keeps the client's bytes as they come without saying so, so the task's next wake ends this wait: theirs, or one
/// of the step's own that came to nothing, which costs the edge a turn and loses nothing.
async fn heard(gone: ClientGone<'_>) -> Heard {
  let mut left = core::pin::pin!(gone.gone());
  let mut waited = false;
  core::future::poll_fn(|cx| {
    if left.as_mut().poll(cx).is_ready() {
      return Poll::Ready(Heard::Gone);
    }
    if waited {
      return Poll::Ready(Heard::Sent);
    }
    waited = true;
    Poll::Pending
  })
  .await
}

/// Runs `step` over the shard's state `lender` lends (the module doc's lend); refused in the not-served words when it is
/// not lent, as the HTTP site answers `503`.
fn lent<S: ShardLender, R>(
  lender: &mut S,
  step: impl FnOnce(&mut ShardState) -> R,
) -> Result<R, Refused> {
  lender.lend(step).ok_or_else(|| died(NOT_SERVED))
}

/// One step of the checked push's answer (the module doc's answer): exited 0 once it is answered whole; another step
/// after a turn of a hook's view sealed, the edge yielding the shard between its steps; another step after a hook run off
/// the shard's step, ended once `gone` says the client has gone (as on the HTTP site, A-665 part 4a), and what it
/// answered handed back. The repository's `turn` (A-724) comes back to be kept through the edge's yield after a turn;
/// it is given back before a hook runs off the shard and once the push is answered.
async fn answer_step<S: ShardLender>(
  lender: &mut S,
  push: &mut ReceivePack,
  (out, name): (&mut Vec<u8>, &str),
  (gone, turn): (ClientGone<'_>, crate::vcs_share::turns::Turn),
) -> Result<(Next, Option<crate::vcs_share::turns::Turn>), Refused> {
  // The client's going ends a hook's run alone, and no hook runs off unix.
  #[cfg(not(unix))]
  let _ = gone;
  let before = out.len();
  let answering = lent(lender, |state| {
    push.answer_step_paced(state, &mut *out, None)
  })?
  .map_err(|failed| refused(failed, name))?;
  match answering {
    Answering::Answered(received) => {
      // Acknowledged only once its records are held at f + 1 (§4.8's commit rule; A-724 piece 8c); past the barrier's
      // window with nothing moving, each command it applied is reported `ng <ref> unable to commit` in its report's stead.
      drop(turn);
      if !crate::state_log::names_committed_within(push.repository()).await {
        out.truncate(before);
        out.extend_from_slice(&crate::git_push::uncommitted_report(&received));
      }
      Ok((Next::Exited(0), None))
    }
    Answering::Turned => {
      // A-864's push readers: a base or object a turn met in a let-go window is brought back and pinned before the next turn.
      push.bring_back_waited().await;
      Ok((Next::More, Some(turn)))
    }
    #[cfg(unix)]
    Answering::Hook(call) => {
      drop(turn);
      let answer = call.run(gone.gone()).await;
      lent(lender, |state| push.hook_ran(state, answer, &mut *out))?
        .map_err(|failed| refused(failed, name))?;
      Ok((Next::More, None))
    }
  }
}

/// The client's input ended before the push was checked: flushes any pipelined batches and checks
/// the push (a pack cut short, which the report answers), or refuses a request cut short.
async fn ended_pipelined<S: ShardLender>(
  lender: &mut S,
  push: &mut ReceivePack,
  name: &str,
) -> Result<bool, Refused> {
  let checked = push
    .end_pipelined(lender)
    .await
    .ok_or_else(|| died(NOT_SERVED))?
    .map_err(|failed| refused(failed, name))?;
  if checked {
    Ok(true)
  } else {
    Err(died(HUNG_UP))
  }
}

/// `message` as git's `die` writes it, with its status.
fn died(message: &str) -> Refused {
  Refused {
    stderr: format!("fatal: {message}\n").into_bytes(),
    exit_status: GIT_DIE_STATUS,
  }
}

/// The driver's refusal `failed` of the push to repository `name`, in the words the module doc gives each
/// (`crate::git_push::words`, which the HTTP site writes too).
fn refused(failed: PushFailed, name: &str) -> Refused {
  died(&words::failed(&failed, name))
}
