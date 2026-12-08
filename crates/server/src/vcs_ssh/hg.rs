//! Mercurial's `hg -R <path> serve --stdio` behind the SSH edge (A-679; §4.17.3 "The wire surface" and piece 4; §4.17.2
//! "Transports" item 2): A-650 part 2's one entry point, `slates_hg::serve::stdio`'s [`Stdio`], driven over an SSH
//! session's standard input and output, the repository's store lent a step at a time by the lender the HTTP site reads
//! its stores from ([`HgStores`]), so both edges reach a Mercurial store one way, as git's two reach theirs through one
//! `StoreLender` (`super::git`).
//!
//! **The session** is 7.2's `_runsshserver` \[C: Mercurial 7.2 `wireprotoserver.py`\]: the client speaks first (7.2's
//! handshake is `hello`, then `between` with the null pair), each request is served once it is whole and the last
//! answer has gone to the channel, an error's words go on standard error before its empty line on standard output, and
//! the session ends at an empty line, at a request it cannot read, or at the end of the client's input once the whole
//! requests before it are served (if an incomplete request remains unconsumed when client input ends, an out-of-band
//! SSH error refusal is emitted before exiting rather than silent empty output). It then exits 0 whatever it answered
//! (`EXIT_STATUS`), as `hg serve --stdio` does, but where an answer was refused past its stream's start
//! (`Stdio::exit_status`, A-745).
//! The input a step consumed is given back to the channel's window. Bytes that arrive after the session ended, which it
//! drops as an exited process reads none, are given back at the next step, so the window is never left short.
//!
//! **Hidden changesets.** A client asking for them (`--hidden`, the fifth word 7.2's dispatch allows a `serve --stdio`)
//! is answered as 7.2 answers a user its `experimental.server.allow-hidden-access` does not name: the warning `ignoring
//! request to access hidden changeset by unauthorized user: <user>` on standard error, then the served view as for any
//! client \[C: 7.2 `commands.py` `serve`; recorded from stock 7.2 on 2026-11-19\]. No read right grants hidden access
//! (§4.17.3 "Access": "an administrator's mode"), so none is granted here. 7.2 names the account it runs as; here the
//! principal's record is named, as `acl`'s words name it (A-657 part 4), until §4.13's Mercurial identity names the
//! principal.
//!
//! **Bounds.** Each request is admitted the edge's room, as each of upload-pack's is: the served view is made within
//! it and the session's step is handed what is left, as the HTTP site's answers are. The input held is at most the
//! channel's window, derived from the same room as the edge derives it (`super::channel_window`), so the session's own
//! bound is the channel's and its refusal of input past it is met only where a caller's room and window disagree. One
//! answer is held at most: the channel takes it before the next request is served.
//!
//! **Pushes** (A-696; 7.2's `wireprotov1server.unbundle` over `sshv1protocolhandler` \[C\]). The session reads an
//! `unbundle`, judges its `heads` argument against the served view, asks for the bundle and takes its chunks as they
//! arrive, a chunk a step with no view made for it ([`Stdio::step_push`]). Once the bundle is whole the push is handed
//! to the lender ([`HgStores::push`]), the driver the HTTP site's pushes go through too (A-680 part 2b:
//! `crate::repository::hg_push::unbundle`, on the repository's owner shard the connection moved to), by the principal
//! the client's key proved, within what is left of the request's room once the bundle is held; what the push came to
//! is framed as 7.2 frames it over SSH ([`Stdio::pushed`]). The site lets a principal start `serve --stdio` holding
//! any right on the repository (its step 2); a push's names are judged by the repository's policy in the driver, as
//! over HTTP, so a principal who may only read is refused there in hgweb's words.
//!
//! **The store.** A repository whose store the lender does not hold is not served (the site's step 3). A step whose
//! store went away mid-session, or whose view cannot be made, ends the session in the same words, with `abort`'s
//! status. In the daemon the lender is the HTTP site's, `crate::vcs_store::hg_view::ServedViews` (A-680 part 2a): the
//! served view over the repository's store on its owner shard, made afresh for each step.
//!
//! **Tests** (`tests/hg.rs`, a child of the edge's tests, so that a session also runs over the real edge with their
//! client): the probe stock `hg serve --stdio` 7.2 answered (`crates/hg/fixtures/serve`), after 7.2's handshake,
//! answered byte for byte at every cut down to a byte and over the edge; the hidden warning; a store going away; the
//! window's bookkeeping; the services' start; the site's refusals in 7.2's recorded words; a push handed to the lender
//! as the client sent it, by the key's principal; and stock 7.2's push over SSH (`crates/hg/fixtures/wire`'s
//! `ssh-push`) replayed against a daemon's shard through the daemon's lender, every answer after the handshake 7.2's
//! byte for byte.
//!
//! **Owed** (GAPS): each answer made within the shard's step budget; a `getbundle` is one step today, as over HTTP.

