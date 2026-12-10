//! An answer, written out a slice at a time (A-640 parts 2 and 3): the bytes [`super::serve`] encoded, then, for a
//! fetch that carries a pack, the pack its source writes, framed a packet at a time as the protocol frames it
//! (`Framing`): protocol v2's packfile section on band 1, then its flush ("The packfile section ... is multiplexed
//! using side-band-64k" [gitprotocol-v2]); protocol v0's side-band-64k or side-band on band 1, then a flush
//! (`create_pack_file`); or, under v0 without side-band, the pack's bytes as they are.
//!
//! A step writes at most the room its caller gives it, and any bytes past that wait for the next step, so the caller's
//! room bounds what a step writes. A step calls the pack's source at most once, asking for what the packet being
//! filled still has room for, so one call of the source's bounds a step's work (one turn of A-639's stream, §4.3's
//! step budget). A packet is framed once it is full, to the most data its band carries, the format's own limit
//! (`sideband::MAX_BAND_DATA` for side-band-64k, 995 bytes for side-band's 1000-byte packets), or once the pack has
//! ended; data a call wrote that leaves it short waits in it for the next step's call. So a pack goes out in the fewest
//! packets, the same packets whatever room the caller gives and however the source divides its work, and a call that
//! worked and wrote nothing yet (A-639's stream counting the pack before its header) only ends its step. A source that
//! refuses mid-pack ends the response with git's band-3 words for a pack that could not be finished, after the data it
//! wrote before refusing, as git sends what `pack-objects` wrote before it failed: nothing follows a band-3 packet, and
//! the client stops with them. Without side-band there is no band to say it on, so the pack stops short, as git's
//! does, and the client finds it cut.
//!
//! A pack git's `pack-objects` would die of as it begins (A-640 part 4: a `sparse:oid` filter's blob not resolved or
//! not read) is answered as git's server answers it: what came before the pack, then the dying process's lines as git
//! formats them (`vfreportf`: cut to 4096 bytes, a control byte but a tab and a newline shown as `?`) and relays them
//! (a band-2 packet each read of at most 128 bytes, writes made one after another read together, [`Said`]), then git's
//! band-3 words, and no flush; with no band, what came before the pack alone. What `pack-objects` writes as it reads
//! the filter's name and lives on (a warning) is relayed the same way before the pack.

use super::fetch::{Before, PendingV2, Sections};
use super::v0::{Opened, PendingV0};
use super::visibility::{VisibilityStep, WantVisibility};
use super::{ABORT, PackPlan, PackRefused, PackSource, Refusal, Refused, Served};
use crate::negotiation::{
  Acknowledgments, Answer as NegotiatedAnswer, Counters, Filter, Negotiating, Outcome,
  Refusal as NegotiationRefusal, ShallowInfo,
};
use crate::out::Out;
use crate::pktline::{self, Packet};
use crate::sideband::{self, Band, MAX_BAND_DATA};
use crate::store::{PositionCache, StoreGraph};
use crate::v2::fetch::{Event, Response};
use crate::{Admission, PastAdmission, to_u64};

/// Format: what an error line begins with outside a multiplexed response (`packet_writer_error`).
const ERR: &[u8] = b"ERR ";

/// Format: what git's `die` writes before a dying process's words (`usage.c` `die_message_builtin`), which git's server
/// relays on band 2 when `pack-objects` dies (A-640 part 4).
const FATAL: &[u8] = b"fatal: ";

/// Format: what git's `warning` writes before its words (`usage.c` `warn_builtin`).
pub(super) const WARNING: &[u8] = b"warning: ";

/// Format: what git's `error` writes before its words (`usage.c` `error_builtin`).
pub(super) const ERROR: &[u8] = b"error: ";

/// Format: the most bytes one of git's reported lines takes, its newline last (`usage.c` `vfreportf`'s `msg[4096]`).
const REPORTED: usize = 4096;

/// Format: the most bytes git's server relays of `pack-objects`' error stream in one band-2 packet, a read's worth
/// (`upload-pack.c` `create_pack_file`'s `progress[128]`).
const RELAYED: usize = 128;

/// Format: what git's report shows in place of a control byte other than a tab and a newline (`vfreportf`).
const SHOWN: u8 = b'?';

/// Format: the control bytes git's report keeps: a tab and a newline (`vfreportf`).
const KEPT_CONTROLS: &[u8] = b"\t\n";

/// Format: what ends each of git's reported lines (`vfreportf`).
const NEWLINE: &[u8] = b"\n";

/// Format: the flush packet, four zero digits [gitprotocol-common: "0000 (flush-pkt)"].
const FLUSH: &[u8] = b"0000";

/// Format: the length of the band-3 packet of git's words for a pack that could not be finished: the words, after the
/// packet's length and band byte (a band packet's most less the most data it carries).
const ABORT_PACKET: usize = ABORT
  .len()
  .saturating_add(pktline::MAX_LEN.saturating_sub(MAX_BAND_DATA));

/// Derived: the parts of a request's room one packet's data may take while its pack is framed (A-745, §4.17.1 "A fetch's
/// answer" rule 2: a request's room bounds a slice, never a repository): the data being filled and the packet framed
/// from it, each with as much again for the step that writes it, so a quarter of the room left as the pack begins.
const PACKET_SHARE: u64 = 4;

/// The most data one packet of a pack framed as `framing` carries within a request whose room has `left` bytes when the
/// pack begins: the format's own most where the room holds it four times over ([`PACKET_SHARE`]), else a quarter of the
/// room, at least a byte. A client reads packets of any length up to the format's most, so a smaller room only means more
/// of them.
fn packet_data(framing: Framing, left: u64) -> usize {
  let share = usize::try_from(left / PACKET_SHARE).unwrap_or(usize::MAX);
  framing.data().min(share).max(1)
}

/// The most one framing of packets of `data` bytes holds: a packet, its length and band byte, then the flush after the
/// pack's last data or git's band-3 words, whichever is longer.
fn framed_most(data: usize) -> usize {
  data
    .saturating_add(pktline::MAX_LEN.saturating_sub(MAX_BAND_DATA))
    .saturating_add(longer(FLUSH.len(), ABORT_PACKET))
}

/// The longer of two lengths, for the bounds above.
const fn longer(first: usize, second: usize) -> usize {
  if first > second { first } else { second }
}

/// How an answer frames its pack's data.
#[derive(Clone, Copy, Debug)]
pub(super) enum Framing {
  /// Protocol v2's packfile section, through its grammar: band 1, then the flush.
  V2(Response),
  /// Protocol v0's side-band-64k or side-band: band 1 in packets of at most `data` bytes of the pack, then a flush.
  Band {
    /// The most bytes of the pack one packet carries.
    data: usize,
  },
  /// Protocol v0 without side-band: the pack's bytes as they are, and nothing after them.
  Raw,
}

impl Framing {
  /// The most bytes of the pack one packet carries (clamped to [`MAX_BAND_DATA`]).
  fn data(self) -> usize {
    match self {
      Framing::V2(_) | Framing::Raw => MAX_BAND_DATA,
      Framing::Band { data } => data.min(MAX_BAND_DATA),
    }
  }

  /// Whether the answer has bands to say more than the pack on: every framing but v0's bare pack.
  pub(super) fn is_banded(self) -> bool {
    !matches!(self, Framing::Raw)
  }
}

/// A refusal past an answer's room held for its caller (A-855, [`Answer::holding`]).
struct Held {
  /// Why it is held: the room it ran past, or the let-go window a read of it met.
  cause: HeldFor,
  /// The refusal, answered as it was made if the caller gives up.
  refusal: Refusal,
  /// For one made before the sections the pack follows were written, the words it answers with, kept unwritten; none
  /// for one made after them, which ends the pack with git's band-3 words ([`Answer::abandon`]).
  words: Option<Vec<u8>>,
}

/// Why a refusal is held, not answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeldFor {
  /// It ran past this room (A-855): the answer is made again in a wider one.
  Room(PastAdmission),
  /// A read of it met this let-go window (A-864's readers; main 01a20182's r52): the answer is made again once the
  /// window is brought back.
  Away(crate::store::packed::Waited),
}

/// The room a refusal ran past, where it is one an answer made again in a wider room could avoid (A-855): the answer's
/// own room, the request's as it is read, the negotiation's, or the pack source's as it begins.
fn past_room(refusal: &Refusal) -> Option<PastAdmission> {
  match refusal {
    Refusal::PastAdmission(past)
    | Refusal::Wire(crate::v2::Refusal::PastAdmission(past))
    | Refusal::Negotiation(NegotiationRefusal::PastAdmission(past))
    | Refusal::Pack(PackRefused::PastAdmission(past)) => Some(*past),
    _ => None,
  }
}

