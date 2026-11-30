//! The process's own lines: a log line on standard error ([`log_line!`](crate::log_line)) and an output line on standard
//! output ([`out_line!`](crate::out_line)), each one write that cannot panic (CLAUDE.md §2, item 6).
//!
//! **Why not `eprintln!` and `println!`.** Both panic when their write is refused, and Rust ignores `SIGPIPE`, so a
//! write to a pipe whose reader has gone is refused `EPIPE`: `slates anchor 2>&1 >/dev/null | head -n 1` aborted the
//! anchor (exit 134) at its first line after `head` had its own, and its daemon, which writes into the same pipe, with
//! it. A daemon serving held mounts cannot end because nobody reads its log.
//!
//! **What a refusal does.** A refused log line is counted ([`log_lines_refused`]) and dropped: the process goes on, and
//! the daemon's status reports the count, as the anchor's own (`slates status`: `log_lines_refused`,
//! `anchor_log_lines_refused`). Lines refused while relaying a supervised daemon's stderr at the anchor's stderr queue
//! or sink are counted in the anchor's `LOG_LINES_REFUSED` (`anchor_log_lines_refused`), while the daemon's own
//! `log_lines_refused` counts lines refused inside the daemon itself. A refused output line is counted too
//! ([`out_lines_refused`]); the command whose output could not be delivered reports it as its failure at exit
//! (`crates/cli/src/main.rs`), since its caller did not get what it asked for. The workspace lint wall denies
//! `print_stdout` and `print_stderr` outside tests, so every line goes through here.
//!
//! The counters are statistics, read by status and at exit, so `Relaxed`.
//!
//! **A thread that must never wait on the log (A-305).** A daemon's shard threads are judged by its watchdog (A-228,
//! `slates_server::watchdog`): a shard that stands still for a window, never runnable, is wedged, and a daemon nobody
//! supervises ends its own process on that (A-232). A line written straight to standard error takes the lock every line
//! of the process takes and then waits for the write itself, so a shard behind another thread starved while it held that
//! lock, or behind a write the log's reader was slow to take, stood still a window and was ended: test binaries exited 4
//! at a daemon's start under load (merge_post_state, merge_load, nfs_hostile, nfs_mount, nfs_writeback, green_checkpoint,
//! fleet; 2026-11-17, loads 40 to 50), each with a line cut mid-write at the exit and the watchdog's own end line lost
//! behind the same lock. A daemon now owns a [`LogWriter`] and routes each of its shard threads to it ([`LogRoute`]): a
//! routed thread's line goes into the writer's bounded queue and the call returns at once, while the writer's own thread
//! waits on standard error for every routed thread. A full queue refuses the line, counted as any refused line is: a
//! daemon serving held mounts cannot be stopped by a log it cannot write. Every other thread writes as before, so the
//! CLI's lines keep their order with their output.
//!
//! **Atomic logical-line writes and non-blocking cross-process relay (A-944).** Calling `writeln!` directly on a locked
//! `Stderr` issues separate `write` calls per format fragment and for the trailing `\n`, so an anchor and its daemon
//! sharing a stderr pipe can interleave mid-line even on short records; and lines longer than POSIX `PIPE_BUF` (512 B
//! on macOS, 4096 B on Linux) can tear across processes even with a single `write`. Every log line is now formatted and
//! `\n`-terminated before locking standard error so the mutex wraps only a single `write_all` call (`write_owned_to`).
//! An anchor routes its supervision thread through a single bounded [`LogWriter`] ([`LogRoute::install_scoped`] /
//! [`RouteGuard`]) and pipes its supervised daemon's stderr into [`StderrRelay`], which frames lines through
//! `LineRelay` (bounded to `relay_capacity(QUEUE_BYTES)` = 49,152 bytes so `1/4` of `QUEUE_BYTES` = 16,384 bytes
//! remains reserved for direct routed [`log_line!`](crate::log_line) diagnostics while relays backpressure; splitting
//! overlong lines at UTF-8 char boundaries into self-contained `\n`-terminated chunks, terminating EOF tails with
//! `\n`, logging non-`EINTR` read errors once, and counting at most one queue refusal per logical line — while
//! sink-side OS `EPIPE` counts each queued chunk refused by stderr) and sends them over
//! [`LogRoute`] into the same `slates-log` thread. Wake registrations travel on a separate bounded control channel
//! (`MAX_WAKE_REGISTRATIONS` = `QUEUE_BYTES / POSIX_PIPE_BUF_BYTES` = 128) gated by an atomic slot counter so multiple
//! concurrent relays sharing one [`LogRoute`] all wake on queue room while zero uncharged messages can grow the line
//! queue under a stalled stderr consumer. While live, the relay waits event-driven on its wake channel so bursts on a
//! live stderr pipe lose zero child bytes; on stop (woken immediately by a close-on-exec stop pipe on Unix via `poll`,
//! and by the wakeup channel on all platforms), it reads at most `QUEUE_BYTES` from the pipe after stop is signaled,
//! waits up to `STOP_PROGRESS_WINDOW` (100 ms) per full-queue check and at most `STOP_DRAIN_BUDGET` (500 ms) in total
//! so a healthy live stderr consumer drains final crash bursts losslessly while a slow-but-live consumer cannot stall
//! teardown, and transitions to `RelayMode::Stalled` (non-blocking refusal into `anchor_log_lines_refused`) on zero
//! `written` progress or budget expiry so teardown never blocks indefinitely on a stalled stderr consumer, slow
//! consumer, or lingering grandchildren.

use std::cell::RefCell;
use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{
  Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError, TrySendError, channel, sync_channel,
};

/// Log lines this process could not write, over its life.
static LOG_LINES_REFUSED: AtomicU64 = AtomicU64::new(0);
/// Output lines this process could not write, over its life.
static OUT_LINES_REFUSED: AtomicU64 = AtomicU64::new(0);

/// Writes `line` and a newline to standard error, one locked write; a refused write is counted and dropped. On a thread
/// routed to a [`LogWriter`] ([`LogRoute::install`]) the line goes into the writer's queue instead, and the call never
/// waits on standard error.
pub fn log(line: fmt::Arguments<'_>) {
  // `try_with`: a line written while the thread's locals are torn down (a value's drop at the thread's end) finds the
  // route gone, and is written directly rather than panicking.
  let routed = ROUTE
    .try_with(|route| {
      route
        .try_borrow()
        .ok()
        .and_then(|route| route.as_ref().map(|route| route.send(line)))
    })
    .ok()
    .flatten();
  match routed {
    Some(true) => {}
    Some(false) => {
      LOG_LINES_REFUSED.fetch_add(1, Ordering::Relaxed);
    }
    None => write_line(line),
  }
}

/// Formats `line` into one contiguous buffer before locking standard error, counting a refusal if
/// formatting fails, and passes it to `deliver`.
fn write_formatted(line: fmt::Arguments<'_>, deliver: impl FnOnce(String)) {
  let mut buffer = String::new();
  if fmt::write(&mut buffer, line).is_err() {
    LOG_LINES_REFUSED.fetch_add(1, Ordering::Relaxed);
    return;
  }
  deliver(buffer);
}

/// Writes `bytes` to `sink` in one `write_all` call, counting one refusal on error and returning
/// whether the write succeeded.
fn write_or_refuse(sink: &mut impl Write, bytes: &[u8]) -> bool {
  if sink.write_all(bytes).is_err() {
    LOG_LINES_REFUSED.fetch_add(1, Ordering::Relaxed);
    return false;
  }
  true
}

/// Writes one already-framed log record `bytes` to `sink` in one `write_all` call, counting a
/// refusal on error.
fn write_bytes_to(sink: &mut impl Write, bytes: &[u8]) {
  let _ = write_or_refuse(sink, bytes);
}

/// Writes one already `\n`-terminated log record to standard error in one locked `write_all` call,
/// counting a refusal on error. The mutex wraps only `write_all` (A-944).
fn write_bytes_stderr(bytes: Vec<u8>) {
  let mut stderr = std::io::stderr().lock();
  write_bytes_to(&mut stderr, &bytes);
}

/// Appends a trailing newline before acquiring `sink` so any underlying stream lock wraps only the
/// single `write_all` call (A-944).
fn write_owned_to<W: Write>(acquire: impl FnOnce() -> W, mut line: String) {
  line.push('\n');
  let mut sink = acquire();
  write_bytes_to(&mut sink, line.as_bytes());
}

/// Appends a trailing newline before locking standard error so the mutex wraps only `write_all`.
fn write_owned(line: String) {
  write_owned_to(|| std::io::stderr().lock(), line);
}

/// Writes `line` and a newline to standard error in one locked `write_all` call, counting a refusal.
fn write_line(line: fmt::Arguments<'_>) {
  write_formatted(line, write_owned);
}

/// Format: the fewest bytes a newline-terminated line can hold: one payload byte and its trailing `\n`.
const MIN_LINE_BYTES: usize = 2;
/// Format: UTF-8 continuation-byte bitmask (`10xxxxxx`, RFC 3629 §3).
const UTF8_CONT_MASK: u8 = 0xC0;
/// Format: UTF-8 continuation-byte tag (`10xxxxxx`, RFC 3629 §3).
const UTF8_CONT_TAG: u8 = 0x80;
/// Format: UTF-8 multi-byte leading-byte tag (`11xxxxxx`, RFC 3629 §3).
const UTF8_LEAD_TAG: u8 = 0xC0;
/// Format: maximum bytes to back up to reach the lead byte of a 4-byte UTF-8 sequence (RFC 3629 §3).
const UTF8_MAX_BACKUP: usize = 3;
/// Shape: single-slot wakeup channel coalescing queue-space and stop notifications without
/// unbounded buffering.
const RELAY_WAKE_SLOTS: usize = 1;
/// Format: minimum POSIX atomic pipe write guarantee (`_POSIX_PIPE_BUF`, IEEE Std 1003.1).
const POSIX_PIPE_BUF_BYTES: usize = 512;
/// Derived: maximum concurrent or pending relay wake registrations (`QUEUE_BYTES /
/// POSIX_PIPE_BUF_BYTES` = 128), bounding memory under a stalled stderr consumer across repeated
/// restarts (AGENTS.md §2 item 8) while supporting many concurrent relays sharing one [`LogRoute`].
const MAX_WAKE_REGISTRATIONS: usize = QUEUE_BYTES / POSIX_PIPE_BUF_BYTES;
/// Derived: fraction of a [`LogWriter`]'s queue capacity reserved exclusively for direct routed
/// [`log_line!`] diagnostics while stderr relays backpressure (`1 / 4` of [`QUEUE_BYTES`] =
/// 16,384 bytes = one macOS XNU `PIPE_SIZE`, leaving 48 KiB for daemon stderr bursts; A-944).
const ANCHOR_RESERVE_DIVISOR: usize = 4;
/// Derived: one anchor heartbeat cadence (§4.14 `daemon.alive`, 100 ms = 1/10 of
/// `LIVENESS_BUDGET_NS`); during post-stop draining a live stderr consumer advances `written`
/// within one heartbeat, whereas a stalled pipe makes zero progress and stops waiting (A-944).
const STOP_PROGRESS_WINDOW: std::time::Duration = std::time::Duration::from_millis(100);
/// Derived: half an anchor liveness budget (§4.14 `daemon.alive`, 5 × `STOP_PROGRESS_WINDOW` = 500 ms = `LIVENESS_BUDGET_NS / 2`),
/// bounding total post-stop draining even under a slow-but-live stderr consumer while leaving the second half of the
/// liveness budget for restart work and allowing healthy live consumers to drain the full pipe losslessly (A-944).
const STOP_DRAIN_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);

/// Queue bytes available to stderr relays; the remaining `capacity / ANCHOR_RESERVE_DIVISOR` bytes
/// stay reserved for direct routed [`log_line!`] calls so a flooding daemon cannot starve anchor
/// diagnostics on a healthy stderr consumer (A-944).
fn relay_capacity(capacity: usize) -> usize {
  capacity.saturating_sub(capacity / ANCHOR_RESERVE_DIVISOR)
}

/// Byte at logical index `pos` in the concatenation `prefix ++ rest`.
fn combined_byte(prefix: &[u8], rest: &[u8], pos: usize) -> Option<u8> {
  if pos < prefix.len() {
    prefix.get(pos).copied()
  } else {
    rest.get(pos.saturating_sub(prefix.len())).copied()
  }
}

/// Classification of one backward UTF-8 boundary probe step.
enum Utf8Step {
  /// Found a multi-byte UTF-8 lead byte at this `>= 1` offset.
  Lead(usize),
  /// Saw a continuation byte; keep scanning backward.
  Continue,
  /// Hit offset 0, out of bounds, or a non-continuation/non-lead byte; keep the original split.
  Stop,
}

fn classify_utf8_backup(prefix: &[u8], rest: &[u8], split: usize, back: usize) -> Utf8Step {
  let Some(candidate) = split.checked_sub(back).filter(|pos| *pos > 0) else {
    return Utf8Step::Stop;
  };
  let Some(byte) = combined_byte(prefix, rest, candidate) else {
    return Utf8Step::Stop;
  };
  if (byte & UTF8_CONT_MASK) == UTF8_LEAD_TAG {
    Utf8Step::Lead(candidate)
  } else if (byte & UTF8_CONT_MASK) == UTF8_CONT_TAG {
    Utf8Step::Continue
  } else {
    Utf8Step::Stop
  }
}

/// Adjusts a split offset `split` in `prefix ++ rest` backward by at most [`UTF8_MAX_BACKUP`]
/// bytes when it lands on a UTF-8 continuation byte so valid multi-byte code points are not cut
/// across emitted lines, while requiring `>= 1` byte in the prefix for guaranteed forward progress
/// on arbitrary binary input and `MIN_LINE_BYTES` capacities.
fn utf8_split_offset(prefix: &[u8], rest: &[u8], split: usize) -> usize {
  let Some(next) = combined_byte(prefix, rest, split) else {
    return split;
  };
  if (next & UTF8_CONT_MASK) != UTF8_CONT_TAG {
    return split;
  }
  for back in 1..=UTF8_MAX_BACKUP {
    match classify_utf8_backup(prefix, rest, split, back) {
      Utf8Step::Lead(candidate) => return candidate,
      Utf8Step::Continue => {}
      Utf8Step::Stop => break,
    }
  }
  split
}

/// Sink for complete `\n`-terminated log records emitted by [`LineRelay`].
trait LineEmit {
  /// Delivers one complete `\n`-terminated record (`<= cap` bytes); returns `false` when refused
  /// (after counting the refusal in [`LOG_LINES_REFUSED`]).
  fn emit(&mut self, bytes: &[u8]) -> bool;
}