use slates_db::catalog::{Principal, RepositoryId};
use slates_hg::Admission;
use slates_hg::serve::stdio::{PastWindow, Progress, Push, Stdio};

use super::channel_window;
use super::site::{self, ClientGone, Command, HG_ABORT_STATUS, Next, Refused, Service, Stepped};
use crate::vcs_http::hg::HgStores;

/// Format: 7.2's warning to a client that asks for hidden changesets its server's configuration does not let it see
/// (`commands.py` `serve`, 7.2), before the user it names and a line end.
const HIDDEN_REFUSED: &[u8] = b"ignoring request to access hidden changeset by unauthorized user: ";

/// Format: out-of-band SSH refusal message when client input ends mid-request (for example a `known` command missing
/// its `* <count>` varargs line or a truncated push bundle), framed via `slates_hg::ssh::respond_error`.
const INCOMPLETE_REQUEST: &[u8] = b"unreadable request: incomplete request before end of input";

/// One `hg serve --stdio` session over SSH (the module doc).
pub(crate) struct HgCommand<S: HgStores> {
  /// Where the store is lent.
  stores: S,
  /// A streamed `getbundle` answer's hold on the generation it began on (A-745 rule 4).
  generation: Option<S::Hold>,
  /// The repository.
  repository: RepositoryId,
  /// Who the session's pushes are by: the principal the client's key proved.
  principal: Principal,
  /// The room each request is admitted.
  room: u64,
  /// The session.
  stdio: Stdio,
  /// 7.2's warning to a client asking for hidden changesets, not yet taken by the channel: sent before anything else.
  warning: Vec<u8>,
  /// Bytes currently buffered inside [`Self::stdio`] that have not yet been consumed by a completed step.
  pending_bytes: usize,
  /// Whether the client closed standard input; applied once all complete buffered requests are drained.
  eof_pending: bool,
  /// Out-of-band stderr refusal emitted on an incomplete request at EOF, drained before exiting.
  refusal_stderr: Vec<u8>,
  /// Out-of-band stdout empty-line marker paired with [`Self::refusal_stderr`].
  refusal_stdout: Vec<u8>,
  /// Input that arrived after the session ended, which it dropped: given back to the window at the next step.
  dropped: usize,
  /// A streamed answer's measured step cost, across its turns (A-783's paced turn).
  costs: crate::vcs_store::TurnCosts,
}

impl<S: HgStores> HgCommand<S> {
  /// A session by `principal` over the store of `repository` that `stores` lends, each request admitted `room` bytes and
  /// the input held within the channel's window over that room; `hidden` when the client asked for hidden changesets.
  pub(crate) fn new(
    stores: S,
    (repository, principal): (RepositoryId, Principal),
    room: u64,
    hidden: bool,
  ) -> Self {
    let window = usize::try_from(channel_window(room)).unwrap_or(usize::MAX);
    let warning = if hidden {
      hidden_refused(&principal)
    } else {
      Vec::new()
    };
    Self {
      stores,
      generation: None,
      repository,
      principal,
      room,
      stdio: Stdio::new(window),
      warning,
      pending_bytes: 0,
      eof_pending: false,
      refusal_stderr: Vec::new(),
      refusal_stdout: Vec::new(),
      dropped: 0,
      costs: crate::vcs_store::TurnCosts::ZERO,
    }
  }

  /// Whether an EOF-triggered out-of-band refusal is still waiting to be drained to the channel.
  fn has_refusal(&self) -> bool {
    !self.refusal_stderr.is_empty() || !self.refusal_stdout.is_empty()
  }

  /// Whether a deferred client EOF can now be applied to [`Self::stdio`] without interrupting a reply or stream.
  fn can_finish_at_eof(&self, progress: &Progress) -> bool {
    matches!(progress, Progress::Waiting)
      && self.eof_pending
      && !self.stdio.ended()
      && self.stdio.stdout().is_empty()
      && self.stdio.stderr().is_empty()
      && !self.stdio.streaming()
  }