/// What a step left to write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Written {
  /// More of the answer is left: step it again.
  More,
  /// The answer is whole: every byte of it is written.
  End,
}

/// One exchange's answer, made by [`super::serve`] and written a slice at a time by [`Answer::write`]. `K` is what its
/// pack's source keeps while it writes the pack.
pub struct Answer<K> {
  /// The bytes encoded when the answer was made: the whole answer, or everything before its pack's data.
  head: Vec<u8>,
  /// How many of them are written.
  head_written: usize,
  /// The pack, for an answer that carries one.
  pack: Option<Streaming<K>>,
  /// Why the exchange was refused, if it was.
  refusal: Option<Refusal>,
  /// How the negotiation went, for a `fetch`.
  counters: Option<Counters>,
  /// Whether the request was a flush alone, which ends the client's session.
  ends_session: bool,
  /// The pack's objects still being chosen, before its source begins (A-745).
  choosing: Option<Box<Choosing>>,
  /// Cooperatively-sliced want visibility verification before negotiation begins (A-958).
  verifying: Option<Box<Verifying>>,
  /// Whether a negotiation refused past its admission before the pack's source begins is held for its caller, not
  /// answered (A-855: a refusal costs time, never an answer; [`Answer::holding`]).
  holds: bool,
  /// The refusal held: the answer stopped, nothing more written but git's keepalive, until its caller answers again in
  /// a wider room ([`Answer::skip_written`]) or gives up ([`Answer::give_up`]).
  held: Option<Held>,
  /// A let-go pack window that paused an active `choosing` negotiation in place (without
  /// discarding `choosing`): the caller brings back the window, calls [`Answer::resume_away`],
  /// and continues stepping the same negotiation with zero restarts; [`Answer::give_up`] answers
  /// the stored refusal if the window cannot be brought back.
  paused_away: Option<(crate::store::packed::Waited, Refusal)>,
  /// The bytes of its head the client already has from an earlier answer to the same request, which this one passes
  /// over as it makes them (A-855: the answer made again is the same answer, byte for byte, under the generation both
  /// were made from).
  already: usize,
}

/// Parsed request held while [`WantVisibility`] proves or classifies non-tip object reachability
/// from visible refs in cooperative turns.
pub(super) enum PendingVerification {
  /// Protocol v2 `fetch`.
  V2(PendingV2),
  /// Protocol v0/v1 stateless fetch.
  V0(PendingV0),
  /// Protocol v2 `object-info`.
  ObjectInfo(super::PendingObjectInfo),
}

impl PendingVerification {
  /// Whether pre-section refusals must be encoded on band 3 (`sideband-all`).
  fn multiplexed(&self) -> bool {
    match self {
      PendingVerification::V2(pending) => pending.multiplexed(),
      PendingVerification::V0(_) | PendingVerification::ObjectInfo(_) => false,
    }
  }

  /// Releases temporary request admission holds when verification aborts early.
  fn release(self, admission: &mut Admission) {
    match self {
      PendingVerification::V2(pending) => pending.release(admission),
      PendingVerification::V0(pending) => pending.release(admission),
      PendingVerification::ObjectInfo(pending) => pending.release(admission),
    }
  }

  /// Completes request setup into the final [`Answer`] once visibility verification finishes.
  fn finish<P: PackSource>(
    self,
    graph: &StoreGraph<'_>,
    served: &Served<'_>,
    packs: &mut P,
    visibility: &WantVisibility,
    admission: &mut Admission,
  ) -> Result<Answer<P::Pack>, Refused> {
    match self {
      PendingVerification::V2(pending) => pending.finish(graph, served, packs, admission),
      PendingVerification::V0(pending) => pending
        .finish(graph, served, packs, admission)
        .map_err(Refused::plain),
      PendingVerification::ObjectInfo(pending) => {
        pending.finish(graph, served, visibility, admission)
      }
    }
  }
}

/// Active object-visibility verification stepped inside [`Answer::write_within`].
pub(super) struct Verifying {
  /// Cooperatively-sliced reachability verifier.
  visibility: WantVisibility,
  /// Continuation constructing the request's answer once visibility verification finishes.
  pending: PendingVerification,
  /// Position cache lent to each step's [`StoreGraph`] and forwarded to [`Choosing`].
  positions: PositionCache,
}

impl Verifying {
  /// Creates a new stepped verification stage for `visibility` and continuation `pending`.
  pub(super) fn new(visibility: WantVisibility, pending: PendingVerification) -> Self {
    Self {
      visibility,
      pending,
      positions: PositionCache::default(),
    }
  }
}

/// Pack encoding options carried from a negotiated request to [`PackPlan`].
#[derive(Clone, Copy, Debug)]
pub(super) struct PackOptions {
  /// `thin-pack`.
  pub(super) thin: bool,
  /// `ofs-delta`.
  pub(super) ofs_delta: bool,
  /// Fresh single-tip `depth=1` shallow snapshot (`PackPlan::shallow_snapshot`).
  pub(super) shallow_snapshot: bool,
}

/// A fetch still being negotiated (A-745, §4.17.1 "A fetch's answer" rule 3): the negotiation (`ready`'s search, the
/// cut, the choice of the pack's objects), stepped within the owner's quantum by [`Answer::write_within`]; what the
/// sections before the pack are written from until they are decided; and what the pack's source begins with once the
/// choice ends: the request's filter, `thin-pack`, `ofs-delta`, the framing and where the response stands.
pub(super) struct Choosing {
  /// The negotiation.
  negotiating: Negotiating<u64, u64>,
  /// What the sections before the pack are written from, until they are written.
  before: Option<Opening>,
  /// The request's filter.
  filter: Option<Filter>,
  /// Pack encoding options (`thin-pack`, `ofs-delta`, `shallow_snapshot`).
  options: PackOptions,
  /// How the pack's data will be framed, once the sections before it are written.
  framing: Option<Framing>,
  /// How many bytes of the response come before the pack.
  at: u64,
  /// The most data one packet of the pack carries, sized as the sections are written ([`packet_data`]).
  packet: usize,
  /// The positions of the ids its walk met lately, lent to each step's graph (A-911).
  positions: PositionCache,
}

impl Choosing {
  /// The negotiation `negotiating`, its sections written from `before` once decided, and what the pack begins with
  /// after it.
  pub(super) fn new(
    negotiating: Negotiating<u64, u64>,
    filter: Option<Filter>,
    options: PackOptions,
    before: Before,
  ) -> Choosing {
    Choosing {
      negotiating,
      before: Some(Opening::V2(before)),
      filter,
      options,
      framing: None,
      at: 0,
      packet: 0,
      positions: PositionCache::default(),
    }
  }
}

impl Choosing {
  /// A protocol v0 or v1 answer's negotiation `negotiating`, its head made by `opening` (its acknowledgments, then the
  /// shallow-update the cut makes), and what the pack begins with after it (A-745 item 3).
  pub(super) fn v0(
    negotiating: Negotiating<u64, u64>,
    filter: Option<Filter>,
    options: PackOptions,
    opening: super::v0::Opening,
  ) -> Choosing {
    Choosing {
      negotiating,
      before: Some(Opening::V0(Box::new(opening))),
      filter,
      options,
      framing: None,
      at: 0,
      packet: 0,
      positions: PositionCache::default(),
    }
  }
}

/// What an answer's head is made from, until it is written: a protocol v2 `fetch`'s sections, or a v0 or v1 answer's
/// acknowledgments and shallow-update.
enum Opening {
  /// Protocol v2.
  V2(Before),
  /// Protocol v0 or v1.
  V0(Box<super::v0::Opening>),
}

impl Opening {
  /// Whether its refusal is said on band 3 (v2's `sideband-all`); v0's never is.
  fn multiplexed(&self) -> bool {
    match self {
      Opening::V2(before) => before.multiplexed,
      Opening::V0(_) => false,
    }
  }
}

/// A pack being framed.
struct Streaming<K> {
  /// What its source keeps.
  source: K,
  /// How the pack's data is framed.
  framing: Framing,
  /// How many bytes of the response come before what is framed next.
  at: u64,
  /// The data of the packet being filled, as its source wrote it, until the packet is full or the pack has ended.
  data: Vec<u8>,
  /// The most data one packet carries ([`packet_data`]).
  packet: usize,
  /// The packet framed and not yet written whole, with the flush after it when it is the pack's last.
  framed: Vec<u8>,
  /// How much of them is written.
  framed_written: usize,
  /// Whether the response's last packet is framed: the flush after the pack, or the band-3 words that end it.
  closed: bool,
}