impl<F: FnMut(&[u8]) -> bool> LineEmit for F {
  fn emit(&mut self, bytes: &[u8]) -> bool {
    self(bytes)
  }
}

/// Explicit state of the logical line currently being relayed from a child's stderr pipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelayLine {
  /// Accumulating bytes of the current logical line; lines up to `cap` emit whole, and overlong
  /// lines split at UTF-8 char boundaries into self-contained `\n`-terminated chunks `<= cap`.
  Active,
  /// Delivery for this logical line already failed (refusal counted once); draining remaining bytes
  /// until `\n` or EOF without emitting or counting duplicate refusals.
  Refused,
}

/// Bounded per-line relay pairing the line buffer, emitter, and logical-line state machine.
struct LineRelay<E> {
  cap: usize,
  line: Vec<u8>,
  state: RelayLine,
  emit: E,
}

impl<E: LineEmit> LineRelay<E> {
  fn new(cap: usize, emit: E) -> Self {
    let cap = cap.max(MIN_LINE_BYTES);
    Self {
      cap,
      line: Vec::with_capacity(cap),
      state: RelayLine::Active,
      emit,
    }
  }

  /// Maximum payload bytes before the trailing `\n` of a single emitted `<= cap` line.
  fn max_body(&self) -> usize {
    self.cap.saturating_sub(1)
  }

  /// Emits one complete `<= cap` `\n`-terminated line.
  fn emit_buffered_line(&mut self, head: &[u8]) {
    if self.line.is_empty() {
      let _ = self.emit.emit(head);
    } else {
      self.line.extend_from_slice(head);
      let _ = self.emit.emit(&self.line);
      self.line.clear();
    }
  }

  /// Splits inside `self.line` (when UTF-8 boundary backup crossed from `rest` back into the
  /// buffered prefix), emitting `self.line[..split] + '\n'` and preserving the `<= 3`-byte UTF-8
  /// lead tail without heap reallocation.
  fn emit_prefix_split(&mut self, split: usize) {
    let mut saved = [0u8; UTF8_MAX_BACKUP];
    let saved_len = self.line.len().saturating_sub(split).min(UTF8_MAX_BACKUP);
    if let (Some(src), Some(dst)) = (
      self.line.get(split..split.saturating_add(saved_len)),
      saved.get_mut(..saved_len),
    ) {
      dst.copy_from_slice(src);
    }
    self.line.truncate(split);
    self.line.push(b'\n');
    let ok = self.emit.emit(&self.line);
    self.line.clear();
    if ok {
      if let Some(kept) = saved.get(..saved_len) {
        self.line.extend_from_slice(kept);
      }
    } else {
      self.state = RelayLine::Refused;
    }
  }

  /// Emits an overlong split chunk ending at logical offset `split` in `self.line ++ rest`,
  /// appending a synthetic `\n` and transitioning to [`RelayLine::Refused`] on refusal so the rest
  /// of this logical line counts no duplicate refusals.
  fn emit_split_at<'a>(&mut self, rest: &'a [u8], split: usize) -> &'a [u8] {
    if split < self.line.len() {
      self.emit_prefix_split(split);
      return rest;
    }
    let take = split.saturating_sub(self.line.len());
    let Some((head, tail)) = rest.split_at_checked(take) else {
      return &[];
    };
    self.line.extend_from_slice(head);
    self.line.push(b'\n');
    let ok = self.emit.emit(&self.line);
    self.line.clear();
    if !ok {
      self.state = RelayLine::Refused;
    }
    tail
  }

  fn step_active<'a>(&mut self, rest: &'a [u8]) -> &'a [u8] {
    let room = self.cap.saturating_sub(self.line.len());
    if let Some(nl) = rest.iter().position(|byte| *byte == b'\n')
      && nl < room
      && let Some((head, tail)) = rest.split_at_checked(nl.saturating_add(1))
    {
      self.emit_buffered_line(head);
      return tail;
    }
    let body_room = self.max_body().saturating_sub(self.line.len());
    if rest.len() <= body_room {
      self.line.extend_from_slice(rest);
      return &[];
    }
    let split = utf8_split_offset(&self.line, rest, self.max_body());
    self.emit_split_at(rest, split)
  }

  fn step_refused<'a>(&mut self, rest: &'a [u8]) -> &'a [u8] {
    match rest.iter().position(|byte| *byte == b'\n') {
      Some(nl) => {
        self.state = RelayLine::Active;
        rest.get(nl.saturating_add(1)..).unwrap_or_default()
      }
      None => &[],
    }
  }

  fn feed(&mut self, mut rest: &[u8]) {
    while !rest.is_empty() {
      rest = match self.state {
        RelayLine::Active => self.step_active(rest),
        RelayLine::Refused => self.step_refused(rest),
      };
    }
  }

  /// Flushes any unterminated trailing line with a trailing `\n`.
  fn flush_partial(&mut self) {
    if self.state == RelayLine::Active && !self.line.is_empty() {
      self.line.push(b'\n');
      let _ = self.emit.emit(&self.line);
      self.line.clear();
    }
  }

  /// Flushes any buffered partial line and emits one diagnostic line for a non-`EINTR` pipe read
  /// error before leaving the relay loop.
  fn emit_read_error(&mut self, error: &std::io::Error) {
    self.flush_partial();
    self.state = RelayLine::Active;
    let message = format!("slates anchor: daemon stderr relay read failed ({error})\n");
    self.feed(message.as_bytes());
  }

  /// Flushes any unterminated trailing line at EOF with a trailing `\n`.
  fn finish(mut self) {
    self.flush_partial();
  }
}

/// Reads bytes from `reader` in `capacity`-byte chunks and emits complete `\n`-terminated lines
/// through `emit`, logging any non-`EINTR` read error once before leaving.
#[cfg(test)]
fn relay_stderr_bounded<W: Write>(
  mut reader: impl std::io::Read,
  capacity: usize,
  mut acquire: impl FnMut() -> W,
) {
  let cap = capacity.max(MIN_LINE_BYTES);
  let mut chunk = vec![0u8; cap];
  let mut relay = LineRelay::new(cap, |bytes: &[u8]| {
    let mut sink = acquire();
    write_or_refuse(&mut sink, bytes)
  });
  loop {
    match reader.read(&mut chunk) {
      Ok(0) => break,
      Ok(count) => relay.feed(chunk.get(..count).unwrap_or_default()),
      Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
      Err(error) => {
        relay.emit_read_error(&error);
        break;
      }
    }
  }
  relay.finish();
}

/// Explicit delivery state for a routed stderr relay (A-944).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelayMode {
  /// Wait on `wake_rx` when the log queue is at [`relay_capacity`] so bursts on a live stderr pipe
  /// lose zero child bytes.
  Live,
  /// Stop was signaled: wait up to [`STOP_PROGRESS_WINDOW`] per full-queue check and at most
  /// [`STOP_DRAIN_BUDGET`] in total (from `started`) for a live stderr consumer to drain queue
  /// room so healthy crash bursts arrive losslessly; transition to [`RelayMode::Stalled`] on zero
  /// progress or once the budget elapses.
  Stopping { started: std::time::Instant },
  /// Stop was signaled and the stderr consumer made zero progress across [`STOP_PROGRESS_WINDOW`],
  /// exhausted [`STOP_DRAIN_BUDGET`], or closed: refuse every remaining line immediately without
  /// waiting.
  Stalled,
}

/// Whether this relay's wake sender is registered with `slates-log` or still awaiting a slot.
enum WakeRegistration {
  /// Registered in [`LogWriter`]'s bounded wake set; `slates-log` notifies `wake_rx` directly.
  Registered,
  /// Registration was refused while `wake_slots` was saturated; retains a sender clone solely to
  /// retry registration on backpressure waits (dropped once registered).
  Pending(SyncSender<()>),
}

/// Bridges [`LineRelay`] into a [`LogRoute`] with lossless live backpressure, budget- and
/// progress-bounded post-stop delivery, and non-blocking stalled refusal (A-944).
struct RouteEmitter {
  route: LogRoute,
  wake_rx: Receiver<()>,
  wake_reg: WakeRegistration,
  stop_rx: Receiver<()>,
  mode: RelayMode,
}

impl RouteEmitter {
  fn new(
    route: LogRoute,
    wake_rx: Receiver<()>,
    wake_reg: WakeRegistration,
    stop_rx: Receiver<()>,
  ) -> Self {
    Self {
      route,
      wake_rx,
      wake_reg,
      stop_rx,
      mode: RelayMode::Live,
    }
  }

  /// Line cap matched to this route's relay capacity so every split chunk fits without encroaching
  /// on the direct-log anchor reserve (A-944).
  fn line_cap(&self) -> usize {
    relay_capacity(self.route.capacity()).clamp(MIN_LINE_BYTES, QUEUE_BYTES)
  }

  fn enter_stopping(&mut self) {
    if matches!(self.mode, RelayMode::Live) {
      self.mode = RelayMode::Stopping {
        started: std::time::Instant::now(),
      };
    }
  }

  fn check_stop(&mut self) -> bool {
    if matches!(self.mode, RelayMode::Live)
      && !matches!(self.stop_rx.try_recv(), Err(TryRecvError::Empty))
    {
      self.enter_stopping();
    }
    !matches!(self.mode, RelayMode::Live)
  }

  /// Attempts to transition a `Pending` relay into `Registered`, returning `true` only when that
  /// transition just happened so callers re-check queue space after registration happened-before.
  fn try_register_wake(&mut self) -> bool {
    if let WakeRegistration::Pending(wake) = &self.wake_reg
      && self.route.register_relay_wake(wake.clone())
    {
      self.wake_reg = WakeRegistration::Registered;
      return true;
    }
    false
  }

  fn stopping_can_retry(&self, before: u64, record_len: usize) -> bool {
    self.route.written_count() != before
      || self
        .route
        .queued_bytes()
        .checked_add(record_len)
        .is_some_and(|after| after <= relay_capacity(self.route.capacity()))
  }

  /// Waits for queue space while live; in [`RelayMode::Stopping`], waits up to
  /// [`STOP_PROGRESS_WINDOW`] per full-queue check and [`STOP_DRAIN_BUDGET`] in total for
  /// `slates-log` to advance `written` or free room, transitioning to [`RelayMode::Stalled`] if no
  /// progress occurs or the budget expires.
  fn wait_for_room(&mut self, record_len: usize) -> bool {
    match self.mode {
      RelayMode::Stalled => false,
      RelayMode::Live => self.wait_live(),
      RelayMode::Stopping { started } => self.wait_stopping(started, record_len),
    }
  }

  fn wait_live(&mut self) -> bool {
    if self.try_register_wake() {
      self.check_stop();
      return true;
    }
    let woken = match self.wake_reg {
      WakeRegistration::Registered => self.wake_rx.recv().is_ok(),
      WakeRegistration::Pending(_) => !matches!(
        self.wake_rx.recv_timeout(STOP_PROGRESS_WINDOW),
        Err(RecvTimeoutError::Disconnected)
      ),
    };
    if woken {
      self.check_stop();
      true
    } else {
      self.mode = RelayMode::Stalled;
      false
    }
  }

  fn wait_stopping(&mut self, started: std::time::Instant, record_len: usize) -> bool {
    let remaining = STOP_DRAIN_BUDGET.saturating_sub(started.elapsed());
    if remaining.is_zero() {
      self.mode = RelayMode::Stalled;
      return false;
    }
    if self.try_register_wake() {
      return true;
    }
    let before = self.route.written_count();
    let wait = STOP_PROGRESS_WINDOW.min(remaining);
    match self.wake_rx.recv_timeout(wait) {
      Ok(()) => true,
      Err(RecvTimeoutError::Disconnected) => {
        self.mode = RelayMode::Stalled;
        false
      }
      Err(RecvTimeoutError::Timeout) => {
        if self.stopping_can_retry(before, record_len) {
          true
        } else {
          self.mode = RelayMode::Stalled;
          false
        }
      }
    }
  }
}

impl LineEmit for RouteEmitter {
  fn emit(&mut self, bytes: &[u8]) -> bool {
    self.check_stop();
    let mut record = bytes.to_vec();
    loop {
      let record_len = record.len();
      match self.route.try_send_relay_bytes(record) {
        Ok(()) => return true,
        Err((_, QueueReject::Closed)) => {
          LOG_LINES_REFUSED.fetch_add(1, Ordering::Relaxed);
          return false;
        }
        Err((returned, QueueReject::Full)) => {
          if !self.wait_for_room(record_len) {
            LOG_LINES_REFUSED.fetch_add(1, Ordering::Relaxed);
            return false;
          }
          record = returned;
        }
      }
    }
  }
}

/// Outcome of one live non-blocking Unix read pass over the child's stderr pipe.
#[cfg(unix)]
enum ReadPass {
  /// Drained all currently buffered bytes (`EAGAIN`); return to `poll`.
  Drained,
  /// Reached real EOF or a fatal read error; finish and exit.
  Ended,
  /// Stop was signaled mid-drain; run the bounded non-blocking stop drain and exit.
  Stopping,
}

#[cfg(unix)]
fn drain_live_unix(
  stderr_fd: &std::os::fd::OwnedFd,
  chunk: &mut [u8],
  relay: &mut LineRelay<RouteEmitter>,
) -> ReadPass {
  loop {
    if relay.emit.check_stop() {
      return ReadPass::Stopping;
    }
    match rustix::io::read(stderr_fd, &mut *chunk) {
      Ok(0) => return ReadPass::Ended,
      Ok(count) => relay.feed(chunk.get(..count).unwrap_or_default()),
      Err(rustix::io::Errno::INTR) => {}
      Err(rustix::io::Errno::AGAIN) => return ReadPass::Drained,
      Err(error) => {
        relay.emit_read_error(&std::io::Error::from(error));
        return ReadPass::Ended;
      }
    }
  }
}

#[cfg(unix)]
fn drain_stopping_unix(
  stderr_fd: &std::os::fd::OwnedFd,
  chunk: &mut [u8],
  limit: usize,
  relay: &mut LineRelay<RouteEmitter>,
) {
  relay.emit.enter_stopping();
  let mut drained = 0usize;
  while drained < limit {
    let want = limit.saturating_sub(drained).min(chunk.len());
    let Some(buf) = chunk.get_mut(..want) else {
      break;
    };
    match rustix::io::read(stderr_fd, buf) {
      Ok(0) | Err(rustix::io::Errno::AGAIN) => break,
      Ok(count) => {
        drained = drained.saturating_add(count);
        relay.feed(chunk.get(..count).unwrap_or_default());
      }
      Err(rustix::io::Errno::INTR) => {}
      Err(error) => {
        relay.emit_read_error(&std::io::Error::from(error));
        break;
      }
    }
  }
}

