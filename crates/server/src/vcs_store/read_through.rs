//! A git read that met a let-go window, its window brought back from the node's store (goal 93 item 2a; main 01a20182's
//! ruling of 2026-11-22 05:45: a home's RAM copy may go once its node's store holds the pack durably, and is brought
//! back by identity on a read).
//!
//! **Why.** A landed push's pack lies twice in RAM (its staged copy on the repository's shard and its windows homed in
//! the region; 61.3 and 53.9 MB for git/git v2.0.0) while the node's store holds it as the push's changeset `Payload`
//! (A-767 C5). Letting those windows go needs a read that meets one to get it back: a let-go window is not lent, so a
//! read of it was refused `Unread` and the object was missing.
//!
//! **How.** A read of a let-go window is refused `PackedRefused::Away` naming the pack, its length and the offset met,
//! and the `Repository` keeps the first such miss (`Repository::waiting`). The turn's driver, off the shard's step, awaits
//! [`bring_back`]: on the shard, the window holding the offset and the pack's identity (the plain BLAKE3 of its bytes,
//! the key the node's store keeps the `Payload` under, `ContentStore::object_identity`); off it, the window's bytes read
//! from the node's store a piece at a time (`StoreHandle::piece`); then on the shard again, the window put back
//! (`ContentStore::bring_back`, which checks its identity), within the room its step is lent. The driver then takes the
//! same unit again. A window already back is nothing to do.
//!
//! **Held until read** (main 01a20182's ruling of 2026-11-28, git/git v2.0.0's clone thrash). The window is pinned for
//! its reader ([`BroughtWindow`]'s pin, `named_objects::ReadPin`) before it is counted against its repository's grant
//! (`vcs_share::read_backs::brought_back`, which may let go at once past the bound), and the reader holds the pin
//! ([`Reading`]) through its next turn, the one that reads it. Before, a git reader held nothing: a let-go there, at
//! once past the bound or at a division, took the window before its read, and the reader brought it back again, without
//! end where every bring-back passed the bound (a grant and spare under one window), or where other readers' reads made
//! every other window warmer meanwhile. What is pinned is at most a window a reader at a time (a fetch's look-ahead its
//! turn's windows, `vcs_http::git::upload::Resident`; a git encoding's active uncompleted unit or pre-encoding wait its
//! bounded per-unit pins on `git_encode::Encodings` — `PrePins` checked ahead of `ActiveEncoding` in `pin_target`,
//! cleared on `Deriving::progress_epoch` / `DERIVED` for `PrePhase::Derive`, on `begin_encoding` for `PrePhase::Begin`,
//! and on `Encoding::progress_epoch` for `ActiveEncoding`, all bounded by `can_retain_unit_pin` with a one-window shard
//! headroom floor and the derived `DEPTH_LIMIT + 2` (4,097-window) delta-chain ceiling applied uniformly across phases
//! as a safety upper bound).
//!
//! **Bounded.** Each read of the node's store waits at most [`PATIENCE_NS`], past which the bring-back is refused
//! [`ReadThroughRefused::Unanswered`] and counted [`UNANSWERED`], so a store or owner that never answers fails the read
//! that waited on it, which its caller refuses as it refuses any other, never a wait without end (banned items 8 and 9;
//! main 01a20182's ruling of 2026-11-22 17:00). The bound is not a fix for what made the store not answer. A read of a
//! landed pack answers within a disk read, far inside the bound, so a refusal here names a defect of the store's read
//! path (its owner's queue, a piece read that never completes), counted so it is seen, never retried away.

use slates_git::store::packed::Waited;

use crate::state::with_state;

/// Why a let-go window was not brought back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReadThroughRefused {
  /// The shard keeps no node store (a daemon without `--vcs-store`), so nothing it holds was let go to one.
  NoDisk,
  /// The shard holds no repository content store.
  NoStore,
  /// The store's owner refused the read.
  Owner(String),
  /// The node's store holds no bytes at this offset of the pack.
  Missing {
    /// Where.
    at: u64,
  },
  /// The content store refused the bytes back (another identity, or no room in its step).
  Refused(slates_vcs::ContentRefused),
  /// The node's store did not answer the read of the pack at `at` within [`PATIENCE_NS`] (module docs, "Bounded").
  Unanswered {
    /// The offset in the pack the read asked from.
    at: u64,
  },
  /// A Mercurial green's named file was not brought back by the revision its changeset names (A-887).
  Mercurial(super::hg_named::HgNamedRefused),
}

/// How long a bring-back waits for each read of the node's store before it is refused `Unanswered` (module docs,
/// "Bounded"). Derived: `vcs_share::wait::PATIENCE_NS`, the daemon's observation budget
/// (`crate::daemon::OBSERVE_BUDGET_NS`, ten liveness budgets, `slates_machine::budgets::observe_budget_ns`): the longest
/// the daemon waits on any party before judging it, as a fetch held past its room waits. A piece is one disk read of at
/// most `slates_store::store::PIECE_BYTES`, so a store that answers at all answers far inside it.
pub(crate) const PATIENCE_NS: u64 = crate::vcs_share::wait::PATIENCE_NS;

/// Format: the status counter of bring-backs refused because the node's store did not answer a read within
/// [`PATIENCE_NS`] ([`ReadThroughRefused::Unanswered`]).
pub(crate) const UNANSWERED: &str = "vcs_store.read_through.unanswered";