impl<K> Answer<K> {
  /// An answer whose bytes are all in `head`.
  pub(super) fn whole(head: Vec<u8>) -> Answer<K> {
    Answer {
      head,
      head_written: 0,
      pack: None,
      refusal: None,
      counters: None,
      ends_session: false,
      choosing: None,
      verifying: None,
      holds: false,
      held: None,
      paused_away: None,
      already: 0,
    }
  }

  /// The answer to a flush alone: nothing, and the session's end.
  pub(super) fn end() -> Answer<K> {
    Answer {
      ends_session: true,
      ..Answer::whole(Vec::new())
    }
  }

  /// The answer refusing an exchange: its words in an `ERR` line, or on band 3 in a multiplexed response.
  pub(super) fn refused(refused: Refused) -> Answer<K> {
    let head = error_line(&refused.refusal, refused.multiplexed);
    Answer {
      refusal: Some(refused.refusal),
      ..Answer::whole(head)
    }
  }

  /// The answer git's server gives when `pack-objects` dies as it begins (A-640 part 4: a `sparse:oid` filter's blob
  /// that is not resolved or not read): `head`, everything written before the pack; then, where the answer has a band
  /// to say them on (`banded`), what the dying process writes to its error stream (`said`, its writes while it read
  /// the filter's name; `Refusal::warning`'s line; then `refusal`'s words as its `fatal:` line) as git's server relays
  /// it ([`relay`]), then git's band-3 words, and no flush, as none follows git's. With no band, `head` alone: git's
  /// server writes those lines to its own error stream, and the client finds the pack missing. The packets are charged
  /// to `admission` first. The `fatal:` line joins `said`'s last run when git read nothing since, as it dies at once
  /// of a name that names nothing after it listed an abbreviation's candidates.
  pub(super) fn died(
    mut head: Vec<u8>,
    mut said: Said,
    refusal: Refusal,
    banded: bool,
    admission: &mut Admission,
  ) -> Result<Answer<K>, Refusal> {
    if banded {
      if let Some(words) = refusal.warning() {
        said.write(&reported(WARNING, &words));
        // git frees the blob it read, past its limit, before it dies.
        said.read();
      }
      said.write(&reported(FATAL, &refusal.words()));
      relay(&said, &mut head, admission)?;
      admission
        .charge(sideband::written_len(to_u64(ABORT.len())))
        .map_err(Refusal::PastAdmission)?;
      sideband::write(Band::Error, ABORT, &mut head);
    }
    Ok(Answer {
      refusal: Some(refusal),
      ..Answer::whole(head)
    })
  }

  /// An answer of `head`, then the pack `source` writes, framed as `framing` frames it; under v2 its grammar is where
  /// `head`'s `at` bytes brought it, the packfile section's header last. The two packet buffers are charged to
  /// `admission` first.
  pub(super) fn streaming(
    head: Vec<u8>,
    framing: Framing,
    at: u64,
    source: K,
    admission: &mut Admission,
  ) -> Result<Answer<K>, Refusal> {
    let packet = packet_data(framing, admission.left());
    admission
      .charge(to_u64(packet).saturating_add(to_u64(framed_most(packet))))
      .map_err(Refusal::PastAdmission)?;
    Ok(Answer {
      pack: Some(Streaming {
        source,
        framing,
        at,
        data: Vec::with_capacity(packet),
        packet,
        framed: Vec::with_capacity(framed_most(packet)),
        framed_written: 0,
        closed: false,
      }),
      ..Answer::whole(head)
    })
  }

  /// An answer still being negotiated (`choosing`): nothing written until its sections are decided.
  pub(super) fn choosing(choosing: Choosing) -> Answer<K> {
    Answer {
      choosing: Some(Box::new(choosing)),
      ..Answer::whole(Vec::new())
    }
  }

  /// An answer whose non-tip wants are still being verified for visible-ref reachability in turns.
  pub(super) fn verifying(verifying: Verifying) -> Answer<K> {
    Answer {
      verifying: Some(Box::new(verifying)),
      ..Answer::whole(Vec::new())
    }
  }

  /// Steps [`Self::verifying`] within `spent` and transitions into negotiation/streaming once all
  /// wants are proven visible, or refuses/pauses cleanly on hidden wants, faults, or let-go pack
  /// windows.
  fn verify_wants<P: PackSource<Pack = K>>(
    &mut self,
    served: &Served<'_>,
    packs: &mut P,
    admission: &mut Admission,
    spent: &mut dyn FnMut() -> bool,
  ) {
    let (holds, already) = (self.holds, self.already);
    let Some(mut verifying) = self.verifying.take() else {
      return;
    };
    let positions = core::mem::take(&mut verifying.positions);
    let graph =
      StoreGraph::new(served.repository, served.store, served.refs).with_positions(positions);
    let _ = served.repository.waiting();
    let stepped = verifying.visibility.step(&graph, served, admission, spent);
    let fault = graph.fault();
    let mut positions = graph.into_positions();
    packs.chose(positions.take_counts());
    let stepped = match (stepped, fault) {
      (Ok(VisibilityStep::Paused), _) => Ok(VisibilityStep::Paused),
      (Ok(_), Some(fault)) => Err(Refusal::Store(fault)),
      (other, _) => other,
    };
    match stepped {
      Ok(VisibilityStep::More) => {
        verifying.positions = positions;
        self.verifying = Some(verifying);
      }
      Ok(VisibilityStep::Paused) => {
        self.pause_or_refuse_verifying(verifying, positions, (served, fault), admission);
      }
      Ok(VisibilityStep::Done) => {
        self.complete_verifying(verifying, positions, (served, packs), admission);
      }
      Err(refusal) => {
        let multiplexed = verifying.pending.multiplexed();
        verifying.visibility.release(admission);
        verifying.pending.release(admission);
        *self = Answer::refused(Refused {
          refusal,
          multiplexed,
        });
      }
    }
    self.holds = holds;
    self.already = already;
    if self.maybe_hold_away(served, (0, 0)) {
      return;
    }
    self.hold_refused();
  }

  /// Holds a pre-pack refusal on a let-go pack window when `self.holds` is enabled, or drains
  /// stale waiting state when holding is off. Returns `true` if the refusal was held.
  fn maybe_hold_away(&mut self, served: &Served<'_>, before: (usize, usize)) -> bool {
    if !self.holds {
      let _ = served.repository.waiting();
      return false;
    }
    if self.held.is_none()
      && self.paused_away.is_none()
      && self.pack.is_none()
      && self.refusal.is_some()
      && let Some(waited) = served.repository.waiting()
    {
      self.hold_away(waited, before);
      return true;
    }
    false
  }