#[cfg(unix)]
fn handle_unix_poll(
  stderr_fd: &std::os::fd::OwnedFd,
  chunk: &mut [u8],
  relay: &mut LineRelay<RouteEmitter>,
  stderr_ready: bool,
  stop_ready: bool,
) -> bool {
  if stop_ready {
    drain_stopping_unix(stderr_fd, chunk, QUEUE_BYTES, relay);
    return false;
  }
  if !stderr_ready {
    return true;
  }
  match drain_live_unix(stderr_fd, chunk, relay) {
    ReadPass::Drained => true,
    ReadPass::Ended => false,
    ReadPass::Stopping => {
      drain_stopping_unix(stderr_fd, chunk, QUEUE_BYTES, relay);
      false
    }
  }
}

#[cfg(unix)]
fn relay_unix_fd(
  stderr_fd: std::os::fd::OwnedFd,
  stop_read: std::io::PipeReader,
  emitter: RouteEmitter,
) {
  use rustix::event::{PollFd, PollFlags, poll};

  let cap = emitter.line_cap();
  let mut chunk = vec![0u8; cap];
  let mut relay = LineRelay::new(cap, emitter);
  loop {
    let mut fds = [
      PollFd::new(&stderr_fd, PollFlags::IN),
      PollFd::new(&stop_read, PollFlags::IN),
    ];
    match poll(&mut fds, None) {
      Ok(_) => {}
      Err(rustix::io::Errno::INTR) => continue,
      Err(error) => {
        relay.emit_read_error(&std::io::Error::from(error));
        break;
      }
    }
    let [stderr_poll, stop_poll] = fds;
    if !handle_unix_poll(
      &stderr_fd,
      &mut chunk,
      &mut relay,
      !stderr_poll.revents().is_empty(),
      !stop_poll.revents().is_empty(),
    ) {
      break;
    }
  }
  relay.finish();
}

#[cfg(any(windows, test))]
fn next_routed_read_len(
  stopping: bool,
  post_stop_drained: usize,
  chunk_len: usize,
) -> Option<usize> {
  if !stopping {
    return Some(chunk_len);
  }
  let remaining = QUEUE_BYTES.saturating_sub(post_stop_drained);
  (remaining > 0).then(|| remaining.min(chunk_len))
}

#[cfg(any(windows, test))]
fn advance_post_stop(stopping: bool, post_stop_drained: usize, count: usize) -> usize {
  if stopping {
    post_stop_drained.saturating_add(count)
  } else {
    post_stop_drained
  }
}

/// Blocking-reader relay loop used on Windows (and unit-tested on every host): checks stop after
/// every read and caps post-stop draining to [`QUEUE_BYTES`] so an actively flooding descendant
/// cannot spin teardown.
#[cfg(any(windows, test))]
fn relay_routed_reader(mut reader: impl std::io::Read, emitter: RouteEmitter) {
  let cap = emitter.line_cap();
  let mut chunk = vec![0u8; cap];
  let mut relay = LineRelay::new(cap, emitter);
  let mut post_stop_drained = 0usize;
  loop {
    let stopping = relay.emit.check_stop();
    let Some(want) = next_routed_read_len(stopping, post_stop_drained, chunk.len()) else {
      break;
    };
    let Some(buf) = chunk.get_mut(..want) else {
      break;
    };
    match reader.read(buf) {
      Ok(0) => break,
      Ok(count) => {
        post_stop_drained = advance_post_stop(stopping, post_stop_drained, count);
        relay.feed(chunk.get(..count).unwrap_or_default());
      }
      Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
      Err(error) => {
        relay.emit_read_error(&error);
        break;
      }
    }
  }
  relay.finish();
}

/// Owned `slates-stderr` thread relaying a supervised child's stderr pipe into a [`LogWriter`]
/// through a [`LogRoute`] (A-944). On Unix, `poll` wakes immediately on a close-on-exec stop pipe
/// so dropping or calling [`StderrRelay::stop`] never blocks indefinitely on a stalled stderr sink,
/// slow consumer, or lingering grandchildren (bounded by `STOP_DRAIN_BUDGET` = 500 ms on a
/// slow-but-live consumer and `STOP_PROGRESS_WINDOW` = 100 ms on a stalled sink).
#[cfg(unix)]
#[derive(Debug)]
pub struct StderrRelay {
  stop_write: Option<std::io::PipeWriter>,
  stop_tx: Option<Sender<()>>,
  wake_tx: Option<SyncSender<()>>,
  handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl StderrRelay {
  /// Spawns an interruptible `slates-stderr` thread over `stderr_fd`, routing framed child lines
  /// into `route` without ever holding standard error's lock in the relay thread.
  pub fn spawn(stderr_fd: std::os::fd::OwnedFd, route: LogRoute) -> std::io::Result<Self> {
    let flags = rustix::fs::fcntl_getfl(&stderr_fd).map_err(std::io::Error::from)?;
    rustix::fs::fcntl_setfl(&stderr_fd, flags | rustix::fs::OFlags::NONBLOCK)
      .map_err(std::io::Error::from)?;
    let (stop_read, stop_write) = std::io::pipe()?;
    let (stop_tx, stop_rx) = channel::<()>();
    let (wake_tx, wake_rx) = sync_channel::<()>(RELAY_WAKE_SLOTS);
    let wake_reg = if route.register_relay_wake(wake_tx.clone()) {
      WakeRegistration::Registered
    } else {
      WakeRegistration::Pending(wake_tx.clone())
    };
    let emitter = RouteEmitter::new(route, wake_rx, wake_reg, stop_rx);
    let handle = std::thread::Builder::new()
      .name("slates-stderr".to_owned())
      .spawn(move || relay_unix_fd(stderr_fd, stop_read, emitter))?;
    Ok(Self {
      stop_write: Some(stop_write),
      stop_tx: Some(stop_tx),
      wake_tx: Some(wake_tx),
      handle: Some(handle),
    })
  }

  /// Signals stop, wakes any queue-backpressure wait or `poll`, performs a bounded drain (reading
  /// at most `QUEUE_BYTES` from the pipe, bounded by `STOP_DRAIN_BUDGET` = 500 ms on a
  /// slow-but-live consumer and `STOP_PROGRESS_WINDOW` = 100 ms on a stalled sink), and joins the
  /// relay thread.
  pub fn stop(mut self) {
    self.stop_inner();
  }

  fn stop_inner(&mut self) {
    // Drop `stop_tx` before poking `wake_tx` and closing `stop_write` so a woken relay observes
    // `RelayMode::Stopping` immediately.
    drop(self.stop_tx.take());
    if let Some(wake) = self.wake_tx.take() {
      let _ = wake.try_send(());
    }
    drop(self.stop_write.take());
    if let Some(handle) = self.handle.take() {
      let _ = handle.join();
    }
  }
}

#[cfg(unix)]
impl Drop for StderrRelay {
  fn drop(&mut self) {
    self.stop_inner();
  }
}

/// Owned `slates-stderr` thread relaying a supervised child's stderr pipe into a [`LogWriter`]
/// through a [`LogRoute`] on Windows (A-944). Teardown wakes any backpressure wait immediately and
/// joins non-blockingly ([`StderrRelay::try_join`]) or within a derived window
/// ([`StderrRelay::join_timeout`]), never blocking indefinitely on an out-of-job descendant.
#[cfg(windows)]
#[derive(Debug)]
pub struct StderrRelay {
  stop_tx: Option<Sender<()>>,
  wake_tx: Option<SyncSender<()>>,
  done_rx: Receiver<()>,
  handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl StderrRelay {
  /// Spawns a `slates-stderr` thread over `reader`, routing framed child lines into `route`.
  pub fn spawn(
    reader: impl std::io::Read + Send + 'static,
    route: LogRoute,
  ) -> std::io::Result<Self> {
    let (stop_tx, stop_rx) = channel::<()>();
    let (wake_tx, wake_rx) = sync_channel::<()>(RELAY_WAKE_SLOTS);
    let (done_tx, done_rx) = channel::<()>();
    let wake_reg = if route.register_relay_wake(wake_tx.clone()) {
      WakeRegistration::Registered
    } else {
      WakeRegistration::Pending(wake_tx.clone())
    };
    let emitter = RouteEmitter::new(route, wake_rx, wake_reg, stop_rx);
    let handle = std::thread::Builder::new()
      .name("slates-stderr".to_owned())
      .spawn(move || {
        relay_routed_reader(reader, emitter);
        let _ = done_tx.send(());
      })?;
    Ok(Self {
      stop_tx: Some(stop_tx),
      wake_tx: Some(wake_tx),
      done_rx,
      handle: Some(handle),
    })
  }

  /// Switches the relay to non-blocking stop mode and wakes it if parked on a full log queue.
  pub fn signal_stop(&mut self) {
    drop(self.stop_tx.take());
    if let Some(wake) = self.wake_tx.take() {
      let _ = wake.try_send(());
    }
  }

  /// Signals stop and joins the thread without blocking if it has already exited; returns whether
  /// the thread has been joined.
  pub fn try_join(&mut self) -> bool {
    self.signal_stop();
    let Some(handle) = self.handle.as_ref() else {
      return true;
    };
    if matches!(
      self.done_rx.try_recv(),
      Ok(()) | Err(TryRecvError::Disconnected)
    ) || handle.is_finished()
    {
      if let Some(handle) = self.handle.take() {
        let _ = handle.join();
      }
      return true;
    }
    false
  }

  /// Signals stop and waits up to `timeout` for the relay thread to finish, joining it if it
  /// exits within the window and never blocking past `timeout`.
  pub fn join_timeout(&mut self, timeout: std::time::Duration) -> bool {
    if self.try_join() {
      return true;
    }
    match self.done_rx.recv_timeout(timeout) {
      Ok(()) | Err(RecvTimeoutError::Disconnected) => {
        if let Some(handle) = self.handle.take() {
          let _ = handle.join();
        }
        true
      }
      Err(RecvTimeoutError::Timeout) => false,
    }
  }
}

#[cfg(windows)]
impl Drop for StderrRelay {
  fn drop(&mut self) {
    let _ = self.try_join();
  }
}

/// Derived: the bytes of lines a [`LogWriter`] holds while standard error does not take them: a pipe's capacity on Linux
/// and macOS, 65,536 bytes (pipe(7): "Since Linux 2.6.11, the pipe capacity is 16 pages"; XNU's `BIG_PIPE_SIZE`), so no
/// more of the log waits in this process than the kernel holds for a reader that has fallen behind. A daemon's start
/// writes a few hundred bytes a shard.
const QUEUE_BYTES: usize = 65_536;

std::thread_local! {
  /// The writer this thread's lines go to, once it is routed ([`LogRoute::install`] or
  /// [`LogRoute::install_scoped`]); `None` for a thread that writes its lines itself.
  static ROUTE: RefCell<Option<LogRoute>> = const { RefCell::new(None) };
}

/// Why [`LogRoute::try_send_within`] did not accept a line.
enum QueueReject {
  /// Queue bytes in flight are currently at the caller's admission limit; a live relay may wait
  /// for space.
  Full,
  /// The writer stopped or the line exceeds the queue's capacity; waiting cannot succeed.
  Closed,
}

/// The queue's bytes in flight and its bound, shared by a writer and the threads routed to it, the
/// lines the writer has written (which stop reads as progress, A-552), and the active+pending relay
/// wake slot count (capped at [`MAX_WAKE_REGISTRATIONS`], A-944). One per writer, leaked for the
/// process's life: four words.
#[derive(Debug)]
#[repr(align(128))]
struct Queued {
  bytes: AtomicUsize,
  capacity: usize,
  written: AtomicU64,
  wake_slots: AtomicUsize,
}

/// Restores the calling thread's prior [`LogRoute`] on drop, releasing the installed route's
/// channel sender before the owner calls [`LogWriter::stop`] (A-944). When
/// [`LogRoute::install_scoped`] could not install because the thread-local slot was unavailable or
/// borrowed, dropping the guard is a no-op so it never wipes an outer route.
#[derive(Debug)]
pub struct RouteGuard {
  previous: Option<Option<LogRoute>>,
}

impl Drop for RouteGuard {
  fn drop(&mut self) {
    let Some(previous) = self.previous.take() else {
      return;
    };
    let _restored = ROUTE.try_with(|route| {
      if let Ok(mut route) = route.try_borrow_mut() {
        *route = previous;
      }
    });
  }
}

/// A thread's way to a [`LogWriter`]: the sending side of its queue. Made by [`LogWriter::route`] and installed on the
/// thread whose lines it carries ([`LogRoute::install`] or [`LogRoute::install_scoped`]).
#[derive(Clone, Debug)]
pub struct LogRoute {
  lines: Sender<Vec<u8>>,
  wake_reg: SyncSender<SyncSender<()>>,
  queued: &'static Queued,
}

impl LogRoute {
  /// Routes the calling thread's log lines to this route's writer from now until the thread ends.
  pub fn install(self) {
    let _installed = ROUTE.try_with(|route| {
      if let Ok(mut route) = route.try_borrow_mut() {
        *route = Some(self);
      }
    });
  }

  /// Routes the calling thread's log lines to this route's writer until the returned [`RouteGuard`]
  /// is dropped, restoring any previously installed route and releasing this route's sender before
  /// the owner stops its [`LogWriter`] (A-944).
  #[must_use]
  pub fn install_scoped(self) -> RouteGuard {
    let previous = ROUTE
      .try_with(|route| {
        route
          .try_borrow_mut()
          .ok()
          .map(|mut slot| slot.replace(self))
      })
      .ok()
      .flatten();
    RouteGuard { previous }
  }

  /// A clone of the calling thread's currently installed [`LogRoute`], if any.
  pub fn current_route() -> Option<LogRoute> {
    ROUTE
      .try_with(|route| route.try_borrow().ok().and_then(|slot| slot.clone()))
      .ok()
      .flatten()
  }

  /// Registers `wake` on [`LogWriter`]'s bounded control channel so `slates-log` notifies it
  /// whenever queue bytes drop to or below `relay_capacity`. Returns `false` immediately without
  /// allocating once `MAX_WAKE_REGISTRATIONS` live or pending slots are occupied (AGENTS.md §2
  /// item 8, A-944).
  pub fn register_relay_wake(&self, wake: SyncSender<()>) -> bool {
    let reserved = self
      .queued
      .wake_slots
      .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
        (count < MAX_WAKE_REGISTRATIONS).then_some(count.saturating_add(1))
      })
      .is_ok();
    if !reserved {
      return false;
    }
    match self.wake_reg.try_send(wake) {
      Ok(()) => {
        // Order registration in `wake_reg` before any subsequent `queued.bytes` check (paired with
        // the `SeqCst` fences in `run_log_writer` before `drain_wake_registrations`).
        std::sync::atomic::fence(Ordering::SeqCst);
        true
      }
      Err(_) => {
        self.queued.wake_slots.fetch_sub(1, Ordering::AcqRel);
        false
      }
    }
  }