  /// Advances [`Self::stdio`] by one step and lands any push bundle that step completed.
  async fn advance_stdio(&mut self) -> Result<Progress, Refused> {
    if let Some(push_room) = self.stores.push_room(self.repository) {
      self.stdio.admit_pushes(push_room);
    }
    let progress = if self.stdio.taking_push() {
      self.stdio.step_push()
    } else if let (true, Some(generation)) = (self.stdio.streaming(), self.generation.as_ref()) {
      match streamed_turn(
        &mut self.stores,
        (generation, self.repository, self.room),
        &mut self.stdio,
        &mut self.costs,
      )
      .await
      {
        Ok(progress) => progress,
        Err(refused) => {
          self.generation = None;
          return Err(refused);
        }
      }
    } else {
      answered_step(
        &mut self.stores,
        (self.repository, self.room),
        &mut self.stdio,
        &mut self.generation,
      )?
    };
    if !self.stdio.streaming() {
      self.generation = None;
    }
    if let Some(push) = self.stdio.take_push() {
      land(
        &mut self.stores,
        (self.repository, &self.principal),
        push,
        &mut self.stdio,
      )
      .await?;
    }
    Ok(progress)
  }

  /// Applies a deferred EOF once `stdio` is waiting with no buffered reply, emitting a typed SSH out-of-band refusal
  /// if unconsumed request bytes or an unfinished push remained before EOF.
  fn finish_at_eof(&mut self) -> Result<usize, Refused> {
    self.eof_pending = false;
    let incomplete = self.pending_bytes > 0 || self.stdio.taking_push();
    self.stdio.eof();
    let final_progress = if self.stdio.taking_push() {
      self.stdio.step_push()
    } else {
      answered_step(
        &mut self.stores,
        (self.repository, self.room),
        &mut self.stdio,
        &mut self.generation,
      )?
    };
    let consumed = consumed_of(&final_progress);
    self.pending_bytes = self.pending_bytes.saturating_sub(consumed);
    if incomplete && self.stdio.stdout().is_empty() && self.stdio.stderr().is_empty() {
      slates_hg::ssh::respond_error(
        INCOMPLETE_REQUEST,
        &mut self.refusal_stdout,
        &mut self.refusal_stderr,
      );
    }
    Ok(consumed)
  }
}

/// The input bytes consumed by a single [`Progress`] transition.
fn consumed_of(progress: &Progress) -> usize {
  match progress {
    Progress::Stepped { consumed, .. } | Progress::Took { consumed, .. } => *consumed,
    Progress::Streamed { .. } | Progress::Waiting => 0,
  }
}

/// Lands `push` on `repository` by `principal` through `stores` (the module doc's pushes) and frames what it came to;
/// refused with the not-served words where the lender no longer lends the store or no view of it could be made.
async fn land<S: HgStores>(
  stores: &mut S,
  (repository, principal): (RepositoryId, &Principal),
  push: Push,
  stdio: &mut Stdio,
) -> Result<(), Refused> {
  let mut left = push.admission;
  let outcome = stores
    .push(
      repository,
      (principal, &push.heads, &push.bundle),
      &mut left,
    )
    .await
    .ok_or_else(unheld)?;
  stdio.pushed(&outcome, &mut left);
  Ok(())
}

/// 7.2's warning to `principal`, who asked for hidden changesets (the module doc).
fn hidden_refused(principal: &Principal) -> Vec<u8> {
  let mut words = HIDDEN_REFUSED.to_vec();
  words.extend_from_slice(format!("{principal:?}").as_bytes());
  words.push(b'\n');
  words
}

/// A request's step: its answer admitted the room a fetch's turn is (A-745 rule 2), as over HTTP
/// (a `lookup` reads each head's manifest for its `.hgtags`, past the edge's room in hg's own
/// history; the input stays bounded by the channel's window). Commands that can start a `stream2`
/// or `stream_out` stream (`getbundle`, `stream_out`) pre-hold the generation within `answer_room`
/// before `stdio.step` so `stream2` `[c]` capture claims attach directly to the held generation
/// (and drop it immediately if the command does not stream). All other steps run through
/// `stores.lend` so `index_upkeep::looked_up` runs without forking `HgIndex`, holding a generation
/// within `answer_room` afterward only if a non-streamable command (such as tag `lookup` or
/// `batch`) enters streaming mode.
fn answered_step<S: HgStores>(
  stores: &mut S,
  (repository, room): (RepositoryId, u64),
  stdio: &mut Stdio,
  generation: &mut Option<S::Hold>,
) -> Result<Progress, Refused> {
  // A-740: a shard stuck in a step names it.
  let _doing = slates_rt::futures::doing("vcs_ssh::hg::answered_step");
  let began = thread_cpu_ns();
  let answer_room = stores
    .fetch_turn(repository)
    .map_or(room, |(turn_room, _)| turn_room);
  let mut admission = Admission::new(answer_room);
  let progress = if stdio.next_command_is_streamable() {
    let held = stores.hold(repository, &mut admission).ok_or_else(unheld)?;
    let progress = stores
      .lend_held(&held, &mut admission, |store, left| {
        stdio.step(store, left.left())
      })
      .ok_or_else(unheld)?;
    if stdio.streaming() {
      *generation = Some(held);
    }
    progress
  } else {
    let progress = stores
      .lend(repository, &mut admission, |store, left| {
        stdio.step(store, left.left())
      })
      .ok_or_else(unheld)?;
    if stdio.streaming() {
      let mut held_room = Admission::new(answer_room);
      *generation = Some(stores.hold(repository, &mut held_room).ok_or_else(unheld)?);
    }
    progress
  };
  step_ran(began);
  Ok(progress)
}