  /// Pauses [`Self::verifying`] in place on a let-go pack window when `self.holds` is enabled, or
  /// refuses immediately with `Refusal::Store` / `Refusal::WindowAway`.
  fn pause_or_refuse_verifying(
    &mut self,
    mut verifying: Box<Verifying>,
    positions: PositionCache,
    (served, fault): (&Served<'_>, Option<crate::store::GraphFault>),
    admission: &mut Admission,
  ) {
    if self.holds
      && let Some(waited) = served.repository.waiting()
    {
      let refusal = fault.map_or(Refusal::WindowAway(Some(waited)), Refusal::Store);
      verifying.positions = positions;
      self.verifying = Some(verifying);
      self.paused_away = Some((waited, refusal));
      return;
    }
    let waited = served.repository.waiting();
    let refusal = fault.map_or(Refusal::WindowAway(waited), Refusal::Store);
    let multiplexed = verifying.pending.multiplexed();
    verifying.visibility.release(admission);
    verifying.pending.release(admission);
    *self = Answer::refused(Refused {
      refusal,
      multiplexed,
    });
  }

  /// Completes verification by releasing traversal holds, running the request's continuation, and
  /// releasing any remaining unresolved-set hold.
  fn complete_verifying<P: PackSource<Pack = K>>(
    &mut self,
    mut verifying: Box<Verifying>,
    positions: PositionCache,
    (served, packs): (&Served<'_>, &mut P),
    admission: &mut Admission,
  ) {
    verifying.visibility.release_traversal(admission);
    let graph =
      StoreGraph::new(served.repository, served.store, served.refs).with_positions(positions);
    let finished =
      verifying
        .pending
        .finish(&graph, served, packs, &verifying.visibility, admission);
    verifying.visibility.release(admission);
    let mut positions = graph.into_positions();
    let mut counts = positions.take_counts();
    counts.entries_most = finished.as_ref().map_or(0, Answer::entries_most);
    packs.chose(counts);
    *self = finished.unwrap_or_else(Answer::refused);
    if let Some(choosing) = self.choosing.as_mut() {
      choosing.positions = positions;
    }
  }

  /// Steps the negotiation within `spent` ([`Answer::write_within`]), the repository lent for the step: the sections
  /// before the pack written once they are decided (the acknowledgments alone, and the answer's end, when the server is
  /// not ready); once the choice ends, the pack's source begun from the plan it made. Refused before its sections, the
  /// answer is the refusal alone, as a request refused whole is answered.
  fn choose<P: PackSource<Pack = K>>(
    &mut self,
    served: &Served<'_>,
    packs: &mut P,
    admission: &mut Admission,
    spent: &mut dyn FnMut() -> bool,
  ) {
    // A refusal answered in place of this answer keeps whether it is held, and what the client has (A-855).
    let (holds, already) = (self.holds, self.already);
    let (head_before, written_before) = (self.head.len(), self.head_written);
    self.choose_unit(served, packs, admission, spent);
    self.holds = holds;
    self.already = already;
    // A-864's readers: a refusal whose read met a let-go window is held for it when holding is
    // enabled, before the pack begins.
    if self.maybe_hold_away(served, (head_before, written_before)) {
      return;
    }
    self.hold_refused();
  }

  /// [`Answer::choose`]'s step, its graph resolving ids through the answer's cache of positions (A-911): lent to the
  /// step and kept after it, what it did told to `packs`.
  fn choose_unit<P: PackSource<Pack = K>>(
    &mut self,
    served: &Served<'_>,
    packs: &mut P,
    admission: &mut Admission,
    spent: &mut dyn FnMut() -> bool,
  ) {
    let Some(choosing) = self.choosing.as_mut() else {
      return;
    };
    let positions = core::mem::take(&mut choosing.positions);
    let graph =
      StoreGraph::new(served.repository, served.store, served.refs).with_positions(positions);
    self.choose_on((served, &graph), packs, admission, spent);
    let mut positions = graph.into_positions();
    let mut counts = positions.take_counts();
    counts.entries_most = self.entries_most();
    packs.chose(counts);
    if let Some(choosing) = self.choosing.as_mut() {
      choosing.positions = positions;
    }
  }

  /// The most entries one unit of its walk took so far: its negotiation's while choosing, its outcome's once chosen.
  pub fn entries_most(&self) -> u64 {
    self
      .choosing
      .as_ref()
      .map(|choosing| choosing.negotiating.counters())
      .or(self.counters)
      .map_or(0, |counters| counters.entries_most)
  }

  /// [`Answer::choose_unit`]'s work on `graph`, `served` read through it.
  fn choose_on<P: PackSource<Pack = K>>(
    &mut self,
    (served, graph): (&Served<'_>, &StoreGraph<'_>),
    packs: &mut P,
    admission: &mut Admission,
    spent: &mut dyn FnMut() -> bool,
  ) {
    let Some(choosing) = self.choosing.as_mut() else {
      return;
    };
    if let Some(Opening::V0(opening)) = choosing.before.as_mut() {
      let acknowledged = opening.acknowledge(graph, admission, spent);
      let acknowledged = match graph.fault() {
        Some(fault) => Err(Refusal::Store(fault)),
        None => acknowledged,
      };
      match acknowledged {
        Err(refusal) => return self.refuse_before(refusal),
        Ok(false) => return,
        // No pack follows and no cut is answered: the head is the acknowledgments alone, the negotiation let go.
        Ok(true) if opening.pack_not_due() && !opening.deepens() => {
          self.decide((None, None), admission);
          return;
        }
        Ok(true) => {}
      }
    }
    let Some(choosing) = self.choosing.as_mut() else {
      return;
    };
    // Clear any prior wait before stepping so only a let-go window met by this step triggers a pause.
    let _ = served.repository.waiting();
    let stepped = choosing
      .negotiating
      .step(graph, admission, spent)
      .map_err(Refusal::Negotiation);
    // If the caller holds refusals and the negotiation paused cleanly on a let-go pack window,
    // keep `self.choosing` in place so the caller can bring back that window and resume the exact
    // unit rather than restarting from commit 0.
    if self.holds
      && let Ok(None) = stepped
      && let Some(waited) = served.repository.waiting()
    {
      let refusal = graph
        .fault()
        .map_or(Refusal::WindowAway(Some(waited)), Refusal::Store);
      self.paused_away = Some((waited, refusal));
      return;
    }
    let stepped = match graph.fault() {
      Some(fault) => Err(Refusal::Store(fault)),
      None => stepped,
    };
    let undecided = choosing.before.is_some();
    let outcome = match stepped {
      Err(refusal) if undecided => return self.refuse_before(refusal),
      Err(refusal) => return self.abandon(refusal),
      Ok(outcome) => outcome,
    };
    if undecided {
      let sections = match &outcome {
        Some(Outcome {
          answer: NegotiatedAnswer::Acknowledgments(acknowledgments),
          counters,
        }) => return self.acknowledged(acknowledgments, *counters, admission),
        Some(Outcome {
          answer: NegotiatedAnswer::Pack(pack),
          ..
        }) => Some((pack.acknowledgments.clone(), pack.shallow_info.clone())),
        Some(Outcome {
          answer: NegotiatedAnswer::Nothing,
          counters,
        }) => {
          self.choosing = None;
          self.counters = Some(*counters);
          return;
        }
        None => choosing
          .negotiating
          .sections()
          .map(|(acknowledgments, shallow)| (acknowledgments.cloned(), shallow.cloned())),
      };
      let Some((acknowledgments, shallow)) = sections else {
        return;
      };
      if !self.decide((acknowledgments.as_ref(), shallow.as_ref()), admission) {
        return;
      }
    }
    let Some(outcome) = outcome else {
      return;
    };
    self.counters = Some(outcome.counters);
    let Some(choosing) = self.choosing.take() else {
      return;
    };
    let NegotiatedAnswer::Pack(pack) = outcome.answer else {
      return;
    };
    let Some(framing) = choosing.framing else {
      return;
    };
    let plan = PackPlan {
      runs: &pack.runs,
      objects: &pack.objects,
      held: (!pack.held.is_empty()).then_some(&pack.held),
      filter: choosing.filter.as_ref(),
      thin: choosing.options.thin,
      ofs_delta: choosing.options.ofs_delta,
      shallow_snapshot: choosing.options.shallow_snapshot,
      direct_pack: None,
      whole_repo_filtered: false,
    };
    match packs.begin(served, &plan, admission) {
      Ok(source) => {
        self.pack = Some(Streaming {
          source,
          framing,
          at: choosing.at,
          data: Vec::with_capacity(choosing.packet),
          packet: choosing.packet,
          framed: Vec::with_capacity(framed_most(choosing.packet)),
          framed_written: 0,
          closed: false,
        });
      }
      Err(refused) => {
        self.choosing = Some(choosing);
        self.abandon(Refusal::Pack(refused));
      }
    }
  }

  /// Writes the sections before the pack, decided: the head the pack follows, its framing and the two packet buffers it
  /// is framed through charged to `admission`, as [`Answer::streaming`] charges them; or the answer `pack-objects`
  /// dying gives. Whether the pack is still to come.
  fn decide(
    &mut self,
    sections: (Option<&Acknowledgments>, Option<&ShallowInfo>),
    admission: &mut Admission,
  ) -> bool {
    let Some(before) = self
      .choosing
      .as_mut()
      .and_then(|choosing| choosing.before.take())
    else {
      return false;
    };
    let multiplexed = before.multiplexed();
    let counters = self
      .choosing
      .as_ref()
      .map(|choosing| choosing.negotiating.counters());
    let written = match before {
      Opening::V2(before) => before
        .write(sections, admission)
        .map(|written| match written {
          Sections::Died(answer) => Err(answer),
          Sections::Pack(head, framing, at) => Ok((head, framing, at)),
        }),
      Opening::V0(opening) => match opening.write(sections.1, admission) {
        // No pack is due: the head alone, with no negotiation's counters, as the whole answer is.
        Ok(Opened::NoPack(answer)) => {
          *self = answer;
          return false;
        }
        written => written.map(|opened| match opened {
          Opened::NoPack(answer) | Opened::Whole(answer) => Err(Box::new(answer)),
          Opened::Pack(head, framing) => Ok((head, framing, 0)),
        }),
      },
    }
    .and_then(|written| match written {
      Err(answer) => Ok(Err(answer)),
      Ok((head, framing, at)) => {
        let packet = packet_data(framing, admission.left());
        admission
          .charge(to_u64(packet).saturating_add(to_u64(framed_most(packet))))
          .map_err(Refusal::PastAdmission)?;
        Ok(Ok((head, framing, at, packet)))
      }
    });
    match written {
      Err(refusal) => {
        *self = Answer::refused(Refused {
          refusal,
          multiplexed,
        });
        false
      }
      Ok(Err(died)) => {
        *self = match counters {
          Some(counters) => died.counted(counters),
          None => *died,
        };
        false
      }
      Ok(Ok((head, framing, at, packet))) => {
        self.head = head;
        if let Some(choosing) = self.choosing.as_mut() {
          choosing.framing = Some(framing);
          choosing.at = at;
          choosing.packet = packet;
        }
        true
      }
    }
  }

  /// The acknowledgments alone, the server not ready: the whole answer.
  fn acknowledged(
    &mut self,
    acknowledgments: &Acknowledgments,
    counters: Counters,
    admission: &mut Admission,
  ) {
    let Some(Opening::V2(before)) = self.choosing.take().and_then(|choosing| choosing.before)
    else {
      return;
    };
    match before.acknowledged(acknowledgments, admission) {
      Ok(head) => *self = Answer::whole(head).counted(counters),
      Err(refusal) => self.refuse_before(refusal),
    }
  }

  /// The answer to a negotiation refused before its sections: the refusal alone, as [`Answer::refused`] answers one
  /// refused whole.
  fn refuse_before(&mut self, refusal: Refusal) {
    let multiplexed = self
      .choosing
      .as_ref()
      .and_then(|choosing| choosing.before.as_ref())
      .is_some_and(Opening::multiplexed);
    *self = Answer::refused(Refused {
      refusal,
      multiplexed,
    });
  }

  /// Ends the response of a pack whose choice was refused, or whose source could not begin, after the sections before
  /// it: git's band-3 words where the framing has a band to say them on, else nothing, so the pack is missing; refused
  /// with `refusal`. Their packet is within what [`Answer::choosing`] charged.
  fn abandon(&mut self, refusal: Refusal) {
    // A-855: one held is not ended here; its caller makes the answer again in a wider room, or gives up.
    if self.holds
      && self.pack.is_none()
      && let Some(past) = past_room(&refusal)
    {
      self.held = Some(Held {
        cause: HeldFor::Room(past),
        refusal,
        words: None,
      });
      return;
    }
    if let Some(choosing) = self.choosing.take()
      && choosing.framing.is_some_and(Framing::is_banded)
    {
      sideband::write(Band::Error, ABORT, &mut self.head);
    }
    self.refusal = Some(refusal);
  }

  /// This answer, with how its negotiation went.
  pub(super) fn counted(self, counters: Counters) -> Answer<K> {
    Answer {
      counters: Some(counters),
      ..self
    }
  }

  /// The pack's source, for an answer that carries a pack: what it keeps while it writes, such as a stream's counters
  /// (A-718: which of the store's paths wrote the pack, kept fragments copied or objects encoded afresh).
  pub fn pack_source(&self) -> Option<&K> {
    self.pack.as_ref().map(|pack| &pack.source)
  }

  /// Mutable access to the pack's source for an answer that carries a pack, allowing drivers to
  /// supply BLAKE3-verified read-through bypass windows before stepping [`Self::write_within`].
  pub fn pack_source_mut(&mut self) -> Option<&mut K> {
    self.pack.as_mut().map(|pack| &mut pack.source)
  }

  /// Why the exchange was refused, if it was: the answer then carries the words the client is told.
  pub fn refusal(&self) -> Option<&Refusal> {
    self.refusal.as_ref()
  }

  /// This answer, a negotiation refused past its admission before its pack's source begins held for its caller rather
  /// than answered (A-855, main's ruling of 2026-11-21: a refusal costs time, never an answer): the answer then writes
  /// nothing more but git's keepalive ([`Answer::held`]), and its caller either answers the request again within a wider
  /// room, passing over what this one wrote ([`Answer::skip_written`]), or gives up ([`Answer::give_up`]), which answers
  /// the refusal as it would have been. A refusal once the pack's source began is answered as before: its bytes are out.
  pub fn holding(mut self) -> Answer<K> {
    self.holds = true;
    self.hold_refused();
    self
  }

  /// Holds the answer's refusal, where it is held ([`Answer::holding`]), it ran past a room, nothing of it is written
  /// and no pack's source began: its words kept unwritten for [`Answer::give_up`].
  fn hold_refused(&mut self) {
    if !self.holds || self.held.is_some() || self.head_written > 0 || self.pack.is_some() {
      return;
    }
    let Some(past) = self.refusal.as_ref().and_then(past_room) else {
      return;
    };
    let Some(refusal) = self.refusal.take() else {
      return;
    };
    self.held = Some(Held {
      cause: HeldFor::Room(past),
      refusal,
      words: Some(core::mem::take(&mut self.head)),
    });
  }

  /// Holds the answer's refusal where a read of it met a let-go window (A-864's readers; main 01a20182's r52: git/git's
  /// advertisement and every fetch refused once its pack's windows were let go): before the pack's source begins, the
  /// refusal kept unwritten with the window it met, nothing more written; what the client has (`written_before` of the
  /// head, the head `head_before` long before the unit) kept, as [`Answer::written`] tells it. Its caller brings the
  /// window back and makes the answer again, passing over what this one wrote, the same answer byte for byte under the
  /// same generation (A-855's rule), or gives up ([`Answer::give_up`]), which answers the refusal as it was made.
  fn hold_away(
    &mut self,
    waited: crate::store::packed::Waited,
    (head_before, written_before): (usize, usize),
  ) {
    let Some(refusal) = self.refusal.take() else {
      return;
    };
    // A refusal answered before anything was written keeps its words, as one past its room does; one after keeps the
    // head as written, its band-3 words, if any, dropped.
    let words =
      (written_before == 0 && self.head_written == 0).then(|| core::mem::take(&mut self.head));
    if words.is_none() {
      self.head.truncate(head_before.max(written_before));
      self.head_written = written_before;
    }
    self.held = Some(Held {
      cause: HeldFor::Away(waited),
      refusal,
      words,
    });
  }

  /// The room a held refusal ran past ([`Answer::holding`]), if one is held for its room.
  pub fn held(&self) -> Option<&PastAdmission> {
    self.held.as_ref().and_then(|held| match &held.cause {
      HeldFor::Room(past) => Some(past),
      HeldFor::Away(_) => None,
    })
  }

  /// The let-go window a held refusal's read met (A-864's readers), or that paused an active
  /// negotiation in place, if one is waiting: its caller brings it back and calls
  /// [`Answer::resume_away`] (when resumable in place) or makes the answer again
  /// ([`Answer::skip_written`]), or gives up.
  pub fn held_away(&self) -> Option<crate::store::packed::Waited> {
    if let Some((waited, _)) = self.paused_away {
      return Some(waited);
    }
    self.held.as_ref().and_then(|held| match held.cause {
      HeldFor::Away(waited) => Some(waited),
      HeldFor::Room(_) => None,
    })
  }

  /// Resumes a negotiation that paused in place on a let-go pack window once the caller has
  /// brought that window back: returns `true` if resumed in place (no restart needed), `false`
  /// if the refusal was held after discarding `choosing` and requires a rebuild via
  /// [`Answer::skip_written`].
  pub fn resume_away(&mut self) -> bool {
    self.paused_away.take().is_some()
  }

  /// How many bytes of the answer are written: what an answer made again to the same request passes over
  /// ([`Answer::skip_written`]).
  pub fn written(&self) -> usize {
    self.head_written
  }

  /// This answer, made again to a request an earlier answer had written `bytes` of before it was held (A-855): those
  /// bytes are passed over as this one makes them, the client having them already. Only the bytes before the pack can be
  /// so: an answer is held before its pack's source begins.
  pub fn skip_written(mut self, bytes: usize) -> Answer<K> {
    self.already = bytes;
    self
  }

  /// Gives up a held refusal ([`Answer::holding`]) or an in-place paused wait: answered as it
  /// would have been had it not been held, its words written next. Nothing when nothing is held.
  /// Dropping an active `verifying` state leaves its temporary holds conservatively charged to the
  /// discarded request's [`Admission`].
  pub fn give_up(&mut self) {
    if let Some((_, refusal)) = self.paused_away.take() {
      self.holds = false;
      if let Some(verifying) = self.verifying.take() {
        *self = Answer::refused(Refused {
          refusal,
          multiplexed: verifying.pending.multiplexed(),
        });
        return;
      }
      let undecided = self
        .choosing
        .as_ref()
        .is_some_and(|choosing| choosing.before.is_some());
      if undecided {
        self.refuse_before(refusal);
      } else {
        self.abandon(refusal);
      }
      return;
    }
    let Some(held) = self.held.take() else {
      return;
    };
    self.holds = false;
    match held.words {
      Some(words) => {
        self.head = words;
        self.refusal = Some(held.refusal);
      }
      None => self.abandon(held.refusal),
    }
  }

  /// How a `fetch`'s negotiation went: wants answered in one round, commits walked. `None` for any other exchange.
  pub fn counters(&self) -> Option<Counters> {
    self.counters
  }

  /// Whether the request was a flush alone, with which a client ends its session (an SSH session's last request).
  pub fn ends_session(&self) -> bool {
    self.ends_session
  }

  /// Writes the answer's next bytes to `out`, at most `room` of them, the pack's from `packs` with `served` lent for the
  /// step and what the step holds for a while charged to the request's `admission` (the one it was made within),
  /// `packs` called at most once: whether any are left. A pack that cannot be finished ends with its band-3 words, and
  /// [`Answer::refusal`] then says why.
  pub fn write<P: PackSource<Pack = K>>(
    &mut self,
    served: &Served<'_>,
    packs: &mut P,
    admission: &mut Admission,
    out: &mut impl Out,
    room: usize,
  ) -> Written {
    self.write_within(served, packs, admission, out, room, &mut || false)
  }

  /// [`Answer::write`], a pack whose objects are still being chosen ([`super::serve_in_turns`]) stepped first until
  /// `spent` says the owner's quantum is spent, at least one unit a step, the repository lent for the step alone; the
  /// pack's source begun once the last object is chosen. A choice refused, or a source that cannot begin, after the
  /// sections before the pack were written ends the response with git's band-3 words for a pack that could not be
  /// finished, as a pack refused midway ends.
  pub fn write_within<P: PackSource<Pack = K>>(
    &mut self,
    served: &Served<'_>,
    packs: &mut P,
    admission: &mut Admission,
    out: &mut impl Out,
    room: usize,
    spent: &mut dyn FnMut() -> bool,
  ) -> Written {
    // An answer made again passes over what the client has (A-855), as its head grows to hold it.
    if self.head_written < self.already {
      self.head_written = self.already.min(self.head.len());
    }
    let put = put_from(&self.head, self.head_written, out, room);
    self.head_written = self.head_written.saturating_add(put);
    if self.head_written < self.head.len() {
      return Written::More;
    }
    if self.held.is_some() || self.paused_away.is_some() {
      return Written::More;
    }
    if self.verifying.is_some() {
      self.verify_wants(served, packs, admission, spent);
      return if self.head_written < self.head.len()
        || self.verifying.is_some()
        || self.choosing.is_some()
        || self.pack.is_some()
        || self.held.is_some()
        || self.paused_away.is_some()
      {
        Written::More
      } else {
        Written::End
      };
    }
    if self.choosing.is_some() {
      self.choose(served, packs, admission, spent);
      return if self.head_written < self.head.len()
        || self.choosing.is_some()
        || self.pack.is_some()
        || self.held.is_some()
        || self.paused_away.is_some()
      {
        Written::More
      } else {
        Written::End
      };
    }
    let Some(streaming) = self.pack.as_mut() else {
      return Written::End;
    };
    let left = streaming.put_framed(out, room.saturating_sub(put));
    if left > 0 && streaming.wants_data() {
      if let Err(refusal) = streaming.frame_next(served, packs, admission) {
        self.refusal = Some(refusal);
      }
      streaming.put_framed(out, left);
    }
    streaming.written()
  }

  /// Returns `(head, band_packet_cap)` when this answer is at the fresh start of an unrefused,
  /// unpaused, unheld pack stream (`head_written == 0`, `already == 0`, no bytes staged in
  /// `Streaming`), enabling fused side-band framing and exact wire-length calculation:
  /// - `band_packet_cap == Some(cap)` for banded framings (`Framing::V2` and `Framing::Band`),
  ///   where `cap` is the exact configured positive per-packet payload ceiling (`streaming.packet`,
  ///   bounded by [`MAX_BAND_DATA`]);
  /// - `band_packet_cap == None` for `Framing::Raw` (unframed pack bytes with no trailing flush).
  pub fn direct_pack_wire_spec(&self) -> Option<(&[u8], Option<core::num::NonZeroUsize>)> {
    if !self.is_fresh_unpaused() || self.refusal.is_some() {
      return None;
    }
    self.pack_start_wire_spec()
  }

  /// Returns `(remaining_head, band_packet_cap)` when this answer has an unrefused, unpaused,
  /// unheld pack stream at byte 0 (`streaming` has buffered and framed zero bytes), including
  /// multi-turn negotiated fetches (`blob:limit`) whose pre-pack header was already emitted.
  pub fn pack_start_wire_spec(&self) -> Option<(&[u8], Option<core::num::NonZeroUsize>)> {
    let streaming = self.fresh_pack_streaming()?;
    let band_packet_cap = if streaming.framing.is_banded() {
      Some(core::num::NonZeroUsize::new(
        streaming.packet.min(MAX_BAND_DATA),
      )?)
    } else {
      None
    };
    let head_start = if self.head_written == 0 && self.already > 0 {
      self.already.min(self.head.len())
    } else {
      self.head_written.min(self.head.len())
    };
    Some((self.head.get(head_start..)?, band_packet_cap))
  }

  /// Returns the active [`Streaming`] handle iff this answer is unrefused, unpaused, unheld, and
  /// has not buffered or framed any pack bytes yet.
  fn fresh_pack_streaming(&self) -> Option<&Streaming<K>> {
    if self.refusal.is_some()
      || self.choosing.is_some()
      || self.verifying.is_some()
      || self.held.is_some()
      || self.paused_away.is_some()
    {
      return None;
    }
    let streaming = self.pack.as_ref()?;
    if streaming.closed
      || !streaming.data.is_empty()
      || !streaming.framed.is_empty()
      || streaming.framed_written > 0
    {
      return None;
    }
    Some(streaming)
  }

  /// Computes the exact total HTTP/wire byte length (`head` + framed pack bytes + trailing flush
  /// when banded) emitted by this fresh pack-streaming answer for a pack of `pack_len` raw bytes,
  /// honoring `Framing::{V2, Band { data }, Raw}`, the configured `streaming.packet` limit
  /// ([`packet_data`]), and `pack_len == 0` using checked `u64` arithmetic.
  ///
  /// Returns `None` if this answer is not at the fresh start of an unrefused pack stream or on
  /// `u64` overflow.
  pub fn direct_pack_reply_len(&self, pack_len: u64) -> Option<u64> {
    let (head, band_packet_cap) = self.direct_pack_wire_spec()?;
    let head_len = u64::try_from(head.len()).ok()?;
    let pack_wire = framed_pack_len(band_packet_cap, pack_len)?;
    head_len.checked_add(pack_wire)
  }

  /// Exact total wire byte length for a complete, non-streaming answer already materialized in
  /// `self.head` (advertisements, `ls-refs`, `object-info`, or pre-pack refusals) before any byte
  /// has been written; `None` while negotiating, verifying, paused, held, or streaming a pack.
  pub fn whole_reply_len(&self) -> Option<u64> {
    if !self.is_fresh_unpaused() || self.pack.is_some() {
      return None;
    }
    u64::try_from(self.head.len()).ok()
  }

  /// Whether no bytes have been emitted or skipped and no async negotiation, verification, room
  /// hold, or away-window pause is active.
  fn is_fresh_unpaused(&self) -> bool {
    self.head_written == 0
      && self.already == 0
      && self.choosing.is_none()
      && self.verifying.is_none()
      && self.held.is_none()
      && self.paused_away.is_none()
  }

  /// Writes git's keepalive to `out` where the answer may carry one now: an empty band-1 packet, as git 2.50.1's
  /// `create_pack_file` writes `0005\1` while `pack-objects` is silent (`uploadpack.keepAlive`; A-722's keepalive on
  /// the fetch). It may stand only inside a banded pack's section, between its packets: once everything before the pack
  /// is written, while the pack's objects are still chosen, or while its source has framed nothing new and the pack is
  /// not closed. Anywhere before the `packfile` section git's client reads it as an empty line where a section's name
  /// must stand (`crate::v2::fetch`'s module doc), and v0's bare pack has no band to carry it. Whether it was written.
  pub fn write_keepalive(&self, out: &mut impl Out) -> bool {
    if self.head_written < self.head.len() {
      return false;
    }
    let due = match (self.choosing.as_deref(), self.pack.as_ref()) {
      (Some(choosing), _) => {
        choosing.before.is_none() && choosing.framing.is_some_and(Framing::is_banded)
      }
      (None, Some(streaming)) => streaming.framing.is_banded() && streaming.wants_data(),
      (None, None) => false,
    };
    // One band byte is far within what a packet's data holds, so the write is never refused.
    due && pktline::write(Packet::Data(&[Band::Data.byte()]), out).is_ok()
  }
}

impl<K> Streaming<K> {
  /// Puts what is framed and not yet written into `out`, at most `room` bytes of it: the room left.
  fn put_framed(&mut self, out: &mut impl Out, room: usize) -> usize {
    let put = put_from(&self.framed, self.framed_written, out, room);
    self.framed_written = self.framed_written.saturating_add(put);
    room.saturating_sub(put)
  }

  /// Whether everything framed is written and the pack is not closed, so its source is what a step asks next.
  fn wants_data(&self) -> bool {
    self.framed_written >= self.framed.len() && !self.closed
  }

  /// What a step left: the end once the pack is closed and everything framed is written.
  fn written(&self) -> Written {
    if self.closed && self.framed_written >= self.framed.len() {
      Written::End
    } else {
      Written::More
    }
  }

  /// Asks the source once for the pack's next data, as much as the packet being filled has room for, and frames the
  /// packet once it is full or the pack has ended, the flush after its last; data that leaves it short waits in it for
  /// the next step's call, so every packet but the last carries its band's most however the source divides its work.
  /// When the source refuses, frames the band-3 words that end the response, refused with why the pack ended early.
  fn frame_next<P: PackSource<Pack = K>>(
    &mut self,
    served: &Served<'_>,
    packs: &mut P,
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    self.framed.clear();
    self.framed_written = 0;
    let room = self.packet.saturating_sub(self.data.len());
    match packs.write(served, &mut self.source, admission, &mut self.data, room) {
      Ok(true) if self.data.len() < self.packet => Ok(()),
      Ok(more) => self
        .frame_data(more)
        .or_else(|refusal| self.end_early(refusal)),
      Err(refused) => self.end_refused(refused),
    }
  }

  /// Frames the packet's data, and what ends the pack when it was the last; the data is taken.
  fn frame_data(&mut self, more: bool) -> Result<(), Refusal> {
    match self.framing {
      Framing::V2(mut response) => {
        if !self.data.is_empty() {
          let wrote = response
            .write(&Event::Pack(&self.data), self.at, &mut self.framed)
            .map_err(Refusal::Wire)?;
          self.at = self.at.saturating_add(wrote);
        }
        if !more {
          let wrote = response
            .write(&Event::Flush, self.at, &mut self.framed)
            .map_err(Refusal::Wire)?;
          self.at = self.at.saturating_add(wrote);
        }
        self.framing = Framing::V2(response);
      }
      Framing::Band { .. } => {
        sideband::write(Band::Data, &self.data, &mut self.framed);
        if !more {
          self.framed.extend_from_slice(FLUSH);
        }
      }
      Framing::Raw => self.framed.extend_from_slice(&self.data),
    }
    self.data.clear();
    self.closed = !more;
    Ok(())
  }

  /// Ends the pack early because its source refused: the data it wrote before refusing goes out first, in its packet,
  /// as git sends what `pack-objects` wrote before it failed, then git's band-3 words. Refused with the source's
  /// refusal, or with why that data could not be framed.
  fn end_refused(&mut self, refused: PackRefused) -> Result<(), Refusal> {
    match self.frame_data(true) {
      Ok(()) => self.abort(Refusal::Pack(refused)),
      Err(refusal) => self.end_early(refusal),
    }
  }

  /// Ends the response with git's band-3 words for a pack that could not be finished, in place of anything framed and
  /// not written: refused with `refusal`.
  fn end_early(&mut self, refusal: Refusal) -> Result<(), Refusal> {
    self.framed.clear();
    self.framed_written = 0;
    self.abort(refusal)
  }

  /// Puts git's band-3 words for a pack that could not be finished after what is framed, or, with no band to say them
  /// on, nothing, so the pack stops short: the response ends there, refused with `refusal`.
  fn abort(&mut self, refusal: Refusal) -> Result<(), Refusal> {
    if self.framing.is_banded() {
      sideband::write(Band::Error, ABORT, &mut self.framed);
    }
    self.closed = true;
    Err(refusal)
  }
}

/// What git's `pack-objects` writes to its error stream before its pack or its death, kept as git's server reads it
/// (A-640 part 4; `create_pack_file` reads at most `RELAYED` bytes a read): writes made one after another reach the
/// pipe together, so a read takes as much of them as it holds; git reading an object between two writes lets its
/// server read the first before the second comes, so no read spans two runs of writes. Stock git's own recordings show
/// both (`fixtures/fetch-sparse-*`): a refname warning and its advice read together; an abbreviation's `error:` line
/// read alone before git reads the candidates it lists, then its advice and the `fatal:` line together; a refname
/// warning before git reads the object it names, and the `fatal:` line after it, read apart.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Said {
  /// The runs of writes made with no object read between them, each whole, in order.
  runs: Vec<Vec<u8>>,
  /// Whether git read an object since the last write, so the next write begins a run.
  read_since: bool,
}

impl Said {
  /// Adds a write: to the last run, unless git read an object since it.
  pub(super) fn write(&mut self, bytes: &[u8]) {
    match self.runs.last_mut() {
      Some(run) if !self.read_since => run.extend_from_slice(bytes),
      _ => self.runs.push(bytes.to_vec()),
    }
    self.read_since = false;
  }