  /// Queues one already `\n`-terminated log record without waiting on standard error; returns
  /// whether the queue accepted it.
  pub fn send_bytes(&self, bytes: Vec<u8>) -> bool {
    self.try_send_bytes(bytes).is_ok()
  }

  fn capacity(&self) -> usize {
    self.queued.capacity
  }

  fn queued_bytes(&self) -> usize {
    self.queued.bytes.load(Ordering::Acquire)
  }

  fn written_count(&self) -> u64 {
    self.queued.written.load(Ordering::Acquire)
  }

  fn try_send_bytes(&self, bytes: Vec<u8>) -> Result<(), (Vec<u8>, QueueReject)> {
    self.try_send_within(bytes, self.queued.capacity)
  }

  fn try_send_relay_bytes(&self, bytes: Vec<u8>) -> Result<(), (Vec<u8>, QueueReject)> {
    self.try_send_within(bytes, relay_capacity(self.queued.capacity))
  }

  fn try_send_within(&self, bytes: Vec<u8>, limit: usize) -> Result<(), (Vec<u8>, QueueReject)> {
    let len = bytes.len();
    if len > limit {
      return Err((bytes, QueueReject::Closed));
    }
    let taken = self
      .queued
      .bytes
      .try_update(Ordering::AcqRel, Ordering::Acquire, |queued| {
        queued.checked_add(len).filter(|after| *after <= limit)
      })
      .is_ok();
    if !taken {
      return Err((bytes, QueueReject::Full));
    }
    match self.lines.send(bytes) {
      Ok(()) => Ok(()),
      Err(std::sync::mpsc::SendError(returned)) => {
        self.queued.bytes.fetch_sub(len, Ordering::AcqRel);
        Err((returned, QueueReject::Closed))
      }
    }
  }

  /// Queues `line` (with its trailing `\n`) for the writer if the queue has room: whether it was
  /// taken.
  fn send(&self, line: fmt::Arguments<'_>) -> bool {
    let mut text = String::new();
    if fmt::write(&mut text, line).is_err() {
      return false;
    }
    text.push('\n');
    self.send_bytes(text.into_bytes())
  }
}

/// Drains newly registered relay wake senders from `wake_reg_rx` into `relay_wakes`.
fn drain_wake_registrations(
  wake_reg_rx: &Receiver<SyncSender<()>>,
  relay_wakes: &mut Vec<SyncSender<()>>,
) {
  while let Ok(wake) = wake_reg_rx.try_recv() {
    relay_wakes.push(wake);
  }
}

/// Notifies all registered relays that queue room is available and prunes disconnected receivers,
/// releasing their `wake_slots` reservations.
fn notify_and_prune_wakes(queued: &Queued, relay_wakes: &mut Vec<SyncSender<()>>) {
  if relay_wakes.is_empty() {
    return;
  }
  let before = relay_wakes.len();
  relay_wakes.retain(|wake| !matches!(wake.try_send(()), Err(TrySendError::Disconnected(()))));
  let pruned = before.saturating_sub(relay_wakes.len());
  if pruned > 0 {
    queued.wake_slots.fetch_sub(pruned, Ordering::AcqRel);
  }
}

/// Runs the `slates-log` writer thread: writes byte-charged lines from `queue` through `sink`,
/// advances `queued.written` after each write completes, and drains/notifies registered relay wake
/// channels whenever queued bytes sit at or below [`relay_capacity`].
fn run_log_writer(
  queue: Receiver<Vec<u8>>,
  wake_reg_rx: Receiver<SyncSender<()>>,
  queued: &'static Queued,
  mut sink: impl FnMut(Vec<u8>),
  ended_sender: Sender<()>,
) {
  let relay_cap = relay_capacity(queued.capacity);
  let mut relay_wakes: Vec<SyncSender<()>> = Vec::new();
  for bytes in queue {
    let prev = queued.bytes.fetch_sub(bytes.len(), Ordering::AcqRel);
    let after_sub = prev.saturating_sub(bytes.len());
    // Prevent StoreLoad reordering between `queued.bytes` and `wake_reg_rx` on weakly ordered CPUs.
    std::sync::atomic::fence(Ordering::SeqCst);
    drain_wake_registrations(&wake_reg_rx, &mut relay_wakes);
    if after_sub <= relay_cap {
      notify_and_prune_wakes(queued, &mut relay_wakes);
    }
    sink(bytes);
    // After the write: a writer held inside one shows no progress.
    queued.written.fetch_add(1, Ordering::Release);
    std::sync::atomic::fence(Ordering::SeqCst);
    drain_wake_registrations(&wake_reg_rx, &mut relay_wakes);
    if queued.bytes.load(Ordering::Acquire) <= relay_cap {
      notify_and_prune_wakes(queued, &mut relay_wakes);
    }
  }
  drain_wake_registrations(&wake_reg_rx, &mut relay_wakes);
  if !relay_wakes.is_empty() {
    queued
      .wake_slots
      .fetch_sub(relay_wakes.len(), Ordering::AcqRel);
  }
  // An owner that stopped waiting (a stop past its wait) is told nothing more.
  let _told = ended_sender.send(());
}

/// The owned thread that writes the lines of the threads routed to it (see the module docs): it waits on standard error
/// so they never do. Started by its owner (the daemon before its shards, or the anchor before its supervisor), it ends
/// once its owner has stopped it and every routed thread has released its route, having written every line queued before.
#[derive(Debug)]
pub struct LogWriter {
  /// The route its owner clones for each thread; dropped at the stop, so the thread ends when the routed threads have.
  route: Option<LogRoute>,
  /// The queue the route sends into, kept past the route's drop for the stop to read the writer's progress.
  queued: &'static Queued,
  handle: Option<std::thread::JoinHandle<()>>,
  /// Told when the thread has written its last line.
  ended: Receiver<()>,
}

impl LogWriter {
  /// Starts the writer's thread, its queue bounded at [`QUEUE_BYTES`].
  pub fn start() -> std::io::Result<LogWriter> {
    LogWriter::start_with(QUEUE_BYTES)
  }

  /// Starts the writer's thread with its queue bounded at `capacity` bytes, writing to standard error.
  fn start_with(capacity: usize) -> std::io::Result<LogWriter> {
    LogWriter::start_with_sink(capacity, write_bytes_stderr)
  }

  /// Starts the writer's thread with its queue bounded at `capacity` bytes, each already `\n`-terminated
  /// line written by `sink`: standard error's writer, or a test's.
  fn start_with_sink(
    capacity: usize,
    sink: impl FnMut(Vec<u8>) + Send + 'static,
  ) -> std::io::Result<LogWriter> {
    let (lines, queue) = channel::<Vec<u8>>();
    let (wake_reg, wake_reg_rx) = sync_channel::<SyncSender<()>>(MAX_WAKE_REGISTRATIONS);
    let (ended_sender, ended) = channel::<()>();
    let queued: &'static Queued = Box::leak(Box::new(Queued {
      bytes: AtomicUsize::new(0),
      capacity,
      written: AtomicU64::new(0),
      wake_slots: AtomicUsize::new(0),
    }));
    let handle = std::thread::Builder::new()
      .name("slates-log".to_owned())
      .spawn(move || run_log_writer(queue, wake_reg_rx, queued, sink, ended_sender))?;
    Ok(LogWriter {
      route: Some(LogRoute {
        lines,
        wake_reg,
        queued,
      }),
      queued,
      handle: Some(handle),
      ended,
    })
  }

  /// A route to this writer, for one thread to install; `None` once the writer is stopping.
  pub fn route(&self) -> Option<LogRoute> {
    self.route.clone()
  }

  /// Stops the writer: lets its route go, waits for the thread to write what is queued and end, and joins it. It waits
  /// while the writer goes on writing lines, its owner's liveness window `window` at a time, and gives it up at the first
  /// look a window after the last that finds no line written since (A-552): a standard error that takes lines slowly is
  /// waited for until it has them all, while one that takes nothing, or a thread still holding a route (a stuck
  /// shard's, which nothing joins) with nothing left to send, keeps the writer still, and it is left to the process's end
  /// rather than waited for without end. Whether it ended. Until A-552 the stop waited one window in all, so it gave up a
  /// slow, live writer with lines unwritten.
  pub fn stop(&mut self, window: std::time::Duration) -> bool {
    drop(self.route.take());
    let Some(handle) = self.handle.take() else {
      return true;
    };
    let mut written = self.queued.written.load(Ordering::Acquire);
    loop {
      match self.ended.recv_timeout(window) {
        Ok(()) | Err(RecvTimeoutError::Disconnected) => return handle.join().is_ok(),
        Err(RecvTimeoutError::Timeout) => {
          let now = self.queued.written.load(Ordering::Acquire);
          if now == written {
            return false;
          }
          written = now;
        }
      }
    }
  }
}

/// Writes `text` to standard output, then a newline when `newline`, and flushes, so a refusal is seen here rather than
/// at a later flush; a refused write is counted and dropped.
pub fn out(text: fmt::Arguments<'_>, newline: bool) {
  let mut stdout = std::io::stdout().lock();
  let written = if newline {
    writeln!(stdout, "{text}")
  } else {
    write!(stdout, "{text}")
  };
  if written.and_then(|()| stdout.flush()).is_err() {
    OUT_LINES_REFUSED.fetch_add(1, Ordering::Relaxed);
  }
}

/// Log lines this process could not write so far.
pub fn log_lines_refused() -> u64 {
  LOG_LINES_REFUSED.load(Ordering::Relaxed)
}

/// Output lines this process could not write so far.
pub fn out_lines_refused() -> u64 {
  OUT_LINES_REFUSED.load(Ordering::Relaxed)
}

/// A log line on standard error, formatted as `eprintln!` formats it, that cannot panic ([`log`]).
#[macro_export]
macro_rules! log_line {
  ($($argument:tt)*) => {
    $crate::log::log(::std::format_args!($($argument)*))
  };
}

/// An output line on standard output, formatted as `println!` formats it, that cannot panic ([`out`]).
#[macro_export]
macro_rules! out_line {
  () => {
    $crate::log::out(::std::format_args!(""), true)
  };
  ($($argument:tt)*) => {
    $crate::log::out(::std::format_args!($($argument)*), true)
  };
}