// The tests' hooks, kept on the shard that brings back, so a test's daemon alone meets them.
#[cfg(test)]
thread_local! {
  /// A test's patience for each read of the node's store in place of [`PATIENCE_NS`], where more than none.
  pub(crate) static TEST_PATIENCE_NS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
  /// Whether a test's node store never answers a bring-back's read (a store or owner wedged).
  pub(crate) static TEST_UNANSWERED: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// The patience for one read of the node's store: [`PATIENCE_NS`], or a test's on this shard's thread.
pub(crate) fn read_patience_ns() -> u64 {
  #[cfg(test)]
  {
    let test = TEST_PATIENCE_NS.with(core::cell::Cell::get);
    if test > 0 {
      return test;
    }
  }
  PATIENCE_NS
}

/// One read of the landed pack `identity` (`len` bytes) from `at` on the node's store `disk`,
/// without arming a [`PATIENCE_NS`] timer inside the future itself.
async fn piece_unbounded(
  disk: &slates_store::owner::StoreHandle,
  (identity, len, at): (slates_vcs::ContentId, u64, u64),
) -> Result<Vec<u8>, ReadThroughRefused> {
  #[cfg(test)]
  if TEST_UNANSWERED.with(core::cell::Cell::get) {
    std::future::pending::<()>().await;
  }
  disk
    .piece(identity.0, len, at)
    .await
    .map_err(|refused| ReadThroughRefused::Owner(format!("{refused:?}")))?
    .filter(|piece| !piece.is_empty())
    .ok_or(ReadThroughRefused::Missing { at })
}

/// One read of the landed pack `identity` (`len` bytes) from `at` on the node's store `disk`, waited for at most
/// [`read_patience_ns`]: refused `Unanswered` past it, counted [`UNANSWERED`].
async fn piece_within(
  disk: &slates_store::owner::StoreHandle,
  (identity, len, at): (slates_vcs::ContentId, u64, u64),
) -> Result<Vec<u8>, ReadThroughRefused> {
  match slates_rt::futures::within(
    read_patience_ns(),
    piece_unbounded(disk, (identity, len, at)),
  )
  .await
  {
    Ok(Some(answered)) => answered,
    Ok(None) => {
      let _ = with_state(|state| state.count(UNANSWERED, 1));
      Err(ReadThroughRefused::Unanswered { at })
    }
    // No deadline can be kept (polled off a shard): refused as the owner's, never waited for without one.
    Err(refused) => Err(ReadThroughRefused::Owner(format!("{refused:?}"))),
  }
}

/// Format: the status counter of windows a git read brought back from the node's store ([`bring_back`]).
pub(crate) const BROUGHT_BACK: &str = "vcs_store.read_through.brought_back";
/// Format: the status counter of their bytes.
pub(crate) const BROUGHT_BACK_BYTES: &str = "vcs_store.read_through.brought_back_bytes";

/// Brings back the let-go window `waited` names (module docs): the bytes put back; 0 where it is back already. Its pin
/// drops here: for a reader that pinned the window itself before it waited (`named_objects::bring_back_range`).
pub(crate) async fn bring_back(waited: Waited) -> Result<u64, ReadThroughRefused> {
  bring_back_window(waited)
    .await
    .map(|brought| brought.map_or(0, |brought| brought.len))
}

/// A window a git read brought back ([`bring_back_window`]): its identity, its bytes, and the pin that keeps it from
/// every let-go for its reader (module docs, "Held until read").
#[must_use = "the window is kept for its reader only while its pin lives"]
#[derive(Debug)]
pub(crate) struct BroughtWindow {
  /// The window.
  pub(crate) window: slates_vcs::ContentId,
  /// Its bytes.
  pub(crate) len: u64,
  /// Its reader's pin.
  pub(crate) pin: crate::vcs_store::named_objects::ReadPin,
}

/// What a git reader holds of its last bring-back until its next turn has read it (module docs, "Held until read"): the
/// window's pin, or nothing where it was back already. A turn that has read it lets it go ([`Reading::read`]).
#[derive(Debug, Default)]
pub(crate) struct Reading(Option<crate::vcs_store::named_objects::ReadPin>);

impl Reading {
  /// What `brought` brought back, held for its read.
  pub(crate) fn of(brought: Option<BroughtWindow>) -> Reading {
    Reading(brought.map(|brought| brought.pin))
  }

  /// Holds a caller-acquired [`crate::vcs_store::named_objects::ReadPin`] until the next turn
  /// reads the window.
  pub(crate) fn pin(pin: crate::vcs_store::named_objects::ReadPin) -> Reading {
    Reading(Some(pin))
  }

  /// Whether it holds a window: one was brought back.
  pub(crate) fn holds(&self) -> bool {
    self.0.is_some()
  }

  /// Holds `next` for the next turn's read, what was held before let go.
  pub(crate) fn hold(&mut self, next: Reading) {
    *self = next;
  }

  /// The turn that read it has run: the pin let go.
  pub(crate) fn read(&mut self) {
    self.0 = None;
  }
}

/// Counter: the windows a write path brought back ([`BroughtBack`]: a green's build, a replica's build, a derivation)
/// and let go again at its end (main 01a20182's ruling of 2026-11-24: a write-path bring-back lets go at its owner's end
/// on every path; their bytes counted as a landed let-go's, `vcs_store::LANDED_LET_GO_BYTES`). Format: a counter name.
pub(crate) const WRITE_PATH_LET_GO: &str = "vcs_store.read_through.write_path_let_go";

/// The windows a write path brought back ([`bring_back_window`]), each let go again once the path ends, whichever way it
/// ends ([`BroughtBack::let_go`]): a build or derivation reads a window it brought back as long as it runs, then gives it
/// back, never leaving it held (main 01a20182's ruling of 2026-11-24, w-hg's sweep of the bring-back sites).
#[derive(Debug, Default)]
pub(crate) struct BroughtBack(Vec<slates_vcs::ContentId>);

impl BroughtBack {
  /// Keeps the window `brought` names, if one was brought back, to be let go at the path's end: what its reader holds
  /// for its next turn's read ([`Reading`]); the refusal as it came.
  pub(crate) fn keep(
    &mut self,
    brought: Result<Option<BroughtWindow>, ReadThroughRefused>,
  ) -> Result<Reading, ReadThroughRefused> {
    let brought = brought?;
    if let Some(window) = &brought {
      self.0.push(window.window);
    }
    Ok(Reading::of(brought))
  }

  /// Lets go again each window kept so far without consuming `self`, clearing the tracked list so
  /// callers parking between turns release resident pack-window memory before sleeping.
  pub(crate) fn let_go_all(&mut self) {
    if self.0.is_empty() {
      return;
    }
    let windows = core::mem::take(&mut self.0);
    let _ = with_state(|state| {
      for window in &windows {
        if crate::vcs_store::let_go_read(state, window).is_ok() {
          state.count(WRITE_PATH_LET_GO, 1);
        }
      }
    });
  }

  /// Lets go again each window kept ([`crate::vcs_store::let_go_read`]: a home holding it here keeps it, `Pinned`),
  /// counted [`WRITE_PATH_LET_GO`]; none where the shard's state is not lent.
  pub(crate) fn let_go(mut self) {
    self.let_go_all();
  }
}

/// Derived: maximum concurrent `StoreHandle::piece` requests kept in flight while bringing back
/// one content window — one full window's worth of [`slates_store::store::PIECE_BYTES`] chunks,
/// capped at [`slates_archive::format::CHUNK_PAGES`] so oversized custom windows never flood the
/// store owner's bounded queue or hold unbounded ready pieces in channel buffers (R3).
fn piece_pipeline_bound(window_bytes: usize) -> usize {
  let cap = usize::try_from(slates_archive::format::CHUNK_PAGES)
    .unwrap_or(1)
    .max(1);
  let per_window = window_bytes
    .div_ceil(slates_store::store::PIECE_BYTES.max(1))
    .max(1);
  slates_machine::derived!(
    per_window.min(cap),
    "min(ceil(window_bytes / PIECE_BYTES), CHUNK_PAGES)",
    [
      "ContentStore::window",
      "slates_store::store::PIECE_BYTES",
      "slates_archive::format::CHUNK_PAGES"
    ]
  )
  .value
}

/// Derived: peak piece-channel reply buffer bytes coexisting with `HashedWindowBuilder` while
/// reading `spec_len` bytes of a `window_bytes` content window (`min(spec_len,
/// piece_pipeline_bound(window_bytes) * PIECE_BYTES)`, R3).
pub(crate) fn piece_pipeline_bytes(spec_len: u64, window_bytes: usize) -> u64 {
  let max_in_flight = u64::try_from(piece_pipeline_bound(window_bytes)).unwrap_or(u64::MAX);
  let piece_bytes = u64::try_from(slates_store::store::PIECE_BYTES).unwrap_or(u64::MAX);
  spec_len.min(max_in_flight.saturating_mul(piece_bytes))
}

/// One scheduled piece within a window read: absolute pack offset, destination offset inside the
/// pre-sized window buffer, and expected byte length.
#[derive(Clone, Copy)]
struct PieceSpec {
  at: u64,
  dst: usize,
  want: usize,
}

/// Computes [`PieceSpec`] entries for every [`slates_store::store::PIECE_BYTES`] chunk covering
/// `start..end`.
fn piece_specs(start: u64, end: u64) -> Vec<PieceSpec> {
  let step = u64::try_from(slates_store::store::PIECE_BYTES)
    .unwrap_or(1)
    .max(1);
  let mut specs = Vec::new();
  let mut at = start;
  let mut dst = 0_usize;
  while at < end {
    let want = usize::try_from(end.saturating_sub(at).min(step)).unwrap_or(usize::MAX);
    specs.push(PieceSpec { at, dst, want });
    at = at.saturating_add(step);
    dst = dst.saturating_add(want);
  }
  specs
}

/// One currently in-flight piece future paired with its index in `specs`.
struct InFlight<Fut> {
  spec_idx: usize,
  future: core::pin::Pin<Box<Fut>>,
}

/// Bounded-concurrency direct-into-slot driver for [`fetch_pieces_into`].
struct PieceFetchState<'a, Fut> {
  specs: &'a [PieceSpec],
  active: Vec<InFlight<Fut>>,
  next_launch: usize,
  max_in_flight: usize,
  /// Earliest `(spec_idx, relative_byte_offset)` where a piece returned fewer bytes than `want`.
  short: Option<(usize, usize)>,
}