  /// Marks that git reads an object, or frees one, before its next write.
  pub(super) fn read(&mut self) {
    self.read_since = true;
  }

  /// Each read git's server makes of the writes: at most `RELAYED` bytes, never across two runs.
  pub(super) fn reads(&self) -> impl Iterator<Item = &[u8]> {
    self.runs.iter().flat_map(|run| run.chunks(RELAYED))
  }
}

/// Puts what `said` holds after `out` on band 2 as git's server relays it: a packet each read ([`Said::reads`]); the
/// packets charged to `admission` first.
pub(super) fn relay(
  said: &Said,
  out: &mut Vec<u8>,
  admission: &mut Admission,
) -> Result<(), Refusal> {
  let len = said
    .reads()
    .map(|read| sideband::written_len(to_u64(read.len())))
    .fold(0, u64::saturating_add);
  admission.charge(len).map_err(Refusal::PastAdmission)?;
  for read in said.reads() {
    sideband::write(Band::Progress, read, out);
  }
  Ok(())
}

/// The line git's `vfreportf` writes for `words` after `prefix`: the words cut to what its buffer holds, each control
/// byte but a tab and a newline shown as `?`, and a newline last.
pub(super) fn reported(prefix: &[u8], words: &[u8]) -> Vec<u8> {
  let most = REPORTED
    .saturating_sub(prefix.len())
    .saturating_sub(NEWLINE.len());
  let kept = words.get(..most).unwrap_or(words);
  let mut line = Vec::with_capacity(
    prefix
      .len()
      .saturating_add(kept.len())
      .saturating_add(NEWLINE.len()),
  );
  line.extend_from_slice(prefix);
  line.extend(
    kept
      .iter()
      .map(|byte| if shown_as_is(*byte) { *byte } else { SHOWN }),
  );
  line.extend_from_slice(NEWLINE);
  line
}

/// Whether git's report shows `byte` as it is: any byte but a control byte (git's `iscntrl`: below a space, and DEL),
/// a tab and a newline excepted.
fn shown_as_is(byte: u8) -> bool {
  !byte.is_ascii_control() || KEPT_CONTROLS.contains(&byte)
}

/// Puts the bytes of `bytes` from `from` on into `out`, at most `room` of them: how many it put.
fn put_from(bytes: &[u8], from: usize, out: &mut impl Out, room: usize) -> usize {
  let rest = bytes.get(from..).unwrap_or_default();
  let chunk = rest.get(..room).unwrap_or(rest);
  out.put(chunk);
  chunk.len()
}

/// The line a refusal is answered with: `ERR <words>`, or its words on band 3 in a multiplexed response
/// (`packet_writer_error`), cut to what one packet carries.
fn error_line(refusal: &Refusal, multiplexed: bool) -> Vec<u8> {
  let words = refusal.words();
  let mut line = Vec::new();
  if multiplexed {
    sideband::write(
      Band::Error,
      words.get(..MAX_BAND_DATA).unwrap_or(&words),
      &mut line,
    );
    return line;
  }
  let text = [ERR, &words].concat();
  // The text is cut to what a packet's data holds, so the write cannot be refused; were it refused, the answer would be
  // empty rather than malformed.
  if pktline::write(
    Packet::Data(text.get(..pktline::MAX_DATA).unwrap_or(&text)),
    &mut line,
  )
  .is_err()
  {
    line.clear();
  }
  line
}

/// Computes the exact framed wire byte length for `pack_len` raw pack bytes under optional banded
/// packet payload limit `band_packet_cap` (`None` = raw v0 with no headers or flush; `Some(cap)` =
/// band-1 pkt-lines of at most `cap` payload bytes plus trailing `0000` flush) using checked `u64`
/// arithmetic.
fn framed_pack_len(band_packet_cap: Option<core::num::NonZeroUsize>, pack_len: u64) -> Option<u64> {
  let Some(cap) = band_packet_cap else {
    return Some(pack_len);
  };
  let packet_cap = u64::try_from(cap.get()).ok()?;
  let band_overhead = u64::try_from(pktline::MAX_LEN.checked_sub(MAX_BAND_DATA)?).ok()?;
  let flush_len = u64::try_from(FLUSH.len()).ok()?;
  let packets = pack_len.div_ceil(packet_cap);
  let framing_bytes = packets.checked_mul(band_overhead)?;
  pack_len.checked_add(framing_bytes)?.checked_add(flush_len)
}

#[cfg(test)]
mod direct_pack_reply_len_tests {
  use super::*;
  use crate::object_name::ObjectFormat;
  use crate::store::Repository;
  use crate::v2::fetch::{Event, Response};
  use slates_vcs::ContentStore;