/// Counter: the most thread CPU one step of a Mercurial SSH session's serving took on its shard, kept as a maximum (an
/// answered step, or a stream's turn past its store asks): what a poll of the session holds the shard for, by the CPU so
/// that a loaded machine's preemption is not counted (main's watchdog A/B at a95b34dfa: a clone's session held its shard
/// 1,023 ms at load 54). Format: a counter name in the status report.
pub(crate) const STEP_MOST_CPU_NS: &str = "vcs_store.hg_ssh_step_most_cpu_ns";
/// Counter: those serving steps. Format: a counter name in the status report.
pub(crate) const STEPS: &str = "vcs_store.hg_ssh_steps";

/// The calling thread's CPU time, nanoseconds (`slates_rt::registry::calling_thread_cpu`); none where the platform reads
/// none.
#[cfg(not(windows))]
pub(crate) fn thread_cpu_ns() -> Option<u64> {
  slates_rt::registry::calling_thread_cpu().map(|reading| reading.spent_ns)
}

/// [`thread_cpu_ns`] on Windows: the thread's cycles at the rate measured once a process (`slates_machine::own_cpu`, as
/// `daemon::shard_thread_cpu_ns` reads it). The thread time Windows keeps (`GetThreadTimes`) is charged a scheduler tick
/// at a time, about 15.6 ms, so a serving step of under a millisecond read none: on CI's windows-11-arm (diag run
/// 45986066740) a clone's 6 serving steps and 13 polls all read 0 ns, and its step counter recorded nothing.
#[cfg(windows)]
pub(crate) fn thread_cpu_ns() -> Option<u64> {
  slates_machine::own_cpu::own_cpu_ns()
}

/// A serving step that began at thread CPU `began` ended: counted ([`STEPS`]), and its CPU ([`STEP_MOST_CPU_NS`]) where
/// the thread's CPU can be read.
fn step_ran(began: Option<u64>) {
  let ran = began
    .zip(thread_cpu_ns())
    .map(|(began, ended)| ended.saturating_sub(began));
  let _ = crate::state::with_state(|state| {
    state.count(STEPS, 1);
    if let Some(ran) = ran {
      state.count_max(STEP_MOST_CPU_NS, ran);
    }
  });
}