impl<'a, Fut> PieceFetchState<'a, Fut>
where
  Fut: core::future::Future<Output = Result<Option<Vec<u8>>, slates_store::owner::OwnerError>>,
{
  fn new(specs: &'a [PieceSpec], max_in_flight: usize) -> Self {
    let bound = max_in_flight.max(1);
    Self {
      specs,
      active: Vec::with_capacity(bound.min(specs.len())),
      next_launch: 0,
      max_in_flight: bound,
      short: None,
    }
  }

  /// Upper bound on spec indices that still need to run (shrinks to `short.0` on a short piece).
  fn launch_limit(&self) -> usize {
    self.short.map_or(self.specs.len(), |(idx, _)| idx)
  }

  /// Launches pending piece futures until `active.len() == max_in_flight` or no specs remain.
  fn launch_up_to_bound<F>(&mut self, spawn: &mut F)
  where
    F: FnMut(u64) -> Fut,
  {
    let limit = self.launch_limit();
    while self.active.len() < self.max_in_flight && self.next_launch < limit {
      if let Some(spec) = self.specs.get(self.next_launch) {
        self.active.push(InFlight {
          spec_idx: self.next_launch,
          future: Box::pin(spawn(spec.at)),
        });
      }
      self.next_launch = self.next_launch.saturating_add(1);
    }
  }

  /// Polls every active piece future once, copying and streaming-hashing each completed piece
  /// directly into its exact byte range inside `builder` while still L1-hot and dropping the piece
  /// immediately so no second window copy lives in memory.
  fn poll_active(
    &mut self,
    builder: &mut slates_vcs::content::HashedWindowBuilder,
    cx: &mut core::task::Context<'_>,
  ) -> Result<(), ReadThroughRefused> {
    let mut idx = 0;
    while idx < self.active.len() {
      let Some(slot) = self.active.get_mut(idx) else {
        break;
      };
      let core::task::Poll::Ready(res) = slot.future.as_mut().poll(cx) else {
        idx = idx.saturating_add(1);
        continue;
      };
      let finished = self.active.swap_remove(idx);
      self.apply_piece(finished.spec_idx, res, builder)?;
    }
    if let Some((short_idx, _)) = self.short {
      self.active.retain(|slot| slot.spec_idx < short_idx);
    }
    Ok(())
  }

  /// Copies one ready piece directly into `builder` at `spec.dst`, recording the earliest short
  /// read.
  fn apply_piece(
    &mut self,
    spec_idx: usize,
    res: Result<Option<Vec<u8>>, slates_store::owner::OwnerError>,
    builder: &mut slates_vcs::content::HashedWindowBuilder,
  ) -> Result<(), ReadThroughRefused> {
    let Some(&spec) = self.specs.get(spec_idx) else {
      return Ok(());
    };
    let piece = res
      .map_err(|refused| ReadThroughRefused::Owner(format!("{refused:?}")))?
      .filter(|piece| !piece.is_empty())
      .ok_or(ReadThroughRefused::Missing { at: spec.at })?;
    let take = spec.want.min(piece.len());
    let src = piece.get(..take).unwrap_or_default();
    if !builder.write_at(spec.dst, src) {
      return Err(ReadThroughRefused::Refused(
        slates_vcs::ContentRefused::NotHeld,
      ));
    }
    if take < spec.want {
      let short_rel = spec.dst.saturating_add(take);
      self.short = Some(match self.short {
        Some((prev_idx, prev_rel)) if prev_idx < spec_idx => (prev_idx, prev_rel),
        _ => (spec_idx, short_rel),
      });
    }
    Ok(())
  }
}

/// Fetches every piece in `specs` directly into its exact byte range inside `builder` (incrementally
/// computing its plain BLAKE3 digest as contiguous pieces arrive) with at most `max_in_flight`
/// concurrent futures, returning `Ok(None)` when every piece arrived full or `Ok(Some(short_rel))`
/// with the earliest short-read relative offset so the caller can truncate and resume sequentially.
async fn fetch_pieces_into<F, Fut>(
  specs: &[PieceSpec],
  builder: &mut slates_vcs::content::HashedWindowBuilder,
  max_in_flight: usize,
  mut spawn: F,
) -> Result<Option<usize>, ReadThroughRefused>
where
  F: FnMut(u64) -> Fut,
  Fut: core::future::Future<Output = Result<Option<Vec<u8>>, slates_store::owner::OwnerError>>,
{
  #[cfg(test)]
  if TEST_UNANSWERED.with(core::cell::Cell::get) {
    std::future::pending::<()>().await;
  }
  let mut state = PieceFetchState::new(specs, max_in_flight);
  core::future::poll_fn(|cx| {
    loop {
      let launched_before = state.next_launch;
      state.launch_up_to_bound(&mut spawn);
      let active_before = state.active.len();
      if let Err(err) = state.poll_active(builder, cx) {
        return core::task::Poll::Ready(Err(err));
      }
      let limit = state.launch_limit();
      if state.active.is_empty() && state.next_launch >= limit {
        return core::task::Poll::Ready(Ok(state.short.map(|(_, rel)| rel)));
      }
      let completed_any = state.active.len() < active_before;
      let can_launch_more = state.active.len() < state.max_in_flight && state.next_launch < limit;
      if (!completed_any && state.next_launch == launched_before) || !can_launch_more {
        return core::task::Poll::Pending;
      }
    }
  })
  .await
}

/// Reads `[start, start + len)` of landed pack `identity` (`total_len` bytes) from `disk`,
/// streaming each `PIECE_BYTES` chunk directly into a [`slates_vcs::content::HashedWindowBuilder`]
/// under bounded concurrency ([`piece_pipeline_bound`]) and one [`read_patience_ns`] budget so
/// plain BLAKE3 window verification overlaps `slates-store` I/O on L1-hot pieces, falling back to
/// sequential [`piece_within`] only if a piece returns short.
async fn read_window_bytes(
  disk: &slates_store::owner::StoreHandle,
  (identity, total_len): (slates_vcs::ContentId, u64),
  (start, len): (u64, u64),
  window_bytes: usize,
) -> Result<slates_vcs::Hashed<Vec<u8>>, ReadThroughRefused> {
  let end = start.saturating_add(len);
  let window_len = usize::try_from(len)
    .map_err(|_| ReadThroughRefused::Refused(slates_vcs::ContentRefused::CountExhausted))?;
  let mut builder = slates_vcs::content::HashedWindowBuilder::try_new(window_len).ok_or(
    ReadThroughRefused::Refused(slates_vcs::ContentRefused::CountExhausted),
  )?;
  let specs = piece_specs(start, end);
  let max_in_flight = piece_pipeline_bound(window_bytes);
  let short_rel = match slates_rt::futures::within(
    read_patience_ns(),
    fetch_pieces_into(&specs, &mut builder, max_in_flight, |at| {
      disk.piece(identity.0, total_len, at)
    }),
  )
  .await
  {
    Ok(Some(res)) => res?,
    Ok(None) => {
      let _ = with_state(|state| state.count(UNANSWERED, 1));
      return Err(ReadThroughRefused::Unanswered { at: start });
    }
    Err(refused) => return Err(ReadThroughRefused::Owner(format!("{refused:?}"))),
  };
  if let Some(short_rel) = short_rel {
    finish_short_tail(
      &mut builder,
      disk,
      (identity, total_len),
      (start, end, short_rel),
      true,
    )
    .await?;
  }
  builder.finish().ok_or(ReadThroughRefused::Refused(
    slates_vcs::ContentRefused::NotHeld,
  ))
}

/// Reads `[start, start + len)` from `disk` into [`slates_vcs::content::HashedWindowBuilder`]
/// without arming an internal [`PATIENCE_NS`] timer, so speculative prefetch futures launched
/// before a slow peer TCP write never expire while waiting on the socket; active waiters enforce
/// [`read_patience_ns`] around the wait itself.
async fn read_window_bytes_unbounded(
  disk: &slates_store::owner::StoreHandle,
  (identity, total_len): (slates_vcs::ContentId, u64),
  (start, len): (u64, u64),
  window_bytes: usize,
) -> Result<slates_vcs::Hashed<Vec<u8>>, ReadThroughRefused> {
  let end = start.saturating_add(len);
  let window_len = usize::try_from(len)
    .map_err(|_| ReadThroughRefused::Refused(slates_vcs::ContentRefused::CountExhausted))?;
  let mut builder = slates_vcs::content::HashedWindowBuilder::try_new(window_len).ok_or(
    ReadThroughRefused::Refused(slates_vcs::ContentRefused::CountExhausted),
  )?;
  let specs = piece_specs(start, end);
  let max_in_flight = piece_pipeline_bound(window_bytes);
  let short_rel = fetch_pieces_into(&specs, &mut builder, max_in_flight, |at| {
    disk.piece(identity.0, total_len, at)
  })
  .await?;
  if let Some(short_rel) = short_rel {
    finish_short_tail(
      &mut builder,
      disk,
      (identity, total_len),
      (start, end, short_rel),
      false,
    )
    .await?;
  }
  builder.finish().ok_or(ReadThroughRefused::Refused(
    slates_vcs::ContentRefused::NotHeld,
  ))
}