  /// Fixed-size deterministic byte source driving `Answer::write` in arbitrary chunk sizes.
  struct SlicePack {
    total: usize,
    sent: usize,
    step: usize,
  }

  struct SlicePackSource;

  impl PackSource for SlicePackSource {
    type Pack = SlicePack;

    fn begin(
      &mut self,
      _served: &Served<'_>,
      _plan: &PackPlan<'_>,
      _admission: &mut Admission,
    ) -> Result<SlicePack, PackRefused> {
      Ok(SlicePack {
        total: 0,
        sent: 0,
        step: 1,
      })
    }

    fn write(
      &mut self,
      _served: &Served<'_>,
      pack: &mut SlicePack,
      _admission: &mut Admission,
      out: &mut Vec<u8>,
      room: usize,
    ) -> Result<bool, PackRefused> {
      let left = pack.total.saturating_sub(pack.sent);
      let take = left.min(room).min(pack.step);
      for offset in 0..take {
        let idx = pack.sent.saturating_add(offset);
        let byte = idx
          .checked_rem(251)
          .and_then(|value| u8::try_from(value).ok())
          .unwrap_or(0);
        out.push(byte);
      }
      pack.sent = pack.sent.saturating_add(take);
      Ok(pack.sent < pack.total)
    }
  }