/// A stream's turn (A-745, §4.17.1 "A fetch's answer"): what its next step asks of the node's changeset store answered
/// first; then a `getbundle`'s answer made a turn at a time, the view lent for the turn, each slice within the shard's
/// room, the turn paced (A-783, [`crate::vcs_store::paced_turn`]) and ending once a room's worth waits to be
/// sent or the store is asked.
async fn streamed_turn<S: HgStores>(
  stores: &mut S,
  (generation, repository, room): (&S::Hold, RepositoryId, u64),
  stdio: &mut Stdio,
  costs: &mut crate::vcs_store::TurnCosts,
) -> Result<Progress, Refused> {
  // A-740: a shard stuck in a turn names it.
  let _doing = slates_rt::futures::doing("vcs_ssh::hg::streamed_turn");
  let (turn_room, quantum) = stores.fetch_turn(repository).unwrap_or((room, 0));
  let started = slates_rt::futures::now_ns();
  let before_total = stdio.stdout().len();
  loop {
    if let Some(wants) = stdio.store_wants()
      && !stores
        .answer_wants((generation, repository, room), wants)
        .await
    {
      return Err(unheld());
    }
    let began = thread_cpu_ns();
    let mut admission = Admission::new(turn_room);
    let start = slates_rt::futures::now_ns();
    let bound = usize::try_from(turn_room).unwrap_or(usize::MAX);
    let mut paced = crate::vcs_store::paced_turn(quantum, start);
    let before = stdio.stdout().len();
    let turned = stores
      .lend_held(generation, &mut admission, |store, _| {
        loop {
          if !paced.more(crate::vcs_store::ANSWER_STEP, costs) {
            break Progress::Streamed { more: true };
          }
          match stdio.stream(store, turn_room) {
            Progress::Streamed { more: true }
              if stdio.stdout().len() < bound && stdio.store_wants().is_none() => {}
            other => break other,
          }
        }
      })
      .ok_or_else(unheld)?;
    paced.close(slates_rt::futures::now_ns(), costs);
    step_ran(began);
    crate::vcs_store::hg_view::turn_taken();
    crate::vcs_store::hg_view::stage_tallied(stdio.take_stream_tally());
    // A-724 piece 3d: what the turn wrote, learned as the fetch's demand once its answer ends.
    stores.wrote(
      generation,
      u64::try_from(stdio.stdout().len().saturating_sub(before)).unwrap_or(u64::MAX),
    );
    let elapsed = slates_rt::futures::now_ns().saturating_sub(started);
    if !matches!(turned, Progress::Streamed { more: true })
      || stdio.stdout().len() > before_total
      || stdio.store_wants().is_none()
      || (quantum > 0 && elapsed >= quantum)
    {
      return Ok(turned);
    }
  }
}

/// The words a session ends with when its store is no longer held here: the site's not-served words (its step 3).
fn unheld() -> Refused {
  site::not_served(Service::Mercurial { hidden: false })
}

/// The session's refusal of input past its window, in Mercurial's form: met only where a caller's room and window
/// disagree (the module doc's bounds).
fn past_window(past: PastWindow) -> Refused {
  Refused {
    stderr: format!(
      "abort: the session's input passed its window: {} of {} bytes\n",
      past.held, past.capacity
    )
    .into_bytes(),
    exit_status: HG_ABORT_STATUS,
  }
}

impl<S: HgStores> Command for HgCommand<S> {
  fn input(&mut self, run: &[u8]) -> Result<(), Refused> {
    if self.stdio.ended() {
      self.dropped = self.dropped.saturating_add(run.len());
      return Ok(());
    }
    self.stdio.receive(run).map_err(past_window)?;
    self.pending_bytes = self.pending_bytes.saturating_add(run.len());
    Ok(())
  }

  fn input_end(&mut self) {
    self.eof_pending = true;
  }

  async fn step(&mut self, _gone: ClientGone<'_>) -> Result<Stepped, Refused> {
    let progress = self.advance_stdio().await?;
    let mut consumed = consumed_of(&progress);
    self.pending_bytes = self.pending_bytes.saturating_sub(consumed);
    if self.can_finish_at_eof(&progress) {
      consumed = consumed.saturating_add(self.finish_at_eof()?);
    }
    let next = if self.stdio.finished() && self.warning.is_empty() {
      Next::Exited(self.stdio.exit_status())
    } else if matches!(progress, Progress::Waiting) && !self.stdio.finished() {
      Next::Input
    } else {
      Next::More
    };
    Ok(Stepped {
      consumed: consumed.saturating_add(std::mem::take(&mut self.dropped)),
      next,
    })
  }

  fn output(&self) -> (&[u8], &[u8]) {
    if !self.warning.is_empty() {
      (&self.warning, &[])
    } else if self.has_refusal() {
      (&self.refusal_stderr, &self.refusal_stdout)
    } else {
      (self.stdio.stderr(), self.stdio.stdout())
    }
  }

  fn sent(&mut self, stderr: usize, stdout: usize) {
    if !self.warning.is_empty() {
      self.warning.drain(..stderr.min(self.warning.len()));
    } else if self.has_refusal() {
      self
        .refusal_stderr
        .drain(..stderr.min(self.refusal_stderr.len()));
      self
        .refusal_stdout
        .drain(..stdout.min(self.refusal_stdout.len()));
    } else {
      self.stdio.sent_stderr(stderr);
      self.stdio.sent_stdout(stdout);
    }
  }
}

#[cfg(test)]
mod stream_dedup_tests {
  use super::HgCommand;
  use super::site::{ClientGone, Command as _, Next};
  use crate::repository::svn_commit::tests::on;
  use crate::vcs_store::hg_view::{
    STREAM_CACHE_HITS, ServedViews,
    cache_memo_tests::{push_many_bookmarks, repo_with_commits},
    decode_bundle2_parts, held_forks_count, stream_cache_memo_snapshot,
  };