/// Truncates `builder` at `short_rel` and streams the remaining bytes sequentially via `disk`.
async fn finish_short_tail(
  builder: &mut slates_vcs::content::HashedWindowBuilder,
  disk: &slates_store::owner::StoreHandle,
  (identity, total_len): (slates_vcs::ContentId, u64),
  (start, end, short_rel): (u64, u64, usize),
  bounded: bool,
) -> Result<(), ReadThroughRefused> {
  if !builder.truncate_unhashed(short_rel) {
    return Err(ReadThroughRefused::Refused(
      slates_vcs::ContentRefused::NotHeld,
    ));
  }
  let mut at = start.saturating_add(u64::try_from(short_rel).unwrap_or(u64::MAX));
  while at < end {
    let piece = if bounded {
      piece_within(disk, (identity, total_len, at)).await?
    } else {
      piece_unbounded(disk, (identity, total_len, at)).await?
    };
    let want = usize::try_from(end.saturating_sub(at)).unwrap_or(usize::MAX);
    let taken = piece.get(..want.min(piece.len())).unwrap_or_default();
    if !builder.push_tail(taken) {
      return Err(ReadThroughRefused::Refused(
        slates_vcs::ContentRefused::NotHeld,
      ));
    }
    at = at.saturating_add(u64::try_from(taken.len()).unwrap_or(u64::MAX));
  }
  Ok(())
}

/// Metadata required to read one `Away` pack window directly from `slates-store` off the shard's
/// step and verify its `HashedWindowBuilder` BLAKE3 digest against `expected_window`.
#[derive(Clone)]
pub(crate) struct AwayWindowSpec {
  /// Node store handle (`ShardState::vcs_disk`).
  pub(crate) disk: slates_store::owner::StoreHandle,
  /// Pack root `ContentId` (`Waited::pack`).
  pub(crate) pack: slates_vcs::ContentId,
  /// Pack plain-BLAKE3 object identity in `slates-store` (`ContentStore::object_identity`).
  pub(crate) identity: slates_vcs::ContentId,
  /// Total pack length in bytes (`Waited::len`).
  pub(crate) total_len: u64,
  /// Zero-based window index (`start / window_bytes`).
  pub(crate) index: u64,
  /// Expected plain-BLAKE3 window identity (`ContentStore::window_holding` / `object_layout`).
  pub(crate) expected_window: slates_vcs::ContentId,
  /// Byte offset of this window within the pack.
  pub(crate) start: u64,
  /// Byte length of this window (`<= window_bytes`).
  pub(crate) len: u64,
  /// Content store window size in bytes.
  pub(crate) window_bytes: usize,
}

/// Resolves [`AwayWindowSpec`] for `waited` on `state`'s shard when the window is currently `Away`.
pub(crate) fn away_window_spec(
  state: &crate::state::ShardState,
  waited: Waited,
) -> Result<Option<AwayWindowSpec>, ReadThroughRefused> {
  let disk = state.vcs_disk.clone().ok_or(ReadThroughRefused::NoDisk)?;
  let content = state
    .vcs_stores
    .content()
    .ok_or(ReadThroughRefused::NoStore)?;
  let Some((expected_window, start, len)) =
    content.away_window(&waited.pack, waited.len, waited.offset)
  else {
    return Ok(None);
  };
  let window_bytes = content.window();
  let step = u64::try_from(window_bytes).unwrap_or(1).max(1);
  let index = start.checked_div(step).unwrap_or(0);
  Ok(Some(AwayWindowSpec {
    disk,
    pack: waited.pack,
    identity: content.object_identity(&waited.pack),
    total_len: waited.len,
    index,
    expected_window,
    start,
    len,
    window_bytes,
  }))
}

/// Verifies that `hashed` has exact length `spec.len` and plain BLAKE3 identity
/// `spec.expected_window`.
fn verify_window_digest(
  spec: &AwayWindowSpec,
  hashed: slates_vcs::Hashed<Vec<u8>>,
) -> Result<slates_vcs::Hashed<Vec<u8>>, ReadThroughRefused> {
  let expected_len = usize::try_from(spec.len)
    .map_err(|_| ReadThroughRefused::Refused(slates_vcs::ContentRefused::NotHeld))?;
  if hashed.bytes().len() != expected_len || hashed.identity() != spec.expected_window {
    return Err(ReadThroughRefused::Refused(
      slates_vcs::ContentRefused::NotHeld,
    ));
  }
  Ok(hashed)
}

/// Reads `[spec.start, spec.start + spec.len)` from `spec.disk`, streaming `PIECE_BYTES` chunks
/// directly into [`slates_vcs::content::HashedWindowBuilder`], and verifies that the finalized
/// plain BLAKE3 digest and length equal `spec.expected_window` and `spec.len`.
pub(crate) async fn read_verified_window(
  spec: AwayWindowSpec,
) -> Result<slates_vcs::Hashed<Vec<u8>>, ReadThroughRefused> {
  let hashed = read_window_bytes(
    &spec.disk,
    (spec.identity, spec.total_len),
    (spec.start, spec.len),
    spec.window_bytes,
  )
  .await?;
  verify_window_digest(&spec, hashed)
}

/// Speculative-prefetch counterpart to [`read_verified_window`] that omits internal `within`
/// timers so slow peer TCP writes never expire `StoreOwner` read patience before an active turn
/// awaits the slot.
pub(crate) async fn read_verified_window_unbounded(
  spec: AwayWindowSpec,
) -> Result<slates_vcs::Hashed<Vec<u8>>, ReadThroughRefused> {
  let hashed = read_window_bytes_unbounded(
    &spec.disk,
    (spec.identity, spec.total_len),
    (spec.start, spec.len),
    spec.window_bytes,
  )
  .await?;
  verify_window_digest(&spec, hashed)
}

/// Installs an already-BLAKE3-verified [`slates_vcs::Hashed<Vec<u8>>`] window into the shard's
/// [`slates_vcs::ContentStore`] with zero disk or IPC wait, pinning it before accounting against
/// `vcs_share::read_backs` (module docs, "Held until read").
pub(crate) fn install_brought_window(
  pack: slates_vcs::ContentId,
  window: slates_vcs::ContentId,
  bytes: &slates_vcs::Hashed<Vec<u8>>,
) -> Result<Option<BroughtWindow>, ReadThroughRefused> {
  let len = u64::try_from(bytes.bytes().len())
    .map_err(|_| ReadThroughRefused::Refused(slates_vcs::ContentRefused::CountExhausted))?;
  with_state(|state| {
    let put = crate::vcs_store::within_budget(state, len, |stores| {
      let content = stores.content_mut().ok_or(ReadThroughRefused::NoStore)?;
      if !content.is_away(&window) {
        return Ok(0);
      }
      content
        .bring_back_hashed(&window, bytes.as_ref())
        .map(|()| len)
        .map_err(ReadThroughRefused::Refused)
    });
    let brought = put?;
    if brought == 0 {
      return Ok(None);
    }
    // Pinned before it counts against its repository's grant, which may let go at once past the bound.
    let pin = crate::vcs_store::named_objects::pin_windows(vec![window]);
    state.count(BROUGHT_BACK, 1);
    state.count(BROUGHT_BACK_BYTES, brought);
    crate::vcs_share::read_backs::brought_back(
      state,
      window,
      brought,
      crate::vcs_share::read_backs::Holder::Pack(pack),
    );
    #[cfg(test)]
    crate::vcs_share::read_backs::let_go_after_bring_back_where_forced(state, &window);
    Ok(Some(BroughtWindow {
      window,
      len: brought,
      pin,
    }))
  })
  .ok_or(ReadThroughRefused::NoStore)?
}

/// [`bring_back`], naming the window it brought back, its bytes and its reader's pin; none where it is back already. A
/// window brought back is cached by the repository whose git store holds its pack, within its grant
/// (`vcs_share::read_backs`), pinned first so no let-go there takes it before its reader reads it (module docs, "Held
/// until read").
pub(crate) async fn bring_back_window(
  waited: Waited,
) -> Result<Option<BroughtWindow>, ReadThroughRefused> {
  let Some(spec) =
    with_state(|state| away_window_spec(state, waited)).ok_or(ReadThroughRefused::NoStore)??
  else {
    return Ok(None);
  };
  let pack = spec.pack;
  let window = spec.expected_window;
  let bytes = read_verified_window(spec).await?;
  install_brought_window(pack, window, &bytes)
}