  fn v2_pack_head(multiplexed: bool) -> (Vec<u8>, Framing, u64) {
    let mut response = Response::new(ObjectFormat::Sha1, multiplexed);
    let mut head = Vec::new();
    let at = response
      .write(
        &Event::Header(crate::v2::Line::lf(crate::v2::fetch::Section::Packfile)),
        0,
        &mut head,
      )
      .expect("packfile header");
    (head, Framing::V2(response), at)
  }

  fn drain_answer(
    answer: &mut Answer<SlicePack>,
    served: &Served<'_>,
    admission: &mut Admission,
    write_room: usize,
  ) -> Vec<u8> {
    let mut packs = SlicePackSource;
    let mut wire = Vec::new();
    loop {
      let written = answer.write(served, &mut packs, admission, &mut wire, write_room);
      if written == Written::End {
        break;
      }
    }
    assert!(
      answer.refusal().is_none(),
      "unexpected refusal: {:?}",
      answer.refusal()
    );
    wire
  }

  fn assert_exact_len(
    label: &str,
    (head, framing, at): (Vec<u8>, Framing, u64),
    admission_room: u64,
    pack_len: usize,
    step: usize,
  ) {
    let repo = Repository::new(ObjectFormat::Sha1);
    let store = ContentStore::new(1 << 20, 4096).expect("content store");
    let served = Served {
      repository: &repo,
      store: &store,
      refs: &[],
      head: b"refs/heads/main",
    };
    let mut admission = Admission::new(admission_room);
    let source = SlicePack {
      total: pack_len,
      sent: 0,
      step,
    };
    let mut answer =
      Answer::streaming(head, framing, at, source, &mut admission).expect("streaming");
    let predicted = answer
      .direct_pack_reply_len(to_u64(pack_len))
      .expect("fresh direct_pack_reply_len");
    let wire = drain_answer(&mut answer, &served, &mut admission, 4096);
    assert_eq!(
      to_u64(wire.len()),
      predicted,
      "{label}: pack_len={pack_len} admission_room={admission_room} step={step}"
    );
    assert!(
      answer.direct_pack_reply_len(to_u64(pack_len)).is_none(),
      "{label}: closed answer must return None"
    );
  }