  /// Formats an SSH wire `getbundle` `stream2` command frame.
  fn ssh_stream2_command() -> Vec<u8> {
    let mut cmd = b"getbundle\n* 3\n".to_vec();
    for (key, value) in [
      (
        b"bundlecaps".as_slice(),
        b"HG20,bundle2=HG20%0Abookmarks%0Astream%3Dv2%0A".as_slice(),
      ),
      (b"cg".as_slice(), b"0".as_slice()),
      (b"stream".as_slice(), b"1".as_slice()),
    ] {
      cmd.extend_from_slice(key);
      cmd.extend_from_slice(format!(" {}\n", value.len()).as_bytes());
      cmd.extend_from_slice(value);
    }
    cmd
  }

  /// Takes all buffered stdout from `command`, asserting empty stderr.
  fn take_stdout(command: &mut HgCommand<ServedViews>, out: &mut Vec<u8>) {
    let (err, stdout) = command.output();
    assert!(
      err.is_empty(),
      "unexpected SSH stderr: {:?}",
      String::from_utf8_lossy(err)
    );
    let (err_len, out_len) = (err.len(), stdout.len());
    out.extend_from_slice(stdout);
    command.sent(err_len, out_len);
  }

  /// Drains one real SSH [`HgCommand`] session until `Next::Exited` or `Next::Input`.
  async fn drain_ssh_command(command: &mut HgCommand<ServedViews>) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
      take_stdout(command, &mut out);
      let stepped = command.step(ClientGone::never()).await.expect("ssh step");
      take_stdout(command, &mut out);
      if matches!(stepped.next, Next::Input | Next::Exited(_)) {
        return out;
      }
    }
  }

  /// R2 Blocker #2 SSH edge test: drives 4 concurrent cold `stream2` clones through the REAL
  /// `vcs_ssh::hg::HgCommand` (`Command::input` -> `Command::step` -> streamed turns) lifecycle
  /// on `ServedViews`, plus non-streamed (`heads`) commands. Expect: exactly 1 capture claim
  /// granted, `in_flight` stays active across concurrent SSH streams, exactly 1 completed save
  /// with byte-identical responses, a 5th SSH clone hits `STREAM_CACHE_HITS`, and zero `hg_forks`
  /// remain held on completion or non-streamed commands.
  #[test]
  fn hg_ssh_edge_deduplicates_concurrent_cold_stream2_captures_and_releases_non_streamed_holds() {
    crate::test_store::run_on_stored_shard(|| async move {
      let (owner, id) = repo_with_commits("hg-ssh-dedup", 64).await;

      // Non-streamed SSH command must leave zero held generations/forks.
      let mut heads_cmd = HgCommand::new(ServedViews, (id, owner.clone()), 1 << 20, false);
      heads_cmd.input(b"heads\n").expect("input heads");
      assert!(!drain_ssh_command(&mut heads_cmd).await.is_empty());
      assert_eq!(on(|state| held_forks_count(state, id)), 0);

      // Start 4 concurrent cold SSH `stream2` clones through the real `HgCommand::step` path.
      let stream_cmd = ssh_stream2_command();
      {
        let mut aborted = HgCommand::new(ServedViews, (id, owner.clone()), 1 << 20, false);
        aborted.input(&stream_cmd).expect("input abort stream2");
        let _ = aborted
          .step(ClientGone::never())
          .await
          .expect("begin abort stream2");
        assert_eq!(stream_cache_memo_snapshot().2, 1);
        assert_eq!(on(|state| held_forks_count(state, id)), 1);
      }
      assert_eq!(stream_cache_memo_snapshot().2, 0);
      assert_eq!(stream_cache_memo_snapshot().3, 0);
      assert_eq!(on(|state| held_forks_count(state, id)), 0);

      let (claims_before, saves_before, _, _) = stream_cache_memo_snapshot();
      let mut commands = Vec::with_capacity(4);
      for _ in 0..4 {
        let mut cmd = HgCommand::new(ServedViews, (id, owner.clone()), 1 << 20, false);
        cmd.input(&stream_cmd).expect("input stream2");
        let _ = cmd.step(ClientGone::never()).await.expect("begin stream2");
        commands.push(cmd);
      }
      let (claims_mid, saves_mid, in_flight_len, in_flight_bytes) = stream_cache_memo_snapshot();
      assert_eq!(
        claims_mid.saturating_sub(claims_before),
        1,
        "4 concurrent cold SSH stream2 clones must grant exactly 1 capture claim"
      );
      assert_eq!(saves_mid, saves_before);
      assert_eq!(
        in_flight_len, 1,
        "in_flight claim must stay active across concurrent SSH streams"
      );
      assert!(in_flight_bytes > 0);

      let mut replies = Vec::with_capacity(4);
      for cmd in &mut commands {
        replies.push(drain_ssh_command(cmd).await);
      }
      let expected_parts = decode_bundle2_parts(&replies[0]);
      for reply in &replies[1..] {
        assert_eq!(
          decode_bundle2_parts(reply),
          expected_parts,
          "concurrent SSH stream2 payloads must match byte-for-byte"
        );
      }
      let (claims_after, saves_after, in_flight_end, in_flight_bytes_end) =
        stream_cache_memo_snapshot();
      assert_eq!(claims_after.saturating_sub(claims_before), 1);
      assert_eq!(
        saves_after.saturating_sub(saves_before),
        1,
        "4 concurrent cold SSH stream2 clones must save exactly once"
      );
      assert_eq!((in_flight_end, in_flight_bytes_end), (0, 0));
      assert_eq!(on(|state| held_forks_count(state, id)), 0);

      // A 5th SSH stream2 clone must hit STREAM_CACHE_MEMO directly with byte-identical output.
      let hits_before = on(|state| state.refusals.get(STREAM_CACHE_HITS).copied().unwrap_or(0));
      let mut warm_cmd = HgCommand::new(ServedViews, (id, owner), 1 << 20, false);
      warm_cmd.input(&stream_cmd).expect("input warm stream2");
      let warm_out = drain_ssh_command(&mut warm_cmd).await;
      assert_eq!(decode_bundle2_parts(&warm_out), expected_parts);
      let hits_after = on(|state| state.refusals.get(STREAM_CACHE_HITS).copied().unwrap_or(0));
      assert_eq!(
        hits_after,
        hits_before.saturating_add(1),
        "warm SSH stream2 clone must hit STREAM_CACHE_MEMO"
      );
      assert_eq!(on(|state| held_forks_count(state, id)), 0);
    });
  }

  /// R3 P2 #2 regression test: non-streaming SSH commands (`hello`, `capabilities`, `heads`,
  /// direct `lookup`, partial-packet `Waiting`, and EOF) must run through `stores.lend` (feeding
  /// `index_upkeep::looked_up` so uncompacted runs merge) with ZERO `HgIndex::fork`
  /// (`vcs.hg.fork_fences_copied` delta == 0).
  #[test]
  fn hg_ssh_non_streaming_commands_trigger_index_upkeep_and_zero_forks() {
    let commits = [
      ("a.txt", "c0", b"c0".as_slice(), None, "default"),
      ("b.txt", "c1", b"c1".as_slice(), Some(0), "default"),
      ("c.txt", "c2", b"c2".as_slice(), Some(1), "default"),
    ];
    let made = crate::repository::hg_push::tests::history_of(&commits);
    let bundles: Vec<Vec<u8>> = (0..commits.len())
      .map(|idx| crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[idx]))
      .collect();

    crate::test_store::run_on_stored_shard(move || async move {
      let owner = slates_db::catalog::Principal::Uid {
        host: slates_db::HostId(0),
        uid: 1234,
      };
      let id = crate::test_store::created(
        &owner,
        (
          "hg-ssh-upkeep",
          slates_ipc::protocol::VcsTool::Mercurial,
          slates_ipc::protocol::ObjectFormat::Sha1,
          "branch:default:0",
        ),
      )
      .await
      .0;
      let force = slates_hg::push::check::HeadsArgument::Force;
      let mut push_room = slates_hg::Admission::new(1 << 24);
      for bundle in &bundles {
        let pushed =
          crate::repository::hg_push::unbundle(id, (&owner, &force, bundle), &mut push_room).await;
        assert!(matches!(
          pushed,
          Some(slates_hg::push::Outcome::Accepted(_))
        ));
      }

      let fences_before = on(|state| {
        state
          .refusals
          .get(crate::vcs_store::hg_view::FORK_FENCES_COPIED)
          .copied()
          .unwrap_or(0)
      });
      let merged_before = on(|state| {
        state
          .refusals
          .get(crate::vcs_store::index_upkeep::MERGED)
          .copied()
          .unwrap_or(0)
      });

      let mut cmd = HgCommand::new(ServedViews, (id, owner), 1 << 20, false);
      cmd.input(b"hello\ncapabilities\n").expect("input");
      assert!(!drain_ssh_command(&mut cmd).await.is_empty());
      cmd.input(b"hea").expect("partial heads");
      assert!(drain_ssh_command(&mut cmd).await.is_empty());
      cmd.input(b"ds\nlookup\nkey 1\n0").expect("rest + lookup");
      assert!(!drain_ssh_command(&mut cmd).await.is_empty());
      cmd.input_end();
      let _ = drain_ssh_command(&mut cmd).await;

      for _ in 0..32 {
        slates_rt::futures::yield_now().await;
      }

      let fences_after = on(|state| {
        state
          .refusals
          .get(crate::vcs_store::hg_view::FORK_FENCES_COPIED)
          .copied()
          .unwrap_or(0)
      });
      let merged_after = on(|state| {
        state
          .refusals
          .get(crate::vcs_store::index_upkeep::MERGED)
          .copied()
          .unwrap_or(0)
      });
      assert_eq!(
        fences_after.saturating_sub(fences_before),
        0,
        "non-streaming SSH commands must perform zero HgIndex forks"
      );
      assert!(
        merged_after > merged_before,
        "non-streaming SSH commands must drive index_upkeep::looked_up (before={merged_before}, after={merged_after})"
      );
      assert_eq!(on(|state| held_forks_count(state, id)), 0);
    });
  }

  /// R3 P2 #1 regression test: when a repository's bookmark `Register` exceeds the SSH edge
  /// `room` while fitting `fetch_turn` (`answer_room`, A-745 rule 2), non-streaming commands
  /// (`hello`, `heads`, direct `lookup`), tag-streaming `lookup`, `getbundle` `stream2`, and
  /// pipelined `hello` + `getbundle` must all succeed with zero leaked `hg_forks`.
  #[test]
  fn hg_ssh_succeeds_when_register_exceeds_edge_room_but_fits_fetch_turn() {
    crate::test_store::run_on_stored_shard(|| async move {
      let (owner, id) = repo_with_commits("hg-ssh-manybm", 2).await;
      let tip = on(|state| {
        let mut room = slates_hg::Admission::new(1 << 20);
        crate::vcs_store::hg_view::lend_in(state, id, &mut room, |view, _| {
          slates_hg::serve::Repository::node(view, 1)
        })
      })
      .flatten()
      .expect("tip node");
      push_many_bookmarks(id, &owner, tip, 96).await;

      // Edge room (4 KiB) is strictly smaller than the 96-bookmark register (~16 KiB),
      // while fetch_turn is multi-MiB.
      let small_edge_room = 4096_u64;
      let mut cmd = HgCommand::new(ServedViews, (id, owner.clone()), small_edge_room, false);
      cmd.input(b"hello\nheads\nlookup\nkey 1\n0").expect("input");
      let out = drain_ssh_command(&mut cmd).await;
      assert!(!out.is_empty());
      assert_eq!(on(|state| held_forks_count(state, id)), 0);

      // Tag lookup (enters streaming mode after `lend` and holds with `answer_room`).
      let mut tag_cmd = HgCommand::new(ServedViews, (id, owner.clone()), small_edge_room, false);
      tag_cmd.input(b"lookup\nkey 10\nmissingtag").expect("tag");
      let tag_out = drain_ssh_command(&mut tag_cmd).await;
      assert!(!tag_out.is_empty());
      assert_eq!(on(|state| held_forks_count(state, id)), 0);

      // Pipelined non-streaming `hello` followed by streamable `getbundle` `stream2` in one buffer.
      let mut pipelined = b"hello\n".to_vec();
      pipelined.extend_from_slice(&ssh_stream2_command());
      let (_, saves_before, _, _) = stream_cache_memo_snapshot();
      let mut pipe_cmd = HgCommand::new(ServedViews, (id, owner), small_edge_room, false);
      pipe_cmd.input(&pipelined).expect("pipelined input");
      let pipe_out = drain_ssh_command(&mut pipe_cmd).await;
      assert!(!pipe_out.is_empty());
      let (_, saves_after, in_flight_len, _) = stream_cache_memo_snapshot();
      assert_eq!(
        saves_after,
        saves_before.saturating_add(1),
        "pipelined hello + stream2 must pre-hold generation and capture STREAM_CACHE_MEMO"
      );
      assert_eq!(in_flight_len, 0);
      assert_eq!(on(|state| held_forks_count(state, id)), 0);
    });
  }
}