/// Output on standard output without a newline, formatted as `print!` formats it, that cannot panic ([`out`]).
#[macro_export]
macro_rules! out_text {
  ($($argument:tt)*) => {
    $crate::log::out(::std::format_args!($($argument)*), false)
  };
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Serializes the tests that read the process's refusal counters against the one that moves them on purpose.
  #[allow(clippy::disallowed_types)]
  fn counter_gate() -> std::sync::MutexGuard<'static, ()> {
    // structural: allow — D-8 exception 3: a test harness; the gate's owners are this module's counter tests.
    static GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    GATE
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
  }

  /// The panic rule. Do: write a log line and an output line in this test process, whose streams libtest captures.
  /// Expect: both return, and neither counts a refusal.
  #[test]
  fn a_written_line_counts_no_refusal() {
    let _gate = counter_gate();
    let (log_before, out_before) = (log_lines_refused(), out_lines_refused());
    crate::log_line!("a log line {}", 1);
    crate::out_line!("an output line {}", 2);
    assert_eq!(log_lines_refused(), log_before);
    assert_eq!(out_lines_refused(), out_before);
  }

  /// Shape: how long a test waits for a routed thread's lines while standard error is held: far past any line's queueing,
  /// so only a thread that waits on standard error misses it.
  const ROUTED_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
  /// Shape: the test writer's queue, in bytes. The first line is 42 bytes and each after it 39; the writer takes the
  /// first off the queue before or after some of the others and then waits on the held lock, so three or two of the
  /// eight after it fit and five or six are refused.
  const TEST_QUEUE_BYTES: usize = 128;

  /// A-305. Do: hold standard error's lock on this thread, as a thread starved while writing a line holds it; on a thread
  /// routed to a log writer, write a line, then lines past the queue's bytes; let the lock go and stop the writer.
  /// Expect: the routed thread's calls all return while the lock is held, the lines past the queue counted refused; once
  /// it is let go the writer writes what it queued and ends. Unrouted, the first line waited for the lock: a shard so
  /// held for a window was wedged, and a lone daemon ended its process.
  #[test]
  fn a_routed_thread_never_waits_on_standard_error_and_a_full_queue_refuses() {
    let _gate = counter_gate();
    let mut writer = LogWriter::start_with(TEST_QUEUE_BYTES).unwrap();
    let route = writer.route().unwrap();
    let refused_before = log_lines_refused();
    let held = std::io::stderr().lock();
    let (done, finished) = std::sync::mpsc::channel();
    let routed = std::thread::spawn(move || {
      route.install();
      crate::log_line!("a routed line while standard error is held");
      for count in 0..8 {
        crate::log_line!("a routed line past the queue's bytes, {count}");
      }
      let _ = done.send(());
    });
    let returned = finished.recv_timeout(ROUTED_WAIT);
    let refused = log_lines_refused().saturating_sub(refused_before);
    drop(held);
    routed.join().unwrap();
    assert!(
      returned.is_ok(),
      "a routed thread's lines returned while standard error was held"
    );
    assert!(
      (5..=6).contains(&refused),
      "the lines past the queue's {TEST_QUEUE_BYTES} bytes were refused: {refused}"
    );
    assert!(
      writer.stop(ROUTED_WAIT),
      "the writer wrote what it queued and ended"
    );
  }

  /// Shape: the window the stop test's writers are stopped with. A std timed wait under a launchd job's timer policy
  /// (kiln's agents, CI's macOS runner) comes back about eight times late, at most about 150 ms late (measured
  /// 2026-10-26), so the window is long enough for a slow line taken that late to land inside it.
  const STOP_WINDOW: std::time::Duration = std::time::Duration::from_millis(600);
  /// Shape: how long the stop test's slow sink takes a line: a sixth of the window, so even taken late it takes one well
  /// inside each window.
  const SLOW_LINE: std::time::Duration = std::time::Duration::from_millis(100);
  /// Shape: the lines the stop test queues: the slow sink takes at least two windows over them.
  const SLOW_LINES: usize = 12;

  /// A standard error that takes a line every [`SLOW_LINE`]: slow, never stuck.
  fn slow_sink(line: Vec<u8>) {
    // The point of the fixture: a reader that takes each line late.
    #[allow(clippy::disallowed_methods)]
    std::thread::sleep(SLOW_LINE);
    drop(line);
  }

  /// A-552 (R3's class D: the daemon's log writer's drain wait). Do: route a thread to a writer whose standard error takes
  /// a line every sixth of a window, queue more lines than it takes in two windows, let the thread end, and stop the
  /// writer with a window; then stop a second writer while a route to it is still held, as a stuck shard's thread holds
  /// its own, with nothing queued. Expect the first stop to wait while the writer goes on taking lines and find it ended,
  /// every line written; the second to give its writer up once a window passes with no line taken. Before, a stop waited
  /// one window in all, so it gave a slow, live writer up with lines unwritten.
  #[test]
  fn a_stop_waits_while_its_writer_takes_lines_and_gives_up_a_still_one() {
    let _gate = counter_gate();
    let mut writer = LogWriter::start_with_sink(TEST_QUEUE_BYTES * SLOW_LINES, slow_sink).unwrap();
    let route = writer.route().unwrap();
    std::thread::spawn(move || {
      route.install();
      for count in 0..SLOW_LINES {
        crate::log_line!("a line for a slow standard error, {count}");
      }
    })
    .join()
    .unwrap();
    let began = std::time::Instant::now();
    let ended = writer.stop(STOP_WINDOW);
    let took = began.elapsed();
    assert!(
      ended,
      "a writer that went on taking lines was waited for: gave up after {took:?}"
    );
    assert!(
      took > STOP_WINDOW,
      "its lines took longer than a window to take: {took:?}"
    );
    let mut still = LogWriter::start_with_sink(TEST_QUEUE_BYTES, slow_sink).unwrap();
    let held = still.route().unwrap();
    let began = std::time::Instant::now();
    let ended = still.stop(STOP_WINDOW);
    let took = began.elapsed();
    drop(held);
    assert!(
      !ended,
      "a writer a held route keeps, with nothing to take, is given up"
    );
    assert!(took >= STOP_WINDOW, "after a still window: {took:?}");
  }

  /// Sink that records each individual `Write::write` slice (and can fail on demand) to prove a
  /// log line is emitted in one single `write` call with its trailing newline.
  struct RecordingSink {
    writes: Vec<Vec<u8>>,
    fail: bool,
  }

  impl Write for RecordingSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
      if self.fail {
        return Err(std::io::Error::new(
          std::io::ErrorKind::BrokenPipe,
          "peer closed",
        ));
      }
      self.writes.push(buf.to_vec());
      Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
      Ok(())
    }
  }

  /// A-944. Do: write a formatted multi-argument log line and an owned log line to a recording
  /// sink, then write to a failing sink.
  /// Expect: each line arrives in one single `write` call including its trailing `\n` (never split
  /// across fragments that could interleave between anchor and daemon), and each failed write
  /// increments `log_lines_refused` without panicking.
  #[test]
  fn a_log_line_is_written_atomically_in_one_write_call_and_refusals_are_counted() {
    let _gate = counter_gate();
    let refused_before = log_lines_refused();

    let mut formatted = RecordingSink {
      writes: Vec::new(),
      fail: false,
    };
    write_formatted(
      format_args!(
        "slates anchor: issuer surface: export {} inode {}",
        "SLATES_ISSUER=token", 737_198_504_u64
      ),
      |buffer| write_owned_to(|| &mut formatted, buffer),
    );
    assert_eq!(
      formatted.writes,
      vec![b"slates anchor: issuer surface: export SLATES_ISSUER=token inode 737198504\n".to_vec()],
      "formatted multi-arg line must arrive in a single write call"
    );

    let mut owned = RecordingSink {
      writes: Vec::new(),
      fail: false,
    };
    write_owned_to(
      || &mut owned,
      "slates-server: partition 0: ready".to_owned(),
    );
    assert_eq!(
      owned.writes,
      vec![b"slates-server: partition 0: ready\n".to_vec()],
      "owned line must arrive in a single write call with its trailing newline"
    );
    assert_eq!(log_lines_refused(), refused_before);

    let mut broken = RecordingSink {
      writes: Vec::new(),
      fail: true,
    };
    write_formatted(format_args!("line {}", 1), |buffer| {
      write_owned_to(|| &mut broken, buffer);
    });
    write_owned_to(|| &mut broken, "line 2".to_owned());
    assert_eq!(log_lines_refused(), refused_before + 2);
  }

  /// Checks whether one recorded 32 KiB+ line is intact and non-interleaved.
  fn is_intact_large_line(record: &[u8], expected_len: usize) -> bool {
    let Some(body) = record.strip_suffix(b"\n") else {
      return false;
    };
    if body.len() != expected_len {
      return false;
    }
    if let Some(fill) = body.strip_prefix(b"CHILD:") {
      fill.iter().all(|byte| *byte == b'C')
    } else if let Some(fill) = body.strip_prefix(b"ANCHOR:") {
      fill.iter().all(|byte| *byte == b'A')
    } else {
      false
    }
  }

  /// Shared test sink for concurrent relay and `log_line!` serialization checks.
  #[allow(clippy::disallowed_types)]
  fn shared_recording_sink() -> &'static std::sync::Mutex<RecordingSink> {
    // structural: allow — D-8 exception 3: test harness sink shared by the relay and anchor threads.
    Box::leak(Box::new(std::sync::Mutex::new(RecordingSink {
      writes: Vec::new(),
      fail: false,
    })))
  }

  /// Adapter implementing `Write` over a locked test sink so `relay_stderr_bounded` can hold the
  /// mutex guard across an entire logical line just as `std::io::stderr().lock()` does.
  // structural: allow — D-8 exception 3: test harness guard for the shared relay and anchor sink.
  #[allow(clippy::disallowed_types)]
  struct LockedSink<T: 'static>(std::sync::MutexGuard<'static, T>);

  impl<T: Write + 'static> Write for LockedSink<T> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
      self.0.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
      self.0.flush()
    }
  }

  /// Single-thread `RefCell` guard implementing `Write` and counting lock acquisitions.
  struct BorrowedSink<'a, T> {
    guard: std::cell::RefMut<'a, T>,
  }

  impl<T: Write> Write for BorrowedSink<'_, T> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
      self.guard.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
      self.guard.flush()
    }
  }

  /// A-944. Do: concurrently relay 16 child lines of 32 KiB+ (fed in 512-byte pipe writes
  /// matching macOS `PIPE_BUF`) through `relay_stderr_bounded` while an anchor thread writes 16
  /// 32 KiB+ lines through `write_formatted`/`write_owned_to`, both locking one shared sink.
  /// Expect: all 32 lines arrive intact with zero interleaving.
  #[test]
  fn relay_stderr_serializes_32kib_lines_with_log_line_without_interleaving() {
    let _gate = counter_gate();
    let (reader, mut writer) = std::io::pipe().unwrap();
    let sink = shared_recording_sink();
    let payload_len = 32_768usize;
    let child_line = format!("CHILD:{}\n", "C".repeat(payload_len - 6));
    let anchor_line = format!("ANCHOR:{}", "A".repeat(payload_len - 7));
    let producer = std::thread::spawn(move || {
      for _ in 0..16 {
        for piece in child_line.as_bytes().chunks(512) {
          writer.write_all(piece).unwrap();
        }
      }
    });
    let relay = std::thread::spawn(move || {
      relay_stderr_bounded(reader, QUEUE_BYTES, || {
        LockedSink(
          sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
      });
    });
    for _ in 0..16 {
      write_formatted(format_args!("{anchor_line}"), |buf| {
        write_owned_to(
          || {
            LockedSink(
              sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
          },
          buf,
        );
      });
    }
    producer.join().unwrap();
    relay.join().unwrap();
    let writes = sink
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .writes
      .clone();
    assert_eq!(writes.len(), 32);
    assert!(
      writes
        .iter()
        .all(|record| is_intact_large_line(record, payload_len)),
      "every relayed and local 32 KiB+ line must arrive intact with zero interleaving"
    );
  }

  /// A-944. Do: feed an overlong newline-less stream (256 bytes under a 100-byte bound), a normal
  /// `\n`-terminated line, an exact-capacity (`99` body + `\n` = `100` bytes) line, and an
  /// unterminated EOF tail into `relay_stderr_bounded`.
  /// Expect: every emitted chunk is a self-contained `\n`-terminated line bounded at <= 100 bytes
  /// with zero lost bytes, exact-capacity lines stay unsplit, the sink lock is acquired once per
  /// emitted line (never held across `Read::read`), and the unterminated EOF remainder flushes
  /// with a trailing `\n`.
  #[test]
  fn relay_stderr_bounds_overlong_input_and_flushes_eof_remainder() {
    let mut input = vec![b'A'; 256];
    input.extend_from_slice(b"short\n");
    input.extend_from_slice(&[b'B'; 99]);
    input.push(b'\n');
    input.extend_from_slice(b"tail");
    let sink = RefCell::new(RecordingSink {
      writes: Vec::new(),
      fail: false,
    });
    let mut acquisitions = 0usize;
    relay_stderr_bounded(std::io::Cursor::new(input), 100, || {
      acquisitions += 1;
      BorrowedSink {
        guard: sink.borrow_mut(),
      }
    });
    let emitted = sink.into_inner().writes;
    assert_eq!(
      (
        acquisitions,
        emitted
          .iter()
          .all(|chunk| chunk.len() <= 100 && chunk.ends_with(b"\n")),
        emitted.iter().map(Vec::len).collect::<Vec<_>>(),
      ),
      (5, true, vec![100, 100, 64, 100, 5]),
      "every emitted line must be <= cap, newline-terminated, and acquire lock once"
    );
    assert_eq!(
      emitted,
      vec![
        [vec![b'A'; 99], b"\n".to_vec()].concat(),
        [vec![b'A'; 99], b"\n".to_vec()].concat(),
        [vec![b'A'; 58], b"short\n".to_vec()].concat(),
        [vec![b'B'; 99], b"\n".to_vec()].concat(),
        b"tail\n".to_vec(),
      ]
    );
  }

  /// A-944. Do: relay lines over a real pipe while the destination sink refuses every write
  /// with `BrokenPipe`.
  /// Expect: the relay keeps draining the child pipe until EOF (so the producer never stalls) and
  /// counts every refused line in `log_lines_refused`.
  #[test]
  fn relay_stderr_keeps_draining_and_counts_refusals_when_sink_fails() {
    let _gate = counter_gate();
    let refused_before = log_lines_refused();
    let (reader, mut writer) = std::io::pipe().unwrap();
    let producer = std::thread::spawn(move || {
      for idx in 0..4 {
        let line = format!("daemon line {idx}: {}\n", "X".repeat(1_024));
        writer.write_all(line.as_bytes()).unwrap();
      }
    });
    let broken = RefCell::new(RecordingSink {
      writes: Vec::new(),
      fail: true,
    });
    relay_stderr_bounded(reader, QUEUE_BYTES, || BorrowedSink {
      guard: broken.borrow_mut(),
    });
    producer.join().unwrap();
    assert_eq!(log_lines_refused().saturating_sub(refused_before), 4);
  }

  /// Sink that appends all written bytes into one byte stream to detect any mid-line interleaving
  /// or missing newline terminators across arbitrary line lengths.
  struct StreamSink {
    bytes: Vec<u8>,
    acquisitions: usize,
  }

  impl Write for StreamSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
      self.bytes.extend_from_slice(buf);
      Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
      Ok(())
    }
  }

  #[allow(clippy::disallowed_types)]
  fn shared_stream_sink() -> &'static std::sync::Mutex<StreamSink> {
    // structural: allow — D-8 exception 3: test harness sink shared by the relay and anchor threads.
    Box::leak(Box::new(std::sync::Mutex::new(StreamSink {
      bytes: Vec::new(),
      acquisitions: 0,
    })))
  }

  /// Feeds 8x65,539-byte, 8x100,000-byte, and 1xexact-65,536-byte unterminated lines into `writer`
  /// in 512-byte pieces to exercise lock release and splitting across `QUEUE_BYTES` boundaries.
  fn write_overlong_child_lines(mut writer: std::io::PipeWriter) {
    let line_65539 = format!("CHILD:{}\n", "C".repeat(65_532));
    assert_eq!(line_65539.len(), 65_539);
    let line_100000 = format!("CHILD:{}\n", "C".repeat(99_993));
    assert_eq!(line_100000.len(), 100_000);
    let eof_exact = format!("EOF:{}", "E".repeat(QUEUE_BYTES - 4));
    assert_eq!(eof_exact.len(), QUEUE_BYTES);
    for _ in 0..8 {
      for piece in line_65539.as_bytes().chunks(512) {
        writer.write_all(piece).unwrap();
      }
      for piece in line_100000.as_bytes().chunks(512) {
        writer.write_all(piece).unwrap();
      }
    }
    for piece in eof_exact.as_bytes().chunks(512) {
      writer.write_all(piece).unwrap();
    }
  }

  /// Validates one `\n`-delimited line from the concurrent overlong-line relay test and appends
  /// non-anchor child chunks to `child_lines`.
  fn check_overlong_line<'a>(
    raw: &'a [u8],
    anchor_count: &mut usize,
    child_lines: &mut Vec<&'a [u8]>,
  ) {
    assert!(
      raw.len() < QUEUE_BYTES,
      "emitted line exceeds QUEUE_BYTES ({} + 1 > {QUEUE_BYTES})",
      raw.len()
    );
    if let Some(fill) = raw.strip_prefix(b"ANCHOR:") {
      assert!(
        fill.len() == 1_024 && fill.iter().all(|byte| *byte == b'A'),
        "corrupted or merged anchor line (len={}, prefix={:?})",
        raw.len(),
        &raw[..raw.len().min(32)]
      );
      *anchor_count += 1;
      return;
    }
    assert!(
      !raw.windows(7).any(|window| window == b"ANCHOR:"),
      "child line merged with anchor bytes (len={}, tail={:?})",
      raw.len(),
      &raw[raw.len().saturating_sub(32)..]
    );
    child_lines.push(raw);
  }

  /// Verifies that every line in `stream` is standalone (zero `ANCHOR` + child merges), all 64
  /// anchor lines arrive intact, every emitted line fits within `QUEUE_BYTES`, and the ordered
  /// child split lines reconstruct every single byte of all 8x65,539, 8x100,000, and 1x65,536
  /// child lines with zero bytes lost.
  fn assert_overlong_stream_intact(stream: &[u8], expected_anchors: usize) {
    assert!(
      stream.ends_with(b"\n"),
      "exact-capacity unterminated EOF line must end with a newline"
    );
    let mut anchor_count = 0usize;
    let mut child_lines: Vec<&[u8]> = Vec::new();
    for raw in stream[..stream.len() - 1].split(|byte| *byte == b'\n') {
      check_overlong_line(raw, &mut anchor_count, &mut child_lines);
    }
    assert_eq!(anchor_count, expected_anchors);
    assert_child_split_lines_lossless(&child_lines);
  }

  /// Checks that the ordered child lines (after separating standalone anchor lines) match the
  /// exact expected `\n`-terminated split chunks for 8x65,539, 8x100,000, and 1x65,536 EOF lines.
  fn assert_child_split_lines_lossless(child_lines: &[&[u8]]) {
    let max_body = QUEUE_BYTES - 1;
    let mut expected: Vec<Vec<u8>> = Vec::new();
    let line_65539 = format!("CHILD:{}", "C".repeat(65_532));
    let line_100000 = format!("CHILD:{}", "C".repeat(99_993));
    let eof_exact = format!("EOF:{}", "E".repeat(QUEUE_BYTES - 4));
    for _ in 0..8 {
      expected.extend(line_65539.as_bytes().chunks(max_body).map(<[u8]>::to_vec));
      expected.extend(line_100000.as_bytes().chunks(max_body).map(<[u8]>::to_vec));
    }
    expected.extend(eof_exact.as_bytes().chunks(max_body).map(<[u8]>::to_vec));
    assert_eq!(child_lines.len(), expected.len());
    for (idx, (got, want)) in child_lines.iter().zip(&expected).enumerate() {
      assert_eq!(
        *got,
        want.as_slice(),
        "child split line {idx} mismatch (got len {}, want len {})",
        got.len(),
        want.len()
      );
    }
  }

  /// A-944. Do: concurrently relay 8x65,539-byte, 8x100,000-byte, and 1xexact-65,536-byte
  /// unterminated child lines over a real pipe in 512-byte writes while an anchor thread writes 64
  /// `ANCHOR:...` lines through `write_formatted`/`write_owned_to` against the same shared sink.
  /// Expect: all 64 `ANCHOR:...` lines arrive intact as standalone lines, zero lines contain
  /// merged `CHILD`/`EOF` + `ANCHOR` bytes, every emitted chunk is `\n`-terminated and `<=
  /// QUEUE_BYTES`, zero child payload bytes are lost, and streaming releases the sink lock per
  /// emitted chunk.
  #[test]
  fn relay_stderr_streams_overlong_lines_losslessly_and_terminates_exact_cap_eof() {
    let _gate = counter_gate();
    let (reader, writer) = std::io::pipe().unwrap();
    let sink = shared_stream_sink();
    let anchor_line = format!("ANCHOR:{}", "A".repeat(1_024));
    let producer = std::thread::spawn(move || write_overlong_child_lines(writer));
    let relay = std::thread::spawn(move || {
      relay_stderr_bounded(reader, QUEUE_BYTES, || {
        let mut guard = sink
          .lock()
          .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.acquisitions += 1;
        LockedSink(guard)
      });
    });
    for _ in 0..64 {
      write_formatted(format_args!("{anchor_line}"), |buf| {
        write_owned_to(
          || {
            LockedSink(
              sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
          },
          buf,
        );
      });
      std::thread::yield_now();
    }
    producer.join().unwrap();
    relay.join().unwrap();

    let (stream, acquisitions) = {
      let guard = sink
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      (guard.bytes.clone(), guard.acquisitions)
    };
    assert!(
      acquisitions > 17,
      "overlong lines must release and reacquire the sink lock per chunk rather than holding across reads (got {acquisitions})"
    );
    assert_overlong_stream_intact(&stream, 64);
  }

  /// A-944. Do: relay two 150,000-byte lines (3 `QUEUE_BYTES` chunks each) into a failing
  /// `BrokenPipe` sink.
  /// Expect: `log_lines_refused` increases by 2 (one per logical line), not 6 (per chunk).
  #[test]
  fn relay_stderr_counts_one_refusal_per_overlong_logical_line() {
    let _gate = counter_gate();
    let refused_before = log_lines_refused();
    let (reader, mut writer) = std::io::pipe().unwrap();
    let producer = std::thread::spawn(move || {
      let line = format!("{}\n", "X".repeat(149_999));
      assert_eq!(line.len(), 150_000);
      writer.write_all(line.as_bytes()).unwrap();
      writer.write_all(line.as_bytes()).unwrap();
    });
    let broken = RefCell::new(RecordingSink {
      writes: Vec::new(),
      fail: true,
    });
    relay_stderr_bounded(reader, QUEUE_BYTES, || BorrowedSink {
      guard: broken.borrow_mut(),
    });
    producer.join().unwrap();
    assert_eq!(log_lines_refused().saturating_sub(refused_before), 2);
  }

  /// Sink wrapper that signals `on_first_write` immediately after the first write completes while
  /// keeping the underlying guard alive until the wrapper is dropped.
  struct NotifyingSink<W> {
    inner: W,
    on_first_write: Option<std::sync::mpsc::Sender<()>>,
  }

  impl<W: Write> Write for NotifyingSink<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
      let written = self.inner.write(buf)?;
      if let Some(tx) = self.on_first_write.take() {
        let _ = tx.send(());
      }
      Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
      self.inner.flush()
    }
  }

  /// A-944. Do: have a child pipe writer emit `QUEUE_BYTES` without `\n` and pause with the pipe
  /// open; once the relay writes that first chunk, have another thread acquire the same sink lock
  /// and write a line before unblocking the writer to finish with `TAIL\n`.
  /// Expect: the second thread acquires the sink lock immediately without deadlocking, and every
  /// byte of both the anchor line and the overlong child line arrives intact.
  #[test]
  fn relay_stderr_releases_sink_lock_while_paused_mid_overlong_line() {
    let _gate = counter_gate();
    let (reader, mut writer) = std::io::pipe().unwrap();
    let sink = shared_stream_sink();
    let (first_tx, first_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let (anchor_tx, anchor_rx) = std::sync::mpsc::channel();

    let producer = std::thread::spawn(move || {
      writer.write_all(&vec![b'X'; QUEUE_BYTES]).unwrap();
      let _ = resume_rx.recv();
      writer.write_all(b"TAIL\n").unwrap();
    });
    let mut notify = Some(first_tx);
    let relay = std::thread::spawn(move || {
      relay_stderr_bounded(reader, QUEUE_BYTES, move || NotifyingSink {
        inner: LockedSink(
          sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        ),
        on_first_write: notify.take(),
      });
    });

    first_rx
      .recv_timeout(ROUTED_WAIT)
      .expect("relay must emit the first QUEUE_BYTES chunk");
    let anchor = std::thread::spawn(move || {
      write_owned_to(
        || {
          LockedSink(
            sink
              .lock()
              .unwrap_or_else(std::sync::PoisonError::into_inner),
          )
        },
        "ANCHOR:unblocked".to_owned(),
      );
      let _ = anchor_tx.send(());
    });
    let acquired = anchor_rx.recv_timeout(ROUTED_WAIT);
    let _ = resume_tx.send(());
    producer.join().unwrap();
    relay.join().unwrap();
    anchor.join().unwrap();

    assert!(
      acquired.is_ok(),
      "anchor thread deadlocked on sink lock while child paused mid-overlong line"
    );
    let stream = sink
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .bytes
      .clone();
    let expected = [
      vec![b'X'; QUEUE_BYTES - 1],
      b"\nANCHOR:unblocked\nXTAIL\n".to_vec(),
    ]
    .concat();
    assert_eq!(stream, expected);
  }

  /// A-944. Do: construct `LineRelay::new(QUEUE_BYTES, ...)` and feed a full `QUEUE_BYTES`-byte
  /// newline-less chunk (triggering an overlong split with synthetic `\n`) followed by an exact
  /// `QUEUE_BYTES`-byte `\n`-terminated line and an EOF remainder.
  /// Expect: every emitted record stays bounded at `<= QUEUE_BYTES` and ends with `\n`, and the
  /// line buffer never grows past `QUEUE_BYTES`.
  #[test]
  fn line_relay_preallocates_cap_and_never_grows_past_queue_bytes() {
    let sink = RefCell::new(RecordingSink {
      writes: Vec::new(),
      fail: false,
    });
    let mut relay = LineRelay::new(QUEUE_BYTES, |bytes: &[u8]| {
      write_or_refuse(&mut *sink.borrow_mut(), bytes)
    });
    assert!(relay.line.capacity() <= QUEUE_BYTES);
    relay.feed(&vec![b'A'; QUEUE_BYTES]);
    assert!(relay.line.capacity() <= QUEUE_BYTES);
    relay.feed(&vec![b'B'; QUEUE_BYTES - 2]);
    relay.feed(b"\n");
    assert!(relay.line.capacity() <= QUEUE_BYTES);
    relay.feed(&vec![b'C'; QUEUE_BYTES - 1]);
    assert!(relay.line.capacity() <= QUEUE_BYTES);
    relay.finish();
    let writes = sink.into_inner().writes;
    assert_eq!(writes.len(), 3);
    assert!(
      writes
        .iter()
        .all(|w| w.len() == QUEUE_BYTES && w.ends_with(b"\n"))
    );
  }

  /// A-944. Do: split overlong UTF-8 lines where 2-byte (`é`), 3-byte (`€`), and 4-byte (`😀`)
  /// characters straddle the `max_body` split offset — both within a single `feed` call and across
  /// two consecutive `feed` calls (so the lead byte sits in the buffered prefix) — then feed
  /// arbitrary non-UTF-8 continuation bytes and tiny `MIN_LINE_BYTES` capacity.
  /// Expect: every valid-UTF-8 split chunk decodes cleanly as UTF-8, is `<= cap` and `\n`-terminated,
  /// and concatenating the chunks (stripping synthetic `\n`) reconstructs the exact original string;
  /// binary and tiny-capacity inputs terminate with zero lost bytes.
  #[test]
  fn line_relay_splits_overlong_utf8_on_char_boundaries_and_always_progresses() {
    for (cap, text) in [
      (10usize, format!("{}étail", "a".repeat(8))),
      (10usize, format!("{}€tail", "a".repeat(7))),
      (10usize, format!("{}€tail", "a".repeat(8))),
      (10usize, format!("{}😀tail", "a".repeat(6))),
      (10usize, format!("{}😀tail", "a".repeat(7))),
      (10usize, format!("{}😀tail", "a".repeat(8))),
    ] {
      for split_feed_at in [text.len(), 7, 8, 9] {
        let mut emitted: Vec<Vec<u8>> = Vec::new();
        let mut relay = LineRelay::new(cap, |bytes: &[u8]| {
          emitted.push(bytes.to_vec());
          true
        });
        let at = split_feed_at.min(text.len());
        relay.feed(&text.as_bytes()[..at]);
        relay.feed(&text.as_bytes()[at..]);
        relay.finish();
        assert!(emitted.len() >= 2, "must split overlong UTF-8 line");
        let mut reconstructed = String::new();
        for chunk in &emitted {
          assert!(chunk.len() <= cap && chunk.ends_with(b"\n"));
          let body = std::str::from_utf8(&chunk[..chunk.len() - 1])
            .expect("UTF-8 split chunk must stay valid UTF-8");
          reconstructed.push_str(body);
        }
        assert_eq!(reconstructed, text);
      }
    }

    // Binary continuation bytes and `MIN_LINE_BYTES` must still make forward progress losslessly.
    let mut binary_out = Vec::new();
    let mut binary_relay = LineRelay::new(MIN_LINE_BYTES, |bytes: &[u8]| {
      binary_out.extend_from_slice(&bytes[..bytes.len() - 1]);
      true
    });
    let raw = [0xE2, 0x82, 0xAC, 0x80, 0x80, 0x80, 0x80];
    binary_relay.feed(&raw);
    binary_relay.finish();
    assert_eq!(binary_out, raw);
  }

  /// Reader that yields one slice, then fails with a non-`EINTR` I/O error.
  struct FailingAfterSlice {
    slice: Option<Vec<u8>>,
  }

  impl std::io::Read for FailingAfterSlice {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
      if let Some(bytes) = self.slice.take() {
        let count = bytes.len().min(buf.len());
        buf[..count].copy_from_slice(&bytes[..count]);
        return Ok(count);
      }
      Err(std::io::Error::other("simulated pipe read failure"))
    }
  }

  /// A-944. Do: relay a reader that yields an unterminated partial line and then returns a
  /// non-`EINTR` read error.
  /// Expect: the partial line is flushed with `\n` and one diagnostic line naming the read error
  /// is emitted instead of silently dropping the read end.
  #[test]
  fn relay_stderr_logs_non_eintr_read_errors_once_before_leaving() {
    let sink = RefCell::new(RecordingSink {
      writes: Vec::new(),
      fail: false,
    });
    relay_stderr_bounded(
      FailingAfterSlice {
        slice: Some(b"partial-before-error".to_vec()),
      },
      QUEUE_BYTES,
      || BorrowedSink {
        guard: sink.borrow_mut(),
      },
    );
    let writes = sink.into_inner().writes;
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0], b"partial-before-error\n");
    let diag = std::str::from_utf8(&writes[1]).unwrap();
    assert!(
      diag.contains("daemon stderr relay read failed")
        && diag.contains("simulated pipe read failure"),
      "diagnostic must report the non-EINTR read failure: {diag:?}"
    );
  }

  /// A-944. Do: install nested scoped routes with `LogRoute::install_scoped`, inspect
  /// `LogRoute::current_route()`, write lines, and drop the guards in LIFO order.
  /// Expect: inner lines route to the inner writer, dropping the inner guard restores the outer
  /// route, and dropping the outer guard releases the thread-local sender so `LogWriter::stop`
  /// joins immediately without timing out.
  #[test]
  fn scoped_log_route_restores_prior_route_and_releases_writer_for_stop() {
    let (outer_tx, outer_rx) = channel::<Vec<u8>>();
    let (inner_tx, inner_rx) = channel::<Vec<u8>>();
    let mut outer = LogWriter::start_with_sink(QUEUE_BYTES, move |b| {
      let _ = outer_tx.send(b);
    })
    .unwrap();
    let mut inner = LogWriter::start_with_sink(QUEUE_BYTES, move |b| {
      let _ = inner_tx.send(b);
    })
    .unwrap();

    assert!(LogRoute::current_route().is_none());
    {
      let _outer_guard = outer.route().unwrap().install_scoped();
      assert!(LogRoute::current_route().is_some());
      crate::log_line!("outer-before");
      {
        let _inner_guard = inner.route().unwrap().install_scoped();
        crate::log_line!("inner-only");
      }
      assert!(LogRoute::current_route().is_some());
      crate::log_line!("outer-after");
    }
    assert!(LogRoute::current_route().is_none());

    assert!(inner.stop(ROUTED_WAIT));
    assert!(outer.stop(ROUTED_WAIT));
    let inner_lines: Vec<Vec<u8>> = inner_rx.try_iter().collect();
    let outer_lines: Vec<Vec<u8>> = outer_rx.try_iter().collect();
    assert_eq!(inner_lines, vec![b"inner-only\n".to_vec()]);
    assert_eq!(
      outer_lines,
      vec![b"outer-before\n".to_vec(), b"outer-after\n".to_vec()]
    );
  }

  /// A-944. Do: (1) relay a multi-queue burst (> 4x queue capacity) over a live `LogWriter`
  /// through `StderrRelay` (and `relay_routed_reader`) to prove `register_relay_wake` backpressure
  /// loses zero bytes; (2) stall a `LogWriter` sink on a channel, fill its queue from a pipe whose
  /// write end remains open (simulating a grandchild + stalled stderr simultaneously), and stop
  /// `StderrRelay` while the sink is still blocked.
  /// Expect: (1) every burst line arrives intact with zero refusals; (2) stopping `StderrRelay`
  /// returns immediately while the sink is still blocked, closes the pipe's read end (`BrokenPipe`
  /// to late writers), counts refusals non-blockingly, and unblocking the sink allows `LogWriter::stop`
  /// to finish cleanly.
  #[test]
  fn stderr_relay_delivers_burst_losslessly_on_live_sink_and_exits_immediately_on_stalled_sink() {
    let _gate = counter_gate();
    let refused_before = log_lines_refused();

    // (1) Live sink with small capacity (256 B) and a 64 x 64 B = 4 KiB burst (16x queue cap).
    let (live_tx, live_rx) = channel::<Vec<u8>>();
    let mut live_writer = LogWriter::start_with_sink(256, move |b| {
      let _ = live_tx.send(b);
    })
    .unwrap();
    let (reader, mut writer) = std::io::pipe().unwrap();
    let relay = {
      #[cfg(unix)]
      {
        StderrRelay::spawn(reader.into(), live_writer.route().unwrap()).unwrap()
      }
      #[cfg(windows)]
      {
        StderrRelay::spawn(reader, live_writer.route().unwrap()).unwrap()
      }
    };
    let expected: Vec<Vec<u8>> = (0..64)
      .map(|idx| format!("LIVE:{idx:02}:{}\n", "L".repeat(55)).into_bytes())
      .collect();
    let producer = {
      let lines = expected.clone();
      std::thread::spawn(move || {
        for line in lines {
          writer.write_all(&line).unwrap();
        }
      })
    };
    producer.join().unwrap();
    // Wait until all 64 lines arrive before stopping so we exercise pure live backpressure.
    let mut got = Vec::with_capacity(expected.len());
    for _ in 0..expected.len() {
      got.push(live_rx.recv_timeout(ROUTED_WAIT).unwrap());
    }
    drop(relay);
    assert!(live_writer.stop(ROUTED_WAIT));
    assert_eq!(got, expected);
    assert_eq!(log_lines_refused(), refused_before);

    // (2) Stalled sink + open pipe write end (grandchild + full anchor stderr simultaneously).
    let (entered_tx, entered_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();
    let mut first = true;
    let mut stalled_writer = LogWriter::start_with_sink(256, move |_b| {
      if first {
        first = false;
        let _ = entered_tx.send(());
        let _ = release_rx.recv();
      }
    })
    .unwrap();
    let (stalled_reader, mut stalled_pipe_writer) = std::io::pipe().unwrap();
    let stalled_relay = {
      #[cfg(unix)]
      {
        StderrRelay::spawn(stalled_reader.into(), stalled_writer.route().unwrap()).unwrap()
      }
      #[cfg(windows)]
      {
        StderrRelay::spawn(stalled_reader, stalled_writer.route().unwrap()).unwrap()
      }
    };
    // Write enough lines to block `slates-log` inside the sink AND fill its 256 B queue so the
    // relay parks on `wake_rx.recv()`, while keeping `stalled_pipe_writer` open.
    for idx in 0..16 {
      let line = format!("STALL:{idx:02}:{}\n", "S".repeat(50));
      stalled_pipe_writer.write_all(line.as_bytes()).unwrap();
    }
    entered_rx
      .recv_timeout(ROUTED_WAIT)
      .expect("writer thread must enter the stalled sink");

    let (stopped_tx, stopped_rx) = channel::<()>();
    let stopper = std::thread::spawn(move || {
      #[cfg(unix)]
      stalled_relay.stop();
      #[cfg(windows)]
      {
        let mut r = stalled_relay;
        r.signal_stop();
        drop(r);
      }
      let _ = stopped_tx.send(());
    });
    assert!(
      stopped_rx.recv_timeout(ROUTED_WAIT).is_ok(),
      "stopping StderrRelay must not block on a stalled sink or open child pipe"
    );
    stopper.join().unwrap();

    #[cfg(unix)]
    {
      // Read end must already be closed once `StderrRelay::stop` returns.
      let err = stalled_pipe_writer
        .write_all(b"after-stop\n")
        .expect_err("writing to a stopped Unix relay pipe must return BrokenPipe");
      assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }
    drop(stalled_pipe_writer);
    let _ = release_tx.send(());
    assert!(stalled_writer.stop(ROUTED_WAIT));
    assert!(
      log_lines_refused() > refused_before,
      "refused lines during stalled stop drain must be counted in log_lines_refused"
    );
  }

  /// Infinite flooding reader simulating a hostile descendant writing without stopping.
  struct EndlessFlood {
    bytes_read: usize,
  }

  impl std::io::Read for EndlessFlood {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
      let line = b"FLOOD_LINE_0123456789\n";
      let count = buf.len().min(line.len());
      buf[..count].copy_from_slice(&line[..count]);
      self.bytes_read += count;
      Ok(count)
    }
  }

  /// A-944. Do: drive the blocking routed reader (`relay_routed_reader`, used on Windows) against
  /// an infinite flooding reader after stop is signaled.
  /// Expect: post-stop draining stops once `QUEUE_BYTES` have been drained rather than spinning
  /// forever on the flooding descendant.
  #[test]
  fn relay_routed_reader_caps_post_stop_drain_to_queue_bytes() {
    let (tx, rx) = channel::<Vec<u8>>();
    let mut writer = LogWriter::start_with_sink(QUEUE_BYTES, move |b| {
      let _ = tx.send(b);
    })
    .unwrap();
    let (stop_tx, stop_rx) = channel::<()>();
    let (wake_tx, wake_rx) = sync_channel::<()>(RELAY_WAKE_SLOTS);
    let route = writer.route().unwrap();
    assert!(route.register_relay_wake(wake_tx));
    drop(stop_tx);
    let mut flood = EndlessFlood { bytes_read: 0 };
    relay_routed_reader(
      &mut flood,
      RouteEmitter::new(route, wake_rx, WakeRegistration::Registered, stop_rx),
    );
    assert!(writer.stop(ROUTED_WAIT));
    assert_eq!(flood.bytes_read, QUEUE_BYTES);
    assert!(rx.try_iter().next().is_some());
  }

  fn spawn_test_relay(reader: std::io::PipeReader, route: LogRoute) -> StderrRelay {
    #[cfg(unix)]
    {
      StderrRelay::spawn(reader.into(), route).unwrap()
    }
    #[cfg(windows)]
    {
      StderrRelay::spawn(reader, route).unwrap()
    }
  }

  fn stop_test_relay(relay: StderrRelay) {
    #[cfg(unix)]
    {
      relay.stop();
    }
    #[cfg(windows)]
    {
      let mut relay = relay;
      assert!(relay.join_timeout(ROUTED_WAIT));
    }
  }

  /// A-944 (R2 B1). Do: stop `StderrRelay` immediately after a daemon finishes writing a crash
  /// burst (> 40x queue capacity) while `LogWriter`'s sink is live but slow (`2 ms` per write,
  /// well under `STOP_PROGRESS_WINDOW`).
  /// Expect: `RelayMode::Stopping` observes live progress and delivers 100% of burst lines in
  /// order with zero refusals.
  #[test]
  fn stderr_relay_stopping_drains_live_slow_sink_losslessly() {
    let _gate = counter_gate();
    let refused_before = log_lines_refused();
    let (live_tx, live_rx) = channel::<Vec<u8>>();
    let mut writer = LogWriter::start_with_sink(256, move |bytes| {
      std::thread::park_timeout(std::time::Duration::from_millis(2));
      let _ = live_tx.send(bytes);
    })
    .unwrap();
    let (reader, mut pipe_writer) = std::io::pipe().unwrap();
    let relay = spawn_test_relay(reader, writer.route().unwrap());
    let expected: Vec<Vec<u8>> = (0..128)
      .map(|idx| format!("CRASH:{idx:03}:{}\n", "C".repeat(53)).into_bytes())
      .collect();
    let producer = {
      let lines = expected.clone();
      std::thread::spawn(move || {
        for line in lines {
          pipe_writer.write_all(&line).unwrap();
        }
      })
    };
    producer.join().unwrap();
    // Stop immediately while the slow live sink is still actively draining the queue.
    stop_test_relay(relay);
    assert!(writer.stop(ROUTED_WAIT));
    let got: Vec<Vec<u8>> = live_rx.try_iter().collect();
    assert_eq!(got, expected);
    assert_eq!(log_lines_refused(), refused_before);
  }

  /// A-944 (R2 B2). Do: attach two concurrent `StderrRelay`s to the same `LogRoute`, hold
  /// `slates-log` on the first write until both relays hit `QueueReject::Full`, then release the
  /// sink.
  /// Expect: both relays wake without deadlock and deliver 100% of their lines with zero refusals.
  #[test]
  fn shared_log_route_wakes_multiple_concurrent_relays_without_deadlock() {
    let _gate = counter_gate();
    let refused_before = log_lines_refused();
    let (entered_tx, entered_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();
    let (out_tx, out_rx) = channel::<Vec<u8>>();
    let mut first = true;
    let mut writer = LogWriter::start_with_sink(512, move |bytes| {
      if first {
        first = false;
        let _ = entered_tx.send(());
        let _ = release_rx.recv();
      }
      let _ = out_tx.send(bytes);
    })
    .unwrap();
    let route = writer.route().unwrap();
    let (r1, mut w1) = std::io::pipe().unwrap();
    let (r2, mut w2) = std::io::pipe().unwrap();
    let relay1 = spawn_test_relay(r1, route.clone());
    let relay2 = spawn_test_relay(r2, route);
    let p1 = std::thread::spawn(move || {
      for idx in 0..32 {
        let line = format!("R1:{idx:02}:{}\n", "1".repeat(57));
        w1.write_all(line.as_bytes()).unwrap();
      }
    });
    let p2 = std::thread::spawn(move || {
      for idx in 0..32 {
        let line = format!("R2:{idx:02}:{}\n", "2".repeat(57));
        w2.write_all(line.as_bytes()).unwrap();
      }
    });
    entered_rx
      .recv_timeout(ROUTED_WAIT)
      .expect("slates-log must enter the held first write");
    std::thread::park_timeout(std::time::Duration::from_millis(20));
    let _ = release_tx.send(());
    p1.join().unwrap();
    p2.join().unwrap();
    let mut r1_seen = 0usize;
    let mut r2_seen = 0usize;
    for _ in 0..64 {
      let line = out_rx
        .recv_timeout(ROUTED_WAIT)
        .expect("both relays sharing one LogRoute must wake and deliver all lines");
      if line.starts_with(b"R1:") {
        r1_seen += 1;
      } else if line.starts_with(b"R2:") {
        r2_seen += 1;
      }
    }
    stop_test_relay(relay1);
    stop_test_relay(relay2);
    assert!(writer.stop(ROUTED_WAIT));
    assert_eq!((r1_seen, r2_seen), (32, 32));
    assert_eq!(log_lines_refused(), refused_before);
  }

  fn register_ephemeral_wakes(route: &LogRoute, attempts: usize) -> (usize, usize) {
    let mut accepted = 0usize;
    let mut rejected = 0usize;
    for _ in 0..attempts {
      let (tx, _rx) = sync_channel::<()>(RELAY_WAKE_SLOTS);
      if route.register_relay_wake(tx) {
        accepted += 1;
      } else {
        rejected += 1;
      }
    }
    (accepted, rejected)
  }

  /// A-944 (R2 B3). Do: block `slates-log` inside its sink, call `register_relay_wake`
  /// `MAX_WAKE_REGISTRATIONS * 4` times (dropping each receiver), then unblock `slates-log` and
  /// drain one line.
  /// Expect: exactly the first `MAX_WAKE_REGISTRATIONS` registrations succeed, all excess calls
  /// return `false` without growing queues, and after draining dead receivers are pruned so new
  /// registrations succeed again.
  #[test]
  fn register_relay_wake_bounds_slots_and_reclaims_disconnected_receivers() {
    let (entered_tx, entered_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();
    let (out_tx, out_rx) = channel::<Vec<u8>>();
    let mut first = true;
    let mut writer = LogWriter::start_with_sink(256, move |bytes| {
      if first {
        first = false;
        let _ = entered_tx.send(());
        let _ = release_rx.recv();
      }
      let _ = out_tx.send(bytes);
    })
    .unwrap();
    let route = writer.route().unwrap();
    assert!(route.send_bytes(b"block-writer\n".to_vec()));
    entered_rx
      .recv_timeout(ROUTED_WAIT)
      .expect("slates-log must block inside first sink write");
    let (accepted, rejected) = register_ephemeral_wakes(&route, MAX_WAKE_REGISTRATIONS * 4);
    assert_eq!(
      (
        accepted,
        rejected,
        route.queued.wake_slots.load(Ordering::Acquire),
      ),
      (
        MAX_WAKE_REGISTRATIONS,
        MAX_WAKE_REGISTRATIONS * 3,
        MAX_WAKE_REGISTRATIONS,
      ),
    );

    let _ = release_tx.send(());
    assert!(route.send_bytes(b"prune-dead-wakes\n".to_vec()));
    assert_eq!(
      [
        out_rx.recv_timeout(ROUTED_WAIT).unwrap(),
        out_rx.recv_timeout(ROUTED_WAIT).unwrap(),
      ],
      [b"block-writer\n".to_vec(), b"prune-dead-wakes\n".to_vec()],
    );
    let (fresh_tx, _fresh_rx) = sync_channel::<()>(RELAY_WAKE_SLOTS);
    assert!(
      route.register_relay_wake(fresh_tx),
      "disconnected wake slots must be reclaimed after draining"
    );
    drop(route);
    assert!(writer.stop(ROUTED_WAIT));
  }

  /// A-944 (R2 P3). Do: flood a `StderrRelay` continuously against a live `LogWriter` while
  /// logging 200 routed `ANCHOR-DIAGNOSTIC` lines via `log_line!`.
  /// Expect: `relay_capacity` reserves `QUEUE_BYTES / ANCHOR_RESERVE_DIVISOR` bytes exclusively
  /// for direct routed logs so 0 anchor lines are refused and all 200 arrive intact.
  #[test]
  fn flooding_stderr_relay_never_starves_routed_anchor_log_lines() {
    let _gate = counter_gate();
    let refused_before = log_lines_refused();
    let (anchor_tx, anchor_rx) = channel::<Vec<u8>>();
    let (daemon_seen_tx, daemon_seen_rx) = channel::<()>();
    let mut seen_daemon = false;
    let mut writer = LogWriter::start_with_sink(QUEUE_BYTES, move |bytes| {
      if bytes.starts_with(b"ANCHOR-DIAGNOSTIC ") {
        let _ = anchor_tx.send(bytes);
      } else if !seen_daemon {
        seen_daemon = true;
        let _ = daemon_seen_tx.send(());
      }
    })
    .unwrap();
    let guard = writer.route().unwrap().install_scoped();
    let (reader, mut flood_end) = std::io::pipe().unwrap();
    let relay = spawn_test_relay(reader, LogRoute::current_route().unwrap());
    let (stop_tx, stop_rx) = channel::<()>();
    let flood = std::thread::spawn(move || {
      let line = format!("DAEMON {}\n", "d".repeat(112));
      while matches!(stop_rx.try_recv(), Err(TryRecvError::Empty)) {
        if flood_end.write_all(line.as_bytes()).is_err() {
          break;
        }
      }
    });
    daemon_seen_rx
      .recv_timeout(ROUTED_WAIT)
      .expect("flooding relay must be actively feeding LogWriter");
    for idx in 0..200 {
      crate::log_line!("ANCHOR-DIAGNOSTIC {idx}");
      std::thread::park_timeout(std::time::Duration::from_millis(1));
    }
    let anchor_refused = log_lines_refused().saturating_sub(refused_before);
    let _ = stop_tx.send(());
    stop_test_relay(relay);
    flood.join().unwrap();
    drop(guard);
    assert!(writer.stop(ROUTED_WAIT));
    let anchor_lines: Vec<Vec<u8>> = anchor_rx.try_iter().collect();
    assert_eq!(anchor_refused, 0);
    assert_eq!(anchor_lines.len(), 200);
  }

  /// A-944 (R2 P4). Do: install an outer scoped route, attempt `install_scoped` for an inner route
  /// while `ROUTE` is immutably borrowed (so installation cannot happen), release the borrow, and
  /// drop the failed guard.
  /// Expect: dropping the uninstalled guard is a no-op and leaves the outer route installed.
  #[test]
  fn route_guard_drop_is_noop_when_install_scoped_could_not_borrow_tls() {
    let (outer_tx, outer_rx) = channel::<Vec<u8>>();
    let (inner_tx, inner_rx) = channel::<Vec<u8>>();
    let mut outer = LogWriter::start_with_sink(QUEUE_BYTES, move |bytes| {
      let _ = outer_tx.send(bytes);
    })
    .unwrap();
    let mut inner = LogWriter::start_with_sink(QUEUE_BYTES, move |bytes| {
      let _ = inner_tx.send(bytes);
    })
    .unwrap();
    let outer_guard = outer.route().unwrap().install_scoped();
    let inner_route = inner.route().unwrap();
    let failed_guard = ROUTE.with(|slot| {
      let _borrowed = slot.borrow();
      inner_route.install_scoped()
    });
    // Drop AFTER `_borrowed` ends so `RouteGuard::drop` can borrow `ROUTE` mutably.
    drop(failed_guard);
    assert!(LogRoute::current_route().is_some());
    crate::log_line!("still-routed-to-outer");
    drop(outer_guard);
    assert!(inner.stop(ROUTED_WAIT));
    assert!(outer.stop(ROUTED_WAIT));
    assert_eq!(
      outer_rx.try_iter().collect::<Vec<_>>(),
      vec![b"still-routed-to-outer\n".to_vec()]
    );
    assert!(inner_rx.try_iter().next().is_none());
  }

  /// A-944 (R2 P4). Do: exercise the real production pipeline (`LogWriter::start_with_sink` +
  /// `StderrRelay::spawn` + `LogRoute::install_scoped` + `log_line!`) with 16 concurrent 32 KiB
  /// child lines fed in 512-byte pipe chunks and 16 concurrent 32 KiB anchor lines.
  /// Expect: all 32 records arrive intact with zero interleaving and zero refusals.
  #[test]
  fn production_log_writer_and_stderr_relay_serialize_32kib_lines_with_log_line() {
    let _gate = counter_gate();
    let refused_before = log_lines_refused();
    let (out_tx, out_rx) = channel::<Vec<u8>>();
    let mut writer = LogWriter::start_with_sink(QUEUE_BYTES * 4, move |bytes| {
      let _ = out_tx.send(bytes);
    })
    .unwrap();
    let guard = writer.route().unwrap().install_scoped();
    let (reader, mut pipe_writer) = std::io::pipe().unwrap();
    let relay = spawn_test_relay(reader, LogRoute::current_route().unwrap());
    let payload_len = 32_768usize;
    let child_line = format!("CHILD:{}\n", "C".repeat(payload_len - 6));
    let anchor_line = format!("ANCHOR:{}", "A".repeat(payload_len - 7));
    let producer = std::thread::spawn(move || {
      for _ in 0..16 {
        for piece in child_line.as_bytes().chunks(512) {
          pipe_writer.write_all(piece).unwrap();
        }
      }
    });
    for _ in 0..16 {
      crate::log_line!("{anchor_line}");
      std::thread::yield_now();
    }
    producer.join().unwrap();
    let mut records = Vec::with_capacity(32);
    for _ in 0..32 {
      records.push(out_rx.recv_timeout(ROUTED_WAIT).unwrap());
    }
    stop_test_relay(relay);
    drop(guard);
    assert!(writer.stop(ROUTED_WAIT));
    assert_eq!(log_lines_refused(), refused_before);
    assert!(
      records
        .iter()
        .all(|record| is_intact_large_line(record, payload_len)),
      "every production-routed 32 KiB+ line must arrive intact with zero interleaving"
    );
  }

  /// Starts a gated `LogWriter` whose first write signals `entered` and blocks on `release` before
  /// forwarding every written line to `out`.
  fn start_gated_log_writer(
    capacity: usize,
  ) -> (LogWriter, Receiver<()>, Sender<()>, Receiver<Vec<u8>>) {
    let (entered_tx, entered_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();
    let (out_tx, out_rx) = channel::<Vec<u8>>();
    let mut first = true;
    let writer = LogWriter::start_with_sink(capacity, move |bytes| {
      if first {
        first = false;
        let _ = entered_tx.send(());
        let _ = release_rx.recv();
      }
      let _ = out_tx.send(bytes);
    })
    .unwrap();
    (writer, entered_rx, release_tx, out_rx)
  }

  fn prepare_saturated_pending_emitter(
    route: &LogRoute,
    entered_rx: &Receiver<()>,
    capacity: usize,
  ) -> (RouteEmitter, Sender<()>, Vec<u8>) {
    assert!(route.send_bytes(b"block-first\n".to_vec()));
    entered_rx
      .recv_timeout(ROUTED_WAIT)
      .expect("slates-log must block inside first sink write");
    let (accepted, _) = register_ephemeral_wakes(route, MAX_WAKE_REGISTRATIONS);
    assert_eq!(accepted, MAX_WAKE_REGISTRATIONS);

    let filler = vec![b'F'; relay_capacity(capacity)];
    assert!(route.try_send_relay_bytes(filler.clone()).is_ok());

    let (stop_tx, stop_rx) = channel::<()>();
    let (wake_tx, wake_rx) = sync_channel::<()>(RELAY_WAKE_SLOTS);
    assert!(!route.register_relay_wake(wake_tx.clone()));
    let emitter = RouteEmitter::new(
      route.clone(),
      wake_rx,
      WakeRegistration::Pending(wake_tx),
      stop_rx,
    );
    (emitter, stop_tx, filler)
  }

  fn verify_pending_emitter_rechecks_after_registration(
    route: &LogRoute,
    release_tx: &Sender<()>,
    out_rx: &Receiver<Vec<u8>>,
    mut emitter: RouteEmitter,
    filler: &[u8],
  ) {
    let _ = release_tx.send(());
    assert_eq!(out_rx.recv_timeout(ROUTED_WAIT).unwrap(), b"block-first\n");
    assert_eq!(out_rx.recv_timeout(ROUTED_WAIT).unwrap(), filler);
    while route.written_count() < 2 {
      std::thread::yield_now();
    }

    let (woke_tx, woke_rx) = channel::<bool>();
    let waiter = std::thread::spawn(move || {
      let ok = emitter.wait_live();
      let sent = ok && emitter.emit(b"after-pending\n");
      let _ = woke_tx.send(sent);
    });
    let sent = woke_rx
      .recv_timeout(std::time::Duration::from_secs(2))
      .expect("Pending -> Registered transition must re-check queue room instead of deadlocking");
    waiter.join().unwrap();
    assert!(sent);
    assert_eq!(
      out_rx.recv_timeout(ROUTED_WAIT).unwrap(),
      b"after-pending\n"
    );
  }

  fn verify_pending_relay_delivers_after_slot_reclaim(
    route: &LogRoute,
    out_rx: &Receiver<Vec<u8>>,
  ) {
    let (reader, mut pipe_writer) = std::io::pipe().unwrap();
    let _ = register_ephemeral_wakes(route, MAX_WAKE_REGISTRATIONS);
    let relay = spawn_test_relay(reader, route.clone());
    assert!(route.send_bytes(b"prune-slots\n".to_vec()));
    assert_eq!(out_rx.recv_timeout(ROUTED_WAIT).unwrap(), b"prune-slots\n");
    for idx in 0..16 {
      let line = format!("PENDING-RELAY:{idx:02}:{}\n", "P".repeat(44));
      pipe_writer.write_all(line.as_bytes()).unwrap();
    }
    drop(pipe_writer);
    for idx in 0..16 {
      let got = out_rx.recv_timeout(ROUTED_WAIT).unwrap();
      assert!(got.starts_with(format!("PENDING-RELAY:{idx:02}:").as_bytes()));
    }
    stop_test_relay(relay);
  }

  /// A-944 (R3 B1). Do: saturate `wake_slots` to `MAX_WAKE_REGISTRATIONS`, fill the relay queue
  /// while `slates-log` is blocked on its first write, create a `Pending` `RouteEmitter` whose
  /// send hits `QueueReject::Full`, then release `slates-log` so it prunes dead wakes, drains the
  /// queue to zero, and parks before invoking `wait_live()`; also drive an end-to-end `Pending`
  /// `StderrRelay` through saturation and recovery.
  /// Expect: `Pending -> Registered` immediately re-checks queue room without deadlocking in
  /// `wake_rx.recv()`, and every subsequent line arrives promptly with zero refusals.
  #[test]
  fn pending_relay_rechecks_queue_after_registration_without_deadlock() {
    let _gate = counter_gate();
    let refused_before = log_lines_refused();
    let (mut writer, entered_rx, release_tx, out_rx) = start_gated_log_writer(256);
    let route = writer.route().unwrap();
    let (emitter, stop_tx, filler) = prepare_saturated_pending_emitter(&route, &entered_rx, 256);
    assert!(matches!(
      emitter
        .route
        .try_send_relay_bytes(b"after-pending\n".to_vec()),
      Err((_, QueueReject::Full))
    ));
    verify_pending_emitter_rechecks_after_registration(
      &route,
      &release_tx,
      &out_rx,
      emitter,
      &filler,
    );
    drop(stop_tx);
    verify_pending_relay_delivers_after_slot_reclaim(&route, &out_rx);
    drop(route);
    assert!(writer.stop(ROUTED_WAIT));
    assert_eq!(log_lines_refused(), refused_before);
  }

  /// A-944 (R3 P3). Do: drive `StderrRelay` against a real `LogWriter` whose sink is slow-but-live
  /// (30 ms per write, well under `STOP_PROGRESS_WINDOW` = 100 ms so `written` advances every beat)
  /// while a flooding producer keeps the pipe full, then stop the relay.
  /// Expect: `StderrRelay::stop` finishes within `STOP_DRAIN_BUDGET + 250 ms` (well under 1 s)
  /// instead of blocking for tens of seconds, makes live progress before stalling, and counts
  /// refused excess lines cleanly.
  #[test]
  fn stderr_relay_stop_respects_stop_drain_budget_on_slow_live_sink() {
    let _gate = counter_gate();
    let refused_before = log_lines_refused();
    let (second_tx, second_rx) = channel::<()>();
    let (fast_tx, fast_rx) = channel::<()>();
    let mut writes = 0usize;
    let mut writer = LogWriter::start_with_sink(256, move |_bytes| {
      writes += 1;
      if writes == 2 {
        let _ = second_tx.send(());
      }
      if matches!(fast_rx.try_recv(), Err(TryRecvError::Empty)) {
        std::thread::park_timeout(std::time::Duration::from_millis(30));
      }
    })
    .unwrap();
    let route = writer.route().unwrap();
    let (reader, mut flood_end) = std::io::pipe().unwrap();
    let relay = spawn_test_relay(reader, route.clone());
    let flood = std::thread::spawn(move || {
      let line = format!("SLOW-LIVE:{}\n", "S".repeat(53));
      while flood_end.write_all(line.as_bytes()).is_ok() {}
    });
    second_rx
      .recv_timeout(ROUTED_WAIT)
      .expect("slow-but-live sink must be actively draining before stop");

    let written_before_stop = route.written_count();
    let began = std::time::Instant::now();
    stop_test_relay(relay);
    let took = began.elapsed();
    let written_after_stop = route.written_count();
    let refused = log_lines_refused().saturating_sub(refused_before);

    drop(fast_tx);
    flood.join().unwrap();
    drop(route);
    assert!(writer.stop(ROUTED_WAIT));
    let budget_ceiling = STOP_DRAIN_BUDGET + std::time::Duration::from_millis(250);
    assert!(
      took <= budget_ceiling,
      "slow-but-live stop must finish within {budget_ceiling:?} (took {took:?})"
    );
    assert!(
      written_after_stop > written_before_stop,
      "slow-but-live sink must make live progress during STOP_DRAIN_BUDGET"
    );
    assert!(
      refused > 0,
      "excess flooded lines after STOP_DRAIN_BUDGET must be refused and counted"
    );
  }
}