#[cfg(test)]
mod tests {
  use slates_git::store::packed::Waited;
  use slates_vcs::ContentId;

  /// A git changeset of repository number `repository` carrying `bytes` as its one `Payload` section, sequence 0, for a
  /// test to land on the node's store.
  fn payload_changeset(
    repository: u128,
    bytes: Vec<u8>,
  ) -> (
    slates_store::log::Header,
    Vec<(slates_store::log::SectionKind, Vec<u8>)>,
  ) {
    let header = slates_store::log::Header {
      tool: slates_store::log::Tool::Git,
      repository,
      sequence: 0,
      judged_over: 0,
      grant: 0,
      work: 0,
      time_ns: slates_rt::futures::now_ns(),
      sections: 0,
    };
    (
      header,
      vec![(slates_store::log::SectionKind::Payload, bytes)],
    )
  }

  /// Goal 93 item 2a (main 01a20182's ruling of 2026-11-22 05:45: a home's RAM copy may go once its node's store holds
  /// the pack, brought back by identity on a read). Do: on a store-backed daemon, put a pack of three windows and a part
  /// in the shard's content store; land its bytes on the node's store as a changeset's `Payload`; mark every window landed
  /// and let it go; then, for an offset in each window, await [`super::bring_back`] with what a read that met it waits
  /// for; then read the object whole. Expect: every window let go, each brought back from the node's store (one bring-back
  /// a window, counted, a second for the same window nothing), and the object read whole as it was put. Failing first:
  /// a read of a let-go window was refused `Unread`, and nothing brought it back.
  #[test]
  fn a_let_go_window_is_brought_back_from_the_nodes_store_and_read_whole() {
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    // A repository makes the shard's content store.
    crate::git_push::tests::git_repository_on(&daemon, "read-through");
    let (sent, got) = std::sync::mpsc::channel();
    let (disk, header, parts, (window, bytes, len, root)) =
      crate::daemon::observe_first(&daemon, |state| {
        let window = state
          .vcs_stores
          .content()
          .map_or(1 << 18, slates_vcs::ContentStore::window);
        let bytes: Vec<u8> = (0..3 * window + 100)
          .map(|at| u8::try_from(at % 251).unwrap())
          .collect();
        let len = u64::try_from(bytes.len()).unwrap();
        let root = crate::vcs_store::within_budget(state, len, |stores| {
          stores.content_mut().unwrap().put_object(&bytes).unwrap()
        });
        let (header, parts) = payload_changeset(1, bytes.clone());
        (
          state.vcs_disk.clone().unwrap(),
          header,
          parts,
          (window, bytes, len, root),
        )
      });
    // Landed from this thread, which waits, so the shard is never held through the store's commit.
    assert!(crate::test_store::land_blocking(disk, header, parts));
    crate::daemon::observe_first(&daemon, move |state| {
      let let_go = crate::vcs_store::within_budget(state, 0, |stores| {
        let content = stores.content_mut().unwrap();
        let ids: Vec<ContentId> = bytes.chunks(window).map(ContentId::of).collect();
        ids
          .iter()
          .filter(|id| content.mark_landed(id) && content.let_go(id).is_ok())
          .count()
      });
      let task = slates_rt::futures::spawn(async move {
        let mut brought = Vec::new();
        for index in 0..4u64 {
          let offset = index * u64::try_from(window).unwrap() + 7;
          let waited = Waited {
            pack: root,
            len,
            offset,
          };
          brought.push(super::bring_back(waited).await);
        }
        let again = super::bring_back(Waited {
          pack: root,
          len,
          offset: 7,
        })
        .await;
        let read = crate::state::with_state(|state| {
          crate::vcs_store::lent_to_read((&mut state.store, &mut state.vcs_stores), |stores| {
            stores
              .content()
              .and_then(|content| content.object_bytes(&root, len))
          })
        })
        .flatten();
        let counted = crate::state::with_state(|state| {
          (
            state
              .refusals
              .get(super::BROUGHT_BACK)
              .copied()
              .unwrap_or(0),
            state
              .vcs_stores
              .content()
              .map_or(0, |content| content.counters().hashed_bring_backs),
          )
        });
        let _ = sent.send((let_go, brought, again, read == Some(bytes), counted));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (let_go, brought, again, whole, counted) = got.recv().expect("the bring-back answered");
    daemon.stop();
    assert_eq!(let_go, 4, "every window let go");
    assert!(
      brought
        .iter()
        .all(|one| matches!(one, Ok(bytes) if *bytes > 0)),
      "{brought:?}"
    );
    assert_eq!(again, Ok(0), "a window back already is nothing to do");
    assert!(whole, "the object read whole as it was put");
    assert_eq!(counted, Some((4, 4)));
  }

  /// Goal 93 item 2b(a) (main 01a20182's rulings of 2026-11-22 06:58, and 21:15: a window is pinned only where this
  /// shard holds it for the region). Do: on a store-backed daemon, put a pack of six windows and a part in the shard's
  /// content store, held twice more a window (a landed push's holders: its staged pack, its repository's), its bytes
  /// landed on the node's store; hold for the region here another object whose first window is the pack's first; let the
  /// pack go as a landed push's pack is let go; then bring each window let go back and read the object whole. Expect: the
  /// window the region object shares kept, refused `Pinned { by: "homes" }` on a let-go asked again (its pin read from the
  /// region's holds, which the image carries); every other window let go whatever its holders and wherever its identity
  /// ranks, counted with its bytes; the pinned one counted; the object read whole once brought back. Failing first: no
  /// landed let-go, every window held in RAM.
  #[test]
  fn a_landed_packs_windows_go_but_those_a_home_holds_here() {
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    crate::git_push::tests::git_repository_on(&daemon, "landed-pins");
    let (sent, got) = std::sync::mpsc::channel();
    let (disk, header, parts, (window, bytes, len, ids, root)) =
      crate::daemon::observe_first(&daemon, |state| {
        let window = state
          .vcs_stores
          .content()
          .map_or(1 << 18, slates_vcs::ContentStore::window);
        let bytes: Vec<u8> = (0..6 * window + 100)
          .map(|at| u8::try_from(at % 253).unwrap())
          .collect();
        let len = u64::try_from(bytes.len()).unwrap();
        let ids: Vec<ContentId> = bytes.chunks(window).map(ContentId::of).collect();
        let root = crate::vcs_store::within_budget(state, len, |stores| {
          let content = stores.content_mut().unwrap();
          let root = content.put_object(&bytes).unwrap();
          for id in &ids {
            content.hold(id).unwrap();
            content.hold(id).unwrap();
          }
          root
        });
        let (header, parts) = payload_changeset(2, bytes.clone());
        (
          state.vcs_disk.clone().unwrap(),
          header,
          parts,
          (window, bytes, len, ids, root),
        )
      });
    // Landed from this thread, which waits, so the shard is never held through the store's commit.
    assert!(crate::test_store::land_blocking(disk, header, parts));
    crate::daemon::observe_first(&daemon, move |state| {
      let here = state.shard;
      // An object the region holds here, sharing the pack's first window: that window is the one a home pins.
      let mut region_object = bytes.get(..window).unwrap().to_vec();
      region_object.extend_from_slice(b"held for the region");
      crate::vcs_store::homes::keep_for_region(
        state,
        &region_object,
        &[crate::vcs_store::homes::TEST_OWNER],
      )
      .unwrap();
      let pinned: Vec<ContentId> = ids.iter().copied().take(1).collect();
      crate::vcs_store::let_go_landed_pack_among(state, &root, &[here]);
      let (kept, refused, gone) = crate::vcs_store::within_budget(state, 0, |stores| {
        let content = stores.content_mut().unwrap();
        let kept = pinned.iter().all(|id| !content.is_away(id));
        let refused: Vec<_> = pinned
          .iter()
          .map(|id| content.let_go_landed(id, crate::vcs_store::landed_pin(id)))
          .collect();
        let gone = ids.iter().filter(|id| content.is_away(id)).count();
        (kept, refused, gone)
      });
      let counted = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
      let let_go_bytes = counted(crate::vcs_store::LANDED_LET_GO_BYTES);
      let pinned_count = counted(crate::vcs_store::LANDED_PINNED);
      let expected = ids.len() - pinned.len();
      let task = slates_rt::futures::spawn(async move {
        for index in 0..ids.len() {
          let offset = u64::try_from(index * window).unwrap();
          let _ = super::bring_back(Waited {
            pack: root,
            len,
            offset,
          })
          .await;
        }
        let read = crate::state::with_state(|state| {
          crate::vcs_store::lent_to_read((&mut state.store, &mut state.vcs_stores), |stores| {
            stores
              .content()
              .and_then(|content| content.object_bytes(&root, len))
          })
        })
        .flatten();
        let _ = sent.send((
          kept,
          refused,
          (gone, expected),
          (let_go_bytes, pinned_count, pinned.len()),
          read == Some(bytes),
        ));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (kept, refused, (gone, expected), (let_go_bytes, pinned_count, pinned), whole) =
      got.recv().expect("the let-go answered");
    daemon.stop();
    assert!(kept, "a window the region holds here stays");
    assert!(
      refused
        .iter()
        .all(|refused| *refused == Err(slates_vcs::LetGoRefused::Pinned { by: "homes" })),
      "{refused:?}"
    );
    assert_eq!(
      gone, expected,
      "every window the region holds none of here let go"
    );
    assert!(let_go_bytes > 0);
    assert_eq!(pinned_count, u64::try_from(pinned).unwrap());
    assert!(whole, "the object read whole once brought back");
  }

  /// w-git's fetch look-ahead (goal 93): a window a read brought back is let go again once passed
  /// ([`crate::vcs_store::let_go_read`]). Do: on a store-backed daemon, put a one-window object held twice, its bytes
  /// landed on the node's store, mark it landed, let it go landed, bring it back, then let it go again through
  /// `let_go_read`; bring it back, hold it for the region here, and let it go once more. Expect: the bring-back puts it
  /// back and it reads; `let_go_read` lets it go again (still landed, whatever its holders); held for the region here,
  /// refused `Pinned { by: "homes" }`.
  #[test]
  fn a_window_brought_back_is_let_go_again_once_read() {
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    crate::git_push::tests::git_repository_on(&daemon, "read-again");
    let answered = crate::daemon::observe_first(&daemon, |state| {
      let bytes = b"one window, read and let go again".to_vec();
      let id = ContentId::of(&bytes);
      crate::vcs_store::within_budget(state, 64, |stores| {
        let content = stores.content_mut().unwrap();
        content.put_object(&bytes).unwrap();
        content.hold(&id).unwrap();
        content.mark_landed(&id);
        content.let_go_landed(&id, None).unwrap();
        content.bring_back(&id, &bytes).unwrap();
      });
      let again = crate::vcs_store::let_go_read(state, &id);
      let away = state
        .vcs_stores
        .content()
        .is_some_and(|content| content.is_away(&id));
      crate::vcs_store::within_budget(state, 64, |stores| {
        stores
          .content_mut()
          .unwrap()
          .bring_back(&id, &bytes)
          .unwrap();
      });
      crate::vcs_store::homes::keep_for_region(
        state,
        &bytes,
        &[crate::vcs_store::homes::TEST_OWNER],
      )
      .unwrap();
      let pinned = crate::vcs_store::let_go_read(state, &id);
      (again, away, pinned)
    });
    daemon.stop();
    let (again, away, pinned) = answered;
    assert!(matches!(again, Ok(bytes) if bytes > 0), "{again:?}");
    assert!(away, "let go again");
    assert_eq!(
      pinned,
      Err(slates_vcs::LetGoRefused::Pinned { by: "homes" })
    );
  }

  /// Goal 93 item 2b(b). Read a landed object whose two logical windows share one identity.
  /// The first cold read and the following warm read must both return the entire object.
  #[test]
  fn a_homes_first_read_of_a_landed_object_with_a_repeated_window_is_whole() {
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let (cold, warm, expected) = crate::test_store::run_on_first(
      &daemon,
      || async {
        let (window, object, expected, disk) = crate::state::with_state(|state| {
          let window = state.store.content.chunk_bytes();
          state.vcs_stores.content_made(window).unwrap();
          let bytes = vec![b'x'; window * 2];
          let (object, _) = crate::vcs_store::homes::keep_for_region(
            state,
            &bytes,
            &[crate::vcs_store::homes::TEST_OWNER],
          )
          .unwrap();
          (window, object, bytes, state.vcs_disk.clone().unwrap())
        })
        .unwrap();
        // Awaited in this task, so the shard serves on while the store commits.
        let (header, parts) = payload_changeset(3, expected.clone());
        assert!(disk.land(header, parts).await.is_ok());
        let (here, budget) = crate::state::with_state(|state| {
          let here = state.shard;
          crate::vcs_store::let_go_landed_pack_among(state, &object, &[here]);
          let content = state.vcs_stores.content().unwrap();
          assert!(!content.holds_whole(&object));
          assert_eq!(
            state
              .refusals
              .get(crate::vcs_store::homes::LANDED_HOME_LET_GO_BYTES)
              .copied(),
            Some(window as u64)
          );
          (here, crate::fleet::live_budget().max_deadline_ns())
        })
        .unwrap();
        let cold = crate::vcs_store::homes::read(here, &[here], object, budget).await;
        let warm = crate::vcs_store::homes::read(here, &[here], object, budget).await;
        (
          cold.map(|got| (got.len(), got == expected)),
          warm.map(|got| (got.len(), got == expected)),
          expected.len(),
        )
      },
      std::time::Duration::from_secs(60),
    );
    daemon.stop();
    assert_eq!(warm, Ok((expected, true)), "the retry read every byte");
    assert_eq!(
      cold,
      Ok((expected, true)),
      "the original cold read must also succeed"
    );
  }

  /// Goal 93 item 2b(b) (main 01a20182's ruling: homes keep window → (payload identity, offset) for the windows a landed
  /// pack carried, and a home's read of a window let go brings it back through that record). Do: on a store-backed
  /// daemon, hold a pack of several windows for the region on this shard (`homes::keep_for_region`), land its bytes as a
  /// changeset's `Payload`, then let the landed pack go among this shard alone, its home; read the pack through
  /// `homes::read`. Expect: each window recorded where it lies in the pack, by its offset; every window let go, its bytes
  /// counted, none pinned; the read answers the pack whole, each window brought back by its record. Failing first: the
  /// home's windows pinned, held in RAM for good, or let go with nothing to bring them back by.
  #[test]
  fn a_landed_pack_its_home_holds_is_let_go_and_read_back_through_its_record() {
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let (sent, got) = std::sync::mpsc::channel();
    let (disk, header, parts, (window, bytes, len, pack)) =
      crate::daemon::observe_first(&daemon, |state| {
        let window = state.store.content.chunk_bytes();
        state.vcs_stores.content_made(window).unwrap();
        let window = state
          .vcs_stores
          .content()
          .map_or(1 << 18, slates_vcs::ContentStore::window);
        let bytes: Vec<u8> = (0..3 * window + 77)
          .map(|at| u8::try_from(at % 251).unwrap())
          .collect();
        let len = u64::try_from(bytes.len()).unwrap();
        let (pack, _) = crate::vcs_store::homes::keep_for_region(
          state,
          &bytes,
          &[crate::vcs_store::homes::TEST_OWNER],
        )
        .unwrap();
        let (header, parts) = payload_changeset(3, bytes.clone());
        (
          state.vcs_disk.clone().unwrap(),
          header,
          parts,
          (window, bytes, len, pack),
        )
      });
    // Landed from this thread, which waits, so the shard is never held through the store's commit.
    assert!(crate::test_store::land_blocking(disk, header, parts));
    crate::daemon::observe_first(&daemon, move |state| {
      let here = state.shard;
      crate::vcs_store::let_go_landed_pack_among(state, &pack, &[here]);
      let ids: Vec<ContentId> = bytes.chunks(window).map(ContentId::of).collect();
      let offsets: Vec<Option<u64>> = ids
        .iter()
        .map(|id| crate::vcs_store::homes::landed_at(id).map(|at| at.offset))
        .collect();
      let gone = state.vcs_stores.content().map_or(0, |content| {
        ids.iter().filter(|id| content.is_away(id)).count()
      });
      let counted = |state: &crate::state::ShardState, name: &str| {
        state.refusals.get(name).copied().unwrap_or(0)
      };
      let let_go_bytes = counted(state, crate::vcs_store::homes::LANDED_HOME_LET_GO_BYTES);
      let pinned = counted(state, crate::vcs_store::LANDED_PINNED);
      let windows = ids.len();
      let budget_ns = crate::fleet::live_budget().max_deadline_ns();
      let task = slates_rt::futures::spawn(async move {
        let read = crate::vcs_store::homes::read(here, &[here], pack, budget_ns).await;
        let brought = crate::state::with_state(|state| {
          counted(state, crate::vcs_store::homes::LANDED_BROUGHT_BACK)
        })
        .unwrap_or(0);
        let _ = sent.send((
          (offsets, window),
          (gone, windows),
          (let_go_bytes, len, pinned),
          (read == Ok(bytes), brought),
        ));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let ((offsets, window), (gone, windows), (let_go_bytes, len, pinned), (whole, brought)) =
      got.recv().expect("the read answered");
    daemon.stop();
    let expected: Vec<Option<u64>> = (0..windows)
      .map(|index| Some(u64::try_from(index * window).unwrap()))
      .collect();
    assert_eq!(
      offsets, expected,
      "each window recorded at its offset in the pack"
    );
    assert_eq!(gone, windows, "every window the home held let go");
    assert_eq!(let_go_bytes, len, "the pack's bytes counted let go");
    assert_eq!(pinned, 0, "no window pinned: the record brings it back");
    assert!(whole, "the home's read answers the pack whole");
    assert_eq!(
      brought,
      u64::try_from(windows).unwrap(),
      "each window brought back by its record"
    );
  }

  /// Goal 93 item 2b(a)'s window (main 01a20182, 2026-11-22: a fetch that starts while a push of the same repository is
  /// still deciding its refs reads every object). Do: on a store-backed daemon, put a landed pack of several windows in a
  /// git repository's content store and owe its let-go (the commit of a push's first entry deferred it), with a push of
  /// the repository under way (`vcs_share::Live::begin`, as `ReceivePack` holds one); let a fetch end, as its going idle
  /// runs (`git_encode::give_back_idle`); then end the push and go idle again. Expect: while the push is under way the
  /// pack held whole and still owed, nothing of it let go or pinned, so its later refs read every object; once the push
  /// has ended its let-go run (each window let go, or kept where a home holds it here: on this one-shard daemon every
  /// window's home is here) and owed no more. Failing first: the fetch's going idle ran the let-go under the push.
  #[test]
  fn a_landed_pack_owed_its_let_go_stays_whole_while_a_push_of_it_is_under_way() {
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let id = crate::git_push::tests::git_repository_on(&daemon, "owed-under-push");
    let answered = crate::daemon::observe_first(&daemon, move |state| {
      let window = state
        .vcs_stores
        .content()
        .map_or(1 << 18, slates_vcs::ContentStore::window);
      let bytes: Vec<u8> = (0..3 * window + 11)
        .map(|at| u8::try_from(at % 247).unwrap())
        .collect();
      let len = u64::try_from(bytes.len()).unwrap();
      let pack = crate::vcs_store::within_budget(state, len, |stores| {
        stores.content_mut().unwrap().put_object(&bytes).unwrap()
      });
      state
        .vcs_stores
        .landed_owed
        .entry(id)
        .or_default()
        .push(pack);
      let whole = |state: &crate::state::ShardState| {
        state
          .vcs_stores
          .content()
          .is_some_and(|content| content.holds_whole(&pack))
      };
      let counted = |state: &crate::state::ShardState| {
        let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        count(crate::vcs_store::LANDED_LET_GO_BYTES) + count(crate::vcs_store::LANDED_PINNED)
      };
      let owed = |state: &crate::state::ShardState| {
        state
          .vcs_stores
          .landed_owed
          .get(&id)
          .is_some_and(|owed| owed.contains(&pack))
      };
      let pushing = crate::vcs_share::Live::begin(id);
      crate::vcs_store::git_encode::give_back_idle(state, id);
      let under_push = (whole(state), counted(state), owed(state));
      drop(pushing);
      crate::vcs_store::git_encode::give_back_idle(state, id);
      // The let-go is queued and turned a slice at a time by a task of the shard's (`vcs_store::let_go_turn`), which a
      // synchronous history turns itself.
      while crate::vcs_store::let_go_turn(state) {}
      (under_push, (counted(state), owed(state)))
    });
    daemon.stop();
    let ((whole_under_push, let_go_under_push, owed_under_push), (let_go_after, owed_after)) =
      answered;
    assert!(
      whole_under_push,
      "the pack held whole while a push of it is under way"
    );
    assert_eq!(
      let_go_under_push, 0,
      "nothing let go or pinned under the push"
    );
    assert!(owed_under_push, "its let-go still owed under the push");
    assert!(let_go_after > 0, "its let-go run once the push ended");
    assert!(!owed_after, "owed no more");
  }

  /// Scripted deterministic piece broker for [`fetch_pieces_into`] unit tests: tracks live and
  /// peak concurrent in-flight piece futures without locks or `Arc`, releasing pieces in a
  /// caller-chosen out-of-order schedule.
  struct ScriptedBroker {
    data: Vec<u8>,
    start: u64,
    in_flight: usize,
    peak_in_flight: usize,
    cancelled: usize,
    /// Per-piece remaining poll budget before becoming ready, plus optional byte truncation cap.
    schedule: std::collections::BTreeMap<u64, (usize, Option<usize>)>,
  }

  impl ScriptedBroker {
    fn piece_bytes(&self, at: u64) -> Vec<u8> {
      let step = slates_store::store::PIECE_BYTES;
      let rel = usize::try_from(at.saturating_sub(self.start)).unwrap_or(self.data.len());
      let cap = self
        .schedule
        .get(&at)
        .and_then(|(_, trunc)| *trunc)
        .unwrap_or(step);
      let end = rel.saturating_add(cap).min(self.data.len());
      self.data.get(rel..end).unwrap_or_default().to_vec()
    }
  }

  struct ScriptedPieceFuture<'a> {
    broker: &'a core::cell::RefCell<ScriptedBroker>,
    at: u64,
    done: bool,
  }

  impl<'a> ScriptedPieceFuture<'a> {
    fn launch(broker: &'a core::cell::RefCell<ScriptedBroker>, at: u64) -> Self {
      let mut state = broker.borrow_mut();
      state.in_flight = state.in_flight.saturating_add(1);
      state.peak_in_flight = state.peak_in_flight.max(state.in_flight);
      Self {
        broker,
        at,
        done: false,
      }
    }
  }

  impl core::future::Future for ScriptedPieceFuture<'_> {
    type Output = Result<Option<Vec<u8>>, slates_store::owner::OwnerError>;

    fn poll(
      mut self: core::pin::Pin<&mut Self>,
      _cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Self::Output> {
      let mut state = self.broker.borrow_mut();
      if let Some((polls_left, _)) = state.schedule.get_mut(&self.at)
        && *polls_left > 0
      {
        *polls_left -= 1;
        return core::task::Poll::Pending;
      }
      let bytes = state.piece_bytes(self.at);
      state.in_flight = state.in_flight.saturating_sub(1);
      drop(state);
      self.done = true;
      core::task::Poll::Ready(Ok(Some(bytes)))
    }
  }

  impl Drop for ScriptedPieceFuture<'_> {
    fn drop(&mut self) {
      if !self.done {
        let mut state = self.broker.borrow_mut();
        state.in_flight = state.in_flight.saturating_sub(1);
        state.cancelled = state.cancelled.saturating_add(1);
      }
    }
  }

  /// Drives a single-threaded future to completion using the standard no-op waker.
  fn drive_local<F: core::future::Future>(future: F) -> F::Output {
    let mut future = Box::pin(future);
    let waker = std::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    loop {
      if let core::task::Poll::Ready(out) = future.as_mut().poll(&mut cx) {
        return out;
      }
    }
  }

  /// Verifies out-of-order completion over 7 pieces bounded to `max_in_flight = 3` writes exact
  /// bytes directly into `out` and hits `peak_in_flight == 3`.
  fn assert_out_of_order_bounded_fetch(
    specs: &[super::PieceSpec],
    start: u64,
    expected: &[u8],
  ) -> usize {
    let mut schedule = std::collections::BTreeMap::new();
    for (idx, spec) in specs.iter().enumerate() {
      // Piece 2 finishes before 1 before 0 inside each wave so completions arrive out of order.
      let delay = 3 - (idx % 3);
      schedule.insert(spec.at, (delay, None));
    }
    let broker = core::cell::RefCell::new(ScriptedBroker {
      data: expected.to_vec(),
      start,
      in_flight: 0,
      peak_in_flight: 0,
      cancelled: 0,
      schedule,
    });
    let mut builder = slates_vcs::content::HashedWindowBuilder::try_new(expected.len()).unwrap();
    let short = drive_local(super::fetch_pieces_into(specs, &mut builder, 3, |at| {
      ScriptedPieceFuture::launch(&broker, at)
    }))
    .expect("direct piece assembly succeeds");
    assert_eq!(short, None);
    let hashed = builder.finish().expect("complete window hashes cleanly");
    assert_eq!(
      hashed,
      slates_vcs::Hashed::of(expected.to_vec()),
      "out-of-order pieces assemble and hash bit-for-bit"
    );
    let stats = broker.borrow();
    assert_eq!(stats.in_flight, 0);
    assert_eq!(stats.cancelled, 0);
    stats.peak_in_flight
  }

  /// Verifies a short read at piece 1 cancels in-flight piece 2 immediately while still waiting
  /// for slower piece 0 to populate the prefix before returning the exact truncation offset.
  fn assert_short_piece_cancels_trailing(
    specs: &[super::PieceSpec],
    start: u64,
    expected: &[u8],
    short_bytes: usize,
  ) -> (Option<usize>, usize) {
    let mut short_schedule = std::collections::BTreeMap::new();
    short_schedule.insert(specs[0].at, (3, None));
    short_schedule.insert(specs[1].at, (1, Some(short_bytes)));
    short_schedule.insert(specs[2].at, (4, None));
    let short_broker = core::cell::RefCell::new(ScriptedBroker {
      data: expected.to_vec(),
      start,
      in_flight: 0,
      peak_in_flight: 0,
      cancelled: 0,
      schedule: short_schedule,
    });
    let mut short_builder =
      slates_vcs::content::HashedWindowBuilder::try_new(expected.len()).unwrap();
    let short_at = drive_local(super::fetch_pieces_into(
      specs,
      &mut short_builder,
      3,
      |at| ScriptedPieceFuture::launch(&short_broker, at),
    ))
    .expect("short piece returns truncation offset cleanly");
    if let Some(trunc) = short_at {
      assert!(short_builder.truncate_unhashed(trunc));
      let hashed_prefix = short_builder
        .finish()
        .expect("truncated prefix hashes cleanly");
      assert_eq!(
        hashed_prefix,
        slates_vcs::Hashed::of(expected[..trunc].to_vec()),
        "prefix before short read (including slower piece 0) is bit-exact and pre-hashed"
      );
    }
    let stats = short_broker.borrow();
    assert_eq!(stats.in_flight, 0);
    (short_at, stats.cancelled)
  }

  /// S2 (`w4b-r2-claude` / `A-958`): Do: fetch a 7-piece window directly into a pre-sized buffer
  /// under `max_in_flight = 3` with pieces completing out of order, then repeat with piece 1
  /// returning short while piece 0 is still pending and piece 2 is in flight, and verify
  /// [`piece_pipeline_bound`] across small, standard, and oversized windows. Expect: bit-exact
  /// window assembly, `peak_in_flight == 3` (strictly bounded and non-vacuous), immediate drop of
  /// in-flight pieces past the short read with exact truncation offset, and derived pipeline
  /// bounds capped at `CHUNK_PAGES`.
  #[test]
  fn fetch_pieces_into_assembles_out_of_order_bounds_concurrency_and_handles_short_pieces() {
    let step = slates_store::store::PIECE_BYTES;
    let total_len = step * 6 + 137;
    let expected: Vec<u8> = (0..total_len)
      .map(|i| u8::try_from((i.wrapping_mul(31).wrapping_add(17)) % 251).unwrap())
      .collect();
    let start = 4096_u64;
    let end = start + u64::try_from(total_len).unwrap();
    let specs = super::piece_specs(start, end);
    assert_eq!(specs.len(), 7);

    let peak = assert_out_of_order_bounded_fetch(&specs, start, &expected);
    assert_eq!(
      peak, 3,
      "non-vacuity & bound: concurrency hit and never exceeded max_in_flight=3"
    );

    let short_bytes = 512_usize;
    let (short_at, cancelled) =
      assert_short_piece_cancels_trailing(&specs, start, &expected, short_bytes);
    assert_eq!(short_at, Some(step + short_bytes));
    assert_eq!(
      cancelled, 1,
      "in-flight piece 2 past short piece 1 must be dropped immediately"
    );

    let cap = usize::try_from(slates_archive::format::CHUNK_PAGES).unwrap();
    assert_eq!(super::piece_pipeline_bound(step), 1);
    assert_eq!(super::piece_pipeline_bound(step * 4), 4);
    assert_eq!(super::piece_pipeline_bound(step * (cap + 8)), cap);
  }

  /// W12-D hostile-input integrity test: `read_verified_window` assembles 4 x 64 KiB pieces into
  /// `HashedWindowBuilder` and rejects a 1-byte digest mismatch against `expected_window` with
  /// exact `ReadThroughRefused::Refused(ContentRefused::NotHeld)`.
  #[test]
  fn read_verified_window_rejects_one_byte_digest_mismatch() {
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    crate::git_push::tests::git_repository_on(&daemon, "verify-window");
    let (sent, got) = std::sync::mpsc::channel();
    let (disk, header, parts, (window, bytes, len, root)) =
      crate::daemon::observe_first(&daemon, |state| {
        let window = state
          .vcs_stores
          .content()
          .map_or(1 << 18, slates_vcs::ContentStore::window);
        let bytes: Vec<u8> = (0..2 * window + 123)
          .map(|at| u8::try_from((at * 19 + 7) % 251).unwrap())
          .collect();
        let len = u64::try_from(bytes.len()).unwrap();
        let root = crate::vcs_store::within_budget(state, len, |stores| {
          stores.content_mut().unwrap().put_object(&bytes).unwrap()
        });
        let (header, parts) = payload_changeset(9, bytes.clone());
        (
          state.vcs_disk.clone().unwrap(),
          header,
          parts,
          (window, bytes, len, root),
        )
      });
    assert!(crate::test_store::land_blocking(disk, header, parts));
    crate::daemon::observe_first(&daemon, move |state| {
      crate::vcs_store::within_budget(state, 0, |stores| {
        let content = stores.content_mut().unwrap();
        for id in bytes.chunks(window).map(ContentId::of) {
          assert!(content.mark_landed(&id) && content.let_go(&id).is_ok());
        }
      });
      let waited = Waited {
        pack: root,
        len,
        offset: u64::try_from(window).unwrap(),
      };
      let spec = super::away_window_spec(state, waited)
        .expect("spec ok")
        .expect("window is away");
      let mut corrupt_bytes = bytes[window..2 * window].to_vec();
      corrupt_bytes[77] ^= 0x01;
      let mut corrupt_spec = spec.clone();
      corrupt_spec.expected_window = ContentId::of(&corrupt_bytes);
      let expected_bytes = bytes[window..2 * window].to_vec();
      let task = slates_rt::futures::spawn(async move {
        let good = super::read_verified_window(spec).await;
        let bad = super::read_verified_window(corrupt_spec).await;
        let _ = sent.send((
          good.map(|h| h.into_bytes() == expected_bytes),
          bad.map(|_| ()),
        ));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (good, bad) = got.recv().expect("verified window answered");
    daemon.stop();
    assert_eq!(good, Ok(true), "clean Away window verifies byte-for-byte");
    assert_eq!(
      bad,
      Err(super::ReadThroughRefused::Refused(
        slates_vcs::ContentRefused::NotHeld
      )),
      "1-byte mismatch must reject with ContentRefused::NotHeld"
    );
  }
}