  /// W13.2-A1 (a): Differential wire-identity oracle across `V2`, `V2 + sideband-all`,
  /// `Band(65515)`, `Band(995)`, `Raw`, tight `packet_data` admission rooms, and all boundary pack
  /// lengths (`0, 1, 994, 995, 996, 65514, 65515, 65516, > 2 MiB`).
  #[test]
  fn direct_pack_reply_len_matches_actual_wire_bytes_across_all_framings_and_boundaries() {
    let boundaries = [
      0usize,
      1,
      994,
      995,
      996,
      65_514,
      65_515,
      65_516,
      (2 << 20) + 37,
    ];
    let wide = 16_u64 << 20;
    for &pack_len in &boundaries {
      assert_exact_len("v2", v2_pack_head(false), wide, pack_len, 16_384);
      assert_exact_len(
        "v2-sideband-all",
        v2_pack_head(true),
        wide,
        pack_len,
        65_515,
      );
      assert_exact_len(
        "band-64k",
        (
          b"0008NAK\n".to_vec(),
          Framing::Band {
            data: MAX_BAND_DATA,
          },
          0,
        ),
        wide,
        pack_len,
        13_107,
      );
      assert_exact_len(
        "band-995",
        (b"0008NAK\n".to_vec(), Framing::Band { data: 995 }, 0),
        wide,
        pack_len,
        512,
      );
      assert_exact_len(
        "raw",
        (b"0008NAK\n".to_vec(), Framing::Raw, 0),
        wide,
        pack_len,
        7_777,
      );
    }

    // Tight admission rooms where `packet_data` shrinks well below 995 and 65515 (proving 65515
    // is never hardcoded).
    for (tight_room, expected_packet) in [(400_u64, 100usize), (200_u64, 50usize)] {
      for &pack_len in &[0usize, 1, 49, 50, 51, 99, 100, 101, 995, 1_500] {
        let mut probe_adm = Admission::new(tight_room);
        let (head, framing, at) = v2_pack_head(false);
        let probe = Answer::streaming(
          head.clone(),
          framing,
          at,
          SlicePack {
            total: pack_len,
            sent: 0,
            step: 23,
          },
          &mut probe_adm,
        )
        .expect("tight streaming");
        let (_, cap) = probe.direct_pack_wire_spec().expect("wire spec");
        assert_eq!(cap.map(core::num::NonZeroUsize::get), Some(expected_packet));
        assert_exact_len("v2-tight", (head, framing, at), tight_room, pack_len, 23);
        assert_exact_len(
          "band-995-tight",
          (b"0008NAK\n".to_vec(), Framing::Band { data: 995 }, 0),
          tight_room,
          pack_len,
          17,
        );
      }
    }
  }

  /// W13.2-A1 (a): Checked `u64` overflow and non-fresh answer states return `None`, while
  /// complete non-pack answers expose `whole_reply_len`.
  #[test]
  fn direct_pack_reply_len_rejects_overflow_and_non_fresh_states() {
    let mut admission = Admission::new(1 << 20);
    let (head, framing, at) = v2_pack_head(false);
    let mut answer = Answer::streaming(
      head,
      framing,
      at,
      SlicePack {
        total: 100,
        sent: 0,
        step: 100,
      },
      &mut admission,
    )
    .expect("streaming");
    assert!(
      answer.direct_pack_reply_len(u64::MAX).is_none(),
      "u64::MAX must return None on checked arithmetic overflow"
    );
    assert!(answer.whole_reply_len().is_none());

    // Partial write invalidates fresh direct_pack_reply_len.
    let repo = Repository::new(ObjectFormat::Sha1);
    let store = ContentStore::new(1 << 20, 4096).expect("content store");
    let served = Served {
      repository: &repo,
      store: &store,
      refs: &[],
      head: b"refs/heads/main",
    };
    let mut out = Vec::new();
    let mut packs = SlicePackSource;
    let _ = answer.write(&served, &mut packs, &mut admission, &mut out, 4);
    assert!(answer.direct_pack_reply_len(100).is_none());

    // Non-pack whole answer returns None from direct_pack_reply_len and exact len from whole_reply_len.
    let whole: Answer<()> = Answer::whole(b"000eversion 2\n0000".to_vec());
    assert!(whole.direct_pack_reply_len(0).is_none());
    assert_eq!(whole.whole_reply_len(), Some(18));
  }
}
