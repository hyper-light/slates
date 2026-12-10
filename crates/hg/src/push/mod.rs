//! A push's `unbundle` (A-641; §4.17.3 "Push" steps 1 to 4 and 7, piece 5), part 1: what a client's bundle2 asks, read
//! part by part as 7.2's part handlers read it ([`read`]); the race checks it carries, judged against the served view
//! the push read ([`check`]); and the reply 7.2's server writes for each outcome ([`reply`]). Part 2: its changegroup
//! verified against what the repository holds ([`verify`]), and the work each line's or bookmark's move makes, its
//! trees laid out from flat manifests and compared by A-618's builder ([`tree`]). Part 3 (A-657): what the repository
//! holds read from its index ([`held`]), which lines, bookmarks and phases a verified push moves and what its reply
//! counts ([`classify`]), and its revisions kept in a fork of the index that replaces it once the push commits
//! ([`commit`]); the landing on each green's own log at the positions the push read (A-642, A-635's append) is
//! slates-server's (`hg_push`), where the policy and the hooks run at their points.
//!
//! **Sources** (read 2026-11-19 in the wheel of Mercurial 7.2 that uv installs, CPython 3.12, on the Mac Studio; each
//! file's SHA-256 in `docs/wip/research/mercurial-server.md` §20) \[C\]: `bundle2.py` (`_gethandler`, `_processpart`,
//! `processbundle`), `bundle2_part_handlers.py` (each handler, the parameters it names and the race checks' words),
//! `wireprotov1server.py` (`unbundle`: the reply to each refusal), `exchange.py` (`check_heads`, `unbundle`) and
//! `changegroup.py` (`apply`: the change in heads a reply counts).
//!
//! **A part and its handler.** 7.2 routes a part by its type in lower case to the handler registered for it. A
//! mandatory part (an upper-case letter in its type) that no handler takes is refused as unsupported content naming
//! its type in lower case, and so is a mandatory parameter its handler does not name, the unknown names sorted
//! (`BundleUnknownFeatureError`, answered `error:unsupportedcontent`); an advisory part or parameter nobody knows is
//! passed over. [`read`] takes the parts a push carries: `replycaps`, the four checks, `changegroup`, `phase-heads`,
//! `bookmarks`, `pushkey`, `obsmarkers`, `pushvars` and `output`, each payload decoded by piece 1's codecs (A-514,
//! A-545) and kept in stream order, since 7.2 handles the parts, and answers them, in that order.
//!
//! **Stricter than 7.2, each on purpose.** A part 7.2 handles only in a pull or in a reply (`listkeys`, `hgtagsfnodes`,
//! `cache:rev-branch-cache`, `stream2`, `remote-changegroup`, the `reply:` and `error:` parts) has no handler in a push
//! here, so a mandatory one is refused as unsupported and an advisory one passed over; 7.2 would act on it, and no
//! stock client sends one in a push. A changegroup part is taken once, and in versions `01` to `03` only (§4.17.3 "The
//! wire surface"). A payload its codec refuses, a number parameter that is no number, and a `targetphase` other than
//! public or draft are refused by kind, where 7.2's handlers fail with an exception and its server with them. A
//! mandatory part inside another (an interruption) is refused as unsupported: 7.2 runs it outside the push's
//! operation, and no stock client interrupts a push.
//!
//! **Bounds (§4.9).** Everything kept is charged to the request's [`Admission`] before it is made: the list of parts,
//! each decoded vector, each name and value copied, and a payload that arrived in several chunks, joined. A payload in
//! one chunk is decoded where it lies.
//!
//! **A changegroup's payload, once** (A-997). A push of a whole history is nearly all changegroup, and a 7.2 client sends
//! it in 32 KiB chunks of its part, so reading it out of a body its caller keeps holds it twice: 154 MiB more for
//! Mercurial's own history. A caller that owns the body gives it up instead ([`OwnedBundle`]): the bundle is read in
//! place ([`read_in_place`]), every other part as ever and the changegroup's chunks only found, and once the caller is
//! done with the body's bytes they are moved together at its front ([`Gathering`]), each toward the front and over bytes
//! no longer needed. No second payload is made or charged. A compressed bundle is inflated into bytes of its own first,
//! and gathered there.
//!
//! **A bundle read as `unbundle` reads it** ([`read_bundle`], A-680 part 2b; 7.2's `exchange.readbundle`,
//! `bundle2.getunbundler` and `wireprotov1server.unbundle` \[C\]): its four-byte header first. A bundle2 (`HG20`) is made
//! plain ([`crate::compression::plain`]), decoded and read part by part; a refusal there is answered with the error part
//! 7.2's processing answers ([`Refusal::refused`]): an unknown mandatory stream parameter, part or parameter as
//! `error:unsupportedcontent`, every other fault as `error:abort` in slates' words naming it, where 7.2 aborts in its
//! reader's (`stream ended unexpectedly`, with byte counts slates does not keep). A bundle1 (`HG10`, or a headerless one
//! beginning with NUL, which 7.2 reads as `HG10UN`) is refused as bundle2 required, as a 7.2 server whose `server.bundle1`
//! is off refuses it. Anything else is answered as 7.2 answers an abort before bundle2's processing (its `pusherr`), in
//! 7.2's words: `stream: not a Mercurial bundle`, `unknown bundle version` and the version, or `stream ended
//! unexpectedly` for fewer than four bytes. What a push came to is an [`Outcome`], which each transport frames.
//!
//! **Golden vectors.** `fixtures/push/` holds what stock 7.2 sent and answered over SSH (made by
//! `make-push-fixtures.sh`, its command in its header, checked by its `SHA256SUMS`): a bookmark moved, a draft
//! published, a plain push, three races made by sending a recorded session again after another client moved a head, a
//! bookmark or a phase, a new head refused by 7.2's own `reject_new_heads`, and an unknown mandatory part and parameter.
//! Each request is read as 7.2's listing shows it, each race found in 7.2's words, and each reply written as 7.2 wrote
//! it.

pub(crate) mod chain_read;
pub mod check;
pub mod chunked;
pub mod classify;
pub mod commit;
pub mod compose;
pub mod held;
pub mod intake;
pub mod made;
pub(crate) mod manifest_row;
pub mod pins;
pub mod reply;
pub mod sized;
pub mod tree;
pub mod verify;

use core::ops::Range;
use std::borrow::Cow;

use crate::bundle2::{self, Bundle2, Part};
use crate::changegroup::Version;
use crate::compression;
use crate::decimal::Decimal;
use crate::phases::{Phase, PhaseHead};
use crate::read::to_u64;
use crate::{Admission, Node, PastAdmission, bookmarks, heads, phases, pushkey};

/// Format: the parameters 7.2's `changegroup` handler names (`@parthandler(b'changegroup', ...)`).
const CHANGEGROUP_PARAMS: [&[u8]; 6] = [
  b"version",
  b"nbchanges",
  b"exp-sidedata",
  b"exp-wanted-sidedata",
  b"treemanifest",
  b"targetphase",
];

/// Format: the parameters 7.2's `pushkey` handler names, the four [`pushkey::PARAMETERS`].
const PUSHKEY_PARAMS: [&[u8]; 4] = pushkey::PARAMETERS;

/// Format: what 7.2 puts before a `pushvars` key, which it upper-cases (`bundle2getvars`).
const USERVAR: &[u8] = b"USERVAR_";

/// Which handler takes a part.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Handler {
  /// `replycaps`.
  ReplyCaps,
  /// `check:heads`.
  CheckHeads,
  /// `check:updated-heads`.
  CheckUpdatedHeads,
  /// `check:phases`.
  CheckPhases,
  /// `check:bookmarks`.
  CheckBookmarks,
  /// `changegroup`.
  Changegroup,
  /// `phase-heads`.
  PhaseHeads,
  /// `bookmarks`.
  Bookmarks,
  /// `pushkey`.
  Pushkey,
  /// `obsmarkers`.
  Obsmarkers,
  /// `pushvars`.
  Pushvars,
  /// `output`.
  Output,
}

/// A part type a push's handler takes, the parameters it names, and its handler.
type HandlerEntry = (&'static [u8], &'static [&'static [u8]], Handler);

/// Format: the part types a push's handlers take, as 7.2 registers them (lower case), with the parameters each handler
/// names (`@parthandler`, `bundle2_part_handlers.py`); every other type has no handler in a push (module docs).
const HANDLERS: [HandlerEntry; 12] = [
  (b"replycaps", &[], Handler::ReplyCaps),
  (b"check:heads", &[], Handler::CheckHeads),
  (b"check:updated-heads", &[], Handler::CheckUpdatedHeads),
  (b"check:phases", &[], Handler::CheckPhases),
  (b"check:bookmarks", &[], Handler::CheckBookmarks),
  (b"changegroup", &CHANGEGROUP_PARAMS, Handler::Changegroup),
  (b"phase-heads", &[], Handler::PhaseHeads),
  (b"bookmarks", &[], Handler::Bookmarks),
  (b"pushkey", &PUSHKEY_PARAMS, Handler::Pushkey),
  (b"obsmarkers", &[], Handler::Obsmarkers),
  (b"pushvars", &[], Handler::Pushvars),
  (b"output", &[], Handler::Output),
];

/// A bookmark as a push names it: its name, and its node or none for "no bookmark" (a deletion, or a check that it is
/// missing).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookmarkAt {
  /// The name, as sent.
  pub name: Vec<u8>,
  /// The node, or none.
  pub node: Option<Node>,
}

/// A `changegroup` part: its version, its parameters and its payload, which the push's verification decodes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangegroupPart {
  /// The changegroup's version (`version`, `01` when absent).
  pub version: Version,
  /// The changesets the client says it holds (`nbchanges`), which 7.2 reads only for its progress.
  pub changesets: Option<u64>,
  /// The phase the client asks its changesets to take (`targetphase`): public or draft.
  pub target_phase: Option<Phase>,
  /// Whether the client says it carries tree manifests (`treemanifest`).
  pub tree_manifests: bool,
  /// The payload: the changegroup's bytes.
  pub payload: Vec<u8>,
}

/// A `pushkey` part's request, as sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushkeyAsk {
  /// The namespace.
  pub namespace: Vec<u8>,
  /// The key.
  pub key: Vec<u8>,
  /// The value the client saw.
  pub old: Vec<u8>,
  /// The value it asks for.
  pub new: Vec<u8>,
}

/// What a part a handler took asks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asks {
  /// `replycaps`: a reply is wanted; the client's bundle2 capability blob, as sent.
  ReplyCaps(Vec<u8>),
  /// `check:heads`: the repository's heads are exactly these.
  CheckHeads(Vec<Node>),
  /// `check:updated-heads`: each of these is still the head of a branch.
  CheckUpdatedHeads(Vec<Node>),
  /// `check:phases`: each node is still in its phase.
  CheckPhases(Vec<PhaseHead>),
  /// `check:bookmarks`: each bookmark still names its node, or is still missing.
  CheckBookmarks(Vec<BookmarkAt>),
  /// `changegroup`: the changesets, manifests and file revisions.
  Changegroup(ChangegroupPart),
  /// `phase-heads`: each head and its ancestors move to its phase.
  PhaseHeads(Vec<PhaseHead>),
  /// `bookmarks`: each bookmark set to its node, or deleted.
  Bookmarks(Vec<BookmarkAt>),
  /// `pushkey`: one key moved from the value the client saw to another.
  Pushkey(PushkeyAsk),
  /// `obsmarkers`: the markers' bytes, as sent (decoded with the markers, piece 7).
  Obsmarkers(Vec<u8>),
  /// `pushvars`: each variable as the push's hooks see it (`USERVAR_` and the key upper-cased) and its value.
  Pushvars(Vec<(Vec<u8>, Vec<u8>)>),
  /// `output`: words a client printed into its bundle, which 7.2 prints on the server; a push keeps nothing of them.
  Output,
}

/// A part a push's handler took.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Taken {
  /// The part's id, which a reply names (`in-reply-to`).
  pub id: u32,
  /// Whether the part was mandatory: a mandatory `pushkey` that does not move refuses the push.
  pub mandatory: bool,
  /// What it asks.
  pub asks: Asks,
}

/// What one `unbundle` asks: the parts its handlers took, in stream order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unbundle {
  /// The parts, in stream order.
  pub parts: Vec<Taken>,
}

impl Unbundle {
  /// The client's bundle2 capabilities if it asked for a reply (`replycaps`); 7.2 writes reply parts only then.
  pub fn reply_caps(&self) -> Option<&[u8]> {
    self.parts.iter().find_map(|taken| match &taken.asks {
      Asks::ReplyCaps(caps) => Some(caps.as_slice()),
      _ => None,
    })
  }

  /// The changegroup part and its id, if the push carries one.
  pub fn changegroup(&self) -> Option<(u32, &ChangegroupPart)> {
    self.parts.iter().find_map(|taken| match &taken.asks {
      Asks::Changegroup(part) => Some((taken.id, part)),
      _ => None,
    })
  }

  /// The changegroup's version and bytes, moved out (A-729 part 2: the intake owns them, and gives them back for the
  /// push's record); the part keeps its id and parameters, its payload left empty. None where the push carries none.
  pub fn take_changegroup(&mut self) -> Option<(Version, Vec<u8>)> {
    self
      .parts
      .iter_mut()
      .find_map(|taken| match &mut taken.asks {
        Asks::Changegroup(part) => Some((part.version, core::mem::take(&mut part.payload))),
        _ => None,
      })
  }
}

/// A payload a part's codec refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fault {
  /// A `check:heads` or `check:updated-heads` payload.
  Heads(heads::Refusal),
  /// A `check:phases` or `phase-heads` payload.
  Phases(phases::Refusal),
  /// A `check:bookmarks` or `bookmarks` payload.
  Bookmarks(bookmarks::Refusal),
  /// A `pushkey` part's parameters.
  Pushkey(pushkey::Refusal),
}

/// Why a push's bundle was refused before any of it was judged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
  /// A mandatory part no handler of a push takes, or a mandatory part with a mandatory parameter its handler does not
  /// name: 7.2's `BundleUnknownFeatureError`, answered `error:unsupportedcontent`.
  Unsupported {
    /// The part's type, in lower case, as 7.2 names it.
    parttype: Vec<u8>,
    /// The parameters its handler does not name, sorted; empty for a part no handler takes.
    params: Vec<Vec<u8>>,
  },
  /// A part's payload or parameters its codec refused.
  Payload {
    /// The part's id.
    id: u32,
    /// What its codec found.
    fault: Fault,
  },
  /// A second `changegroup` part: a push carries one.
  SecondChangegroup {
    /// The second part's id.
    id: u32,
  },
  /// A changegroup version 7.2 does not define, or one a push does not take (`04`, `05`).
  ChangegroupVersion {
    /// The part's id.
    id: u32,
    /// The version named.
    version: Vec<u8>,
  },
  /// A `nbchanges` or `targetphase` parameter that is no number its field holds.
  Parameter {
    /// The part's id.
    id: u32,
    /// The parameter.
    key: &'static [u8],
  },
  /// A `targetphase` other than public or draft: a secret changeset never reaches the server (§4.17.3 decision 3).
  TargetPhase {
    /// The part's id.
    id: u32,
    /// The phase's number.
    number: i32,
  },
  /// More than the request's admission had left.
  PastAdmission(PastAdmission),
}

impl From<PastAdmission> for Refusal {
  fn from(past: PastAdmission) -> Self {
    Self::PastAdmission(past)
  }
}

/// Format: the first two bytes of every bundle, and the versions after them that 7.2's push reads: bundle1's, and
/// bundle2's (`exchange.readbundle`, `bundle2.formatmap`).
const BUNDLE_MAGIC: &[u8; MAGIC_LEN] = b"HG";
/// Format: the bytes of a bundle's magic.
const MAGIC_LEN: usize = 2;
/// Format: see [`BUNDLE_MAGIC`].
const BUNDLE1_VERSION: &[u8] = b"10";
/// Format: see [`BUNDLE_MAGIC`].
const BUNDLE2_VERSION: &[u8] = b"20";
/// Format: the first byte of the versions 7.2 hands to its bundle2 reader, which knows only [`BUNDLE2_VERSION`].
const BUNDLE2_FAMILY: u8 = b'2';
/// Format: the byte a headerless bundle1 begins with, which 7.2 reads as `HG10UN` (`changegroup.headerlessfixup`).
const HEADERLESS: u8 = 0;
/// Format: a bundle's header: its magic and its version.
const HEADER_LEN: usize = 4;

/// 7.2's words for a push's stream that is no bundle (`exchange.readbundle`'s `%s: not a Mercurial bundle`, its file
/// name `stream`), for a version it does not read (`%s: unknown bundle version %s`, and `bundle2.getunbundler`'s
/// `unknown bundle version %s`), and for a stream shorter than its header (`changegroup.readexactly`).
const NOT_A_BUNDLE: &[u8] = b"stream: not a Mercurial bundle";
/// See [`NOT_A_BUNDLE`].
const STREAM_PREFIX: &[u8] = b"stream: ";
/// See [`NOT_A_BUNDLE`].
const UNKNOWN_VERSION: &[u8] = b"unknown bundle version ";
/// See [`NOT_A_BUNDLE`].
const ENDED_EARLY: &[u8] = b"stream ended unexpectedly (got ";
/// See [`NOT_A_BUNDLE`].
const ENDED_EXPECTED: &[u8] = b" bytes, expected ";
/// See [`NOT_A_BUNDLE`].
const ENDED_CLOSE: &[u8] = b")";

/// Slates' words before the fault of a push's bundle2 that could not be read, where 7.2 aborts in its reader's.
const UNREAD: &[u8] = b"the push's bundle could not be read: ";

/// What a push came to, as 7.2's `wireprotov1server.unbundle` answers it before its transport frames it (module docs;
/// A-680 part 2b).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
  /// Accepted: its reply.
  Accepted(reply::Reply),
  /// Refused as its bundle2 was processed: its reply, holding the error part 7.2 answers with.
  Refused(reply::Reply),
  /// Refused before its bundle2 was processed (its `heads` argument no longer holds, or its bundle is none 7.2 reads),
  /// in these words: 7.2's `pusherr`.
  Unprocessed(Vec<u8>),
  /// A bundle1, where bundle2 is required: 7.2's `bundle2required`.
  Bundle1,
}

impl Outcome {
  /// The outcome of a push refused with `refused`'s error part, nothing salvaged.
  pub fn refused(refused: &reply::Refused) -> Outcome {
    Outcome::Refused(reply::Reply::refused(&[], refused))
  }
}

/// Why a push's bundle was not read: the outcome refusing it, and where more than its room was asked, what was asked of
/// what was left, which a caller that knows what bounds the room answers in words of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unread {
  /// The outcome.
  pub outcome: Outcome,
  /// What was asked past the room, where that is why.
  pub past: Option<PastAdmission>,
}

impl From<Outcome> for Unread {
  /// A bundle refused whatever its room.
  fn from(outcome: Outcome) -> Unread {
    Unread {
      outcome,
      past: None,
    }
  }
}

impl From<Refusal> for Unread {
  /// A bundle whose parts could not be read.
  fn from(refusal: Refusal) -> Unread {
    Unread {
      outcome: Outcome::refused(&refusal.refused()),
      past: match refusal {
        Refusal::PastAdmission(past) => Some(past),
        _ => None,
      },
    }
  }
}

/// Reads a push's bundle as 7.2's `unbundle` reads it (module docs): the parts a push's handlers take ([`read`]), or the
/// outcome refusing it.
pub fn read_bundle(bundle: &[u8], admission: &mut Admission) -> Result<Unbundle, Outcome> {
  let plain = plain_bundle(bundle, admission).map_err(|unread| unread.outcome)?;
  let decoded = decoded(&plain, admission).map_err(|unread| unread.outcome)?;
  read(&decoded, admission).map_err(|refusal| Outcome::refused(&refusal.refused()))
}

/// A push's bundle made plain ([`crate::compression::plain`]), its header judged first.
fn plain_bundle<'a>(bundle: &'a [u8], admission: &mut Admission) -> Result<Cow<'a, [u8]>, Unread> {
  let Some(header) = bundle.first_chunk::<HEADER_LEN>() else {
    return Err(Outcome::Unprocessed(ended_early(bundle.len())).into());
  };
  if let Some(refused) = unread_header(header) {
    return Err(refused.into());
  }
  compression::plain(bundle, admission).map_err(plain_refused)
}

/// A push's bundle2, plain, decoded.
fn decoded<'a>(plain: &'a [u8], admission: &mut Admission) -> Result<Bundle2<'a>, Unread> {
  Bundle2::decode(plain, admission).map_err(|refusal| stream_refused(&refusal))
}

/// A push's bundle in bytes the push owns (module docs, "A changegroup's payload, once"): a request's body, the bundle
/// what follows the arguments an HTTP client may put at its front (`X-HgArgs-Post`).
#[derive(Debug)]
pub struct OwnedBundle {
  /// The body.
  body: Vec<u8>,
  /// Where the bundle begins in it, at most its length.
  at: usize,
}

impl OwnedBundle {
  /// The bundle that begins at `at` of `body`: empty, and refused as an empty bundle is, where `at` is past its end.
  pub fn new(body: Vec<u8>, at: usize) -> Self {
    let at = at.min(body.len());
    Self { body, at }
  }

  /// The bundle's bytes, as the client sent them.
  pub fn bytes(&self) -> &[u8] {
    self.body.get(self.at..).unwrap_or_default()
  }
}

/// A push's bundle read in place ([`read_in_place`]): what it asks, its changegroup's payload still in the bundle.
#[derive(Debug)]
pub struct InPlace {
  /// The bundle.
  bundle: OwnedBundle,
  /// What it asks, the changegroup's payload left empty.
  unbundle: Unbundle,
  /// The bundle made plain, where it arrived compressed.
  inflated: Option<Vec<u8>>,
  /// Where the payload's chunks lie in the plain bundle, in order.
  chunks: Vec<Range<usize>>,
}

/// Reads `bundle` as [`read_bundle`] reads one, and refuses it alike, but for its changegroup's payload: that is found,
/// not copied, and [`InPlace::gathering`] takes it out of the bundle's own bytes. What `admission` is asked for is what
/// is made beside those bytes: a compressed bundle's plain ones, the decoded parts and the other payloads.
pub fn read_in_place(bundle: OwnedBundle, admission: &mut Admission) -> Result<InPlace, Unread> {
  let plain = plain_bundle(bundle.bytes(), admission)?;
  let decoded = decoded(&plain, admission)?;
  let mut chunks = Vec::new();
  let mut find = |bundle: &Bundle2<'_>, index: usize, admission: &mut Admission| {
    chunks = bundle.payload_places(&plain, index, admission)?;
    Ok(Vec::new())
  };
  let unbundle = read_taking(&decoded, admission, &mut find)?;
  let inflated = match plain {
    Cow::Borrowed(_) => None,
    Cow::Owned(inflated) => Some(inflated),
  };
  Ok(InPlace {
    bundle,
    unbundle,
    inflated,
    chunks,
  })
}

impl InPlace {
  /// The bundle's bytes as the client sent them: what names the push, read before [`InPlace::gathering`] moves them.
  pub fn bytes(&self) -> &[u8] {
    self.bundle.bytes()
  }

  /// Gives up the bundle's bytes for its changegroup's payload.
  pub fn gathering(self) -> Gathering {
    let (bytes, at) = match self.inflated {
      Some(inflated) => (inflated, 0),
      None => (self.bundle.body, self.bundle.at),
    };
    Gathering {
      unbundle: self.unbundle,
      bytes,
      at,
      chunks: self.chunks.into_iter(),
      moving: 0..0,
      gathered: 0,
    }
  }
}

/// A changegroup's payload being moved together at the front of the bytes that carried it, a piece a step (module docs).
#[derive(Debug)]
pub struct Gathering {
  /// What the push asks, the payload put in once gathered.
  unbundle: Unbundle,
  /// The bytes: the payload gathered so far, then what they held.
  bytes: Vec<u8>,
  /// Where the plain bundle begins in them.
  at: usize,
  /// The chunks not begun, each after the one before.
  chunks: std::vec::IntoIter<Range<usize>>,
  /// What is left of the chunk begun.
  moving: Range<usize>,
  /// How much of the payload is gathered: never past the next chunk's beginning, its header and the chunks before it
  /// lying between.
  gathered: usize,
}

impl Gathering {
  /// Moves the next piece of the payload, at most `most` bytes of it and one at least; false once none is left.
  pub fn step(&mut self, most: usize) -> bool {
    if self.moving.is_empty() {
      let Some(next) = self.chunks.next() else {
        return false;
      };
      self.moving = self.at.saturating_add(next.start)..self.at.saturating_add(next.end);
    }
    let end = self
      .moving
      .end
      .min(self.moving.start.saturating_add(most.max(1)));
    let piece = self.moving.start..end;
    let len = piece.len();
    self.bytes.copy_within(piece, self.gathered);
    self.gathered = self.gathered.saturating_add(len);
    self.moving.start = end;
    true
  }

  /// What the push asks, its payload whole, moving what is left of it first.
  pub fn finish(mut self) -> Unbundle {
    while self.step(usize::MAX) {}
    self.bytes.truncate(self.gathered);
    let part = self
      .unbundle
      .parts
      .iter_mut()
      .find_map(|taken| match &mut taken.asks {
        Asks::Changegroup(part) => Some(part),
        _ => None,
      });
    if let Some(part) = part {
      count_owned(to_u64(self.gathered));
      part.payload = self.bytes;
    }
    self.unbundle
  }
}

std::thread_local! {
  /// The bytes of changegroup payloads [`Gathering`] left where they arrived on this thread: the non-vacuity counter.
  static OWNED_BODY_BYTES: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Counts `bytes` of a payload gathered where it arrived.
fn count_owned(bytes: u64) {
  OWNED_BODY_BYTES.with(|total| total.set(total.get().saturating_add(bytes)));
}

/// The bytes of changegroup payloads gathered where they arrived on this thread since the last call, begun again at
/// zero: what each spared its push a copy of.
pub fn take_owned_body_bytes() -> u64 {
  OWNED_BODY_BYTES.with(|total| total.replace(0))
}

/// What 7.2 answers a push whose bundle's `header` is not bundle2's (module docs); none for bundle2's.
fn unread_header(header: &[u8; HEADER_LEN]) -> Option<Outcome> {
  let Some((magic, version)) = header.split_first_chunk::<MAGIC_LEN>() else {
    return Some(Outcome::Unprocessed(NOT_A_BUNDLE.to_vec()));
  };
  if magic != BUNDLE_MAGIC {
    let headerless = header.first() == Some(&HEADERLESS);
    return Some(if headerless {
      Outcome::Bundle1
    } else {
      Outcome::Unprocessed(NOT_A_BUNDLE.to_vec())
    });
  }
  if version == BUNDLE1_VERSION {
    return Some(Outcome::Bundle1);
  }
  (version != BUNDLE2_VERSION).then(|| Outcome::Unprocessed(unknown_version(version)))
}

/// 7.2's words for a bundle `version` it does not read: its bundle2 reader's for a version beginning `2`, else
/// `readbundle`'s, naming the stream.
fn unknown_version(version: &[u8]) -> Vec<u8> {
  let prefix: &[u8] = if version.first() == Some(&BUNDLE2_FAMILY) {
    &[]
  } else {
    STREAM_PREFIX
  };
  [prefix, UNKNOWN_VERSION, version].concat()
}

/// A bundle2 [`crate::compression::plain`] refused: its stream's parameters as the decoder refuses them, and every other
/// fault as an abort.
fn plain_refused(refusal: compression::Refusal) -> Unread {
  let past = match &refusal {
    compression::Refusal::Bundle2(refusal) => return stream_refused(refusal),
    compression::Refusal::PastAdmission(past)
    | compression::Refusal::Stream(compression::StreamRefusal::PastAdmission { past, .. }) => {
      Some(*past)
    }
    _ => None,
  };
  Unread {
    outcome: Outcome::refused(&unread(&refusal)),
    past,
  }
}

/// 7.2's words for a stream of `got` bytes, fewer than a bundle's header.
fn ended_early(got: usize) -> Vec<u8> {
  let mut words = ENDED_EARLY.to_vec();
  words.extend_from_slice(Decimal::unsigned(to_u64(got)).as_bytes());
  words.extend_from_slice(ENDED_EXPECTED);
  words.extend_from_slice(Decimal::unsigned(to_u64(HEADER_LEN)).as_bytes());
  words.extend_from_slice(ENDED_CLOSE);
  words
}

/// A bundle2 stream its decoder refused: an unknown mandatory stream parameter as 7.2's `BundleUnknownFeatureError`
/// (`error:unsupportedcontent` naming it, no part), every other fault as an abort.
fn stream_refused(refusal: &bundle2::Refusal) -> Unread {
  let (refused, past) = match refusal {
    bundle2::Refusal::UnknownMandatoryParameter { name } => (
      reply::Refused::Unsupported {
        parttype: None,
        params: vec![name.clone()],
      },
      None,
    ),
    bundle2::Refusal::PastAdmission(past) => (unread(refusal), Some(*past)),
    other => (unread(other), None),
  };
  Unread {
    outcome: Outcome::refused(&refused),
    past,
  }
}

/// `error:abort` naming `fault` in slates' words (module docs).
fn unread(fault: &impl core::fmt::Debug) -> reply::Refused {
  let mut message = UNREAD.to_vec();
  message.extend_from_slice(format!("{fault:?}").as_bytes());
  reply::Refused::Abort {
    message,
    hint: None,
  }
}

impl Refusal {
  /// The error part 7.2's server answers the refusal with (module docs): a part or parameter no handler takes as
  /// `error:unsupportedcontent`, every other fault as `error:abort` in slates' words naming it.
  pub fn refused(&self) -> reply::Refused {
    match self {
      Refusal::Unsupported { parttype, params } => reply::Refused::Unsupported {
        parttype: Some(parttype.clone()),
        params: params.clone(),
      },
      other => unread(other),
    }
  }
}

/// Reads what a push's bundle2 asks (module docs): every part its handlers take, in stream order, each decoded; a
/// mandatory part or parameter no handler takes refused as 7.2 refuses it, and an advisory one passed over.
pub fn read(bundle: &Bundle2<'_>, admission: &mut Admission) -> Result<Unbundle, Refusal> {
  read_taking(bundle, admission, &mut copied_payload)
}

/// What takes the payload of a changegroup part, by its index, from its bundle.
type TakePayload<'t> =
  dyn FnMut(&Bundle2<'_>, usize, &mut Admission) -> Result<Vec<u8>, Refusal> + 't;

/// [`read`], a changegroup's payload taken by `take`.
fn read_taking(
  bundle: &Bundle2<'_>,
  admission: &mut Admission,
  take: &mut TakePayload<'_>,
) -> Result<Unbundle, Refusal> {
  if let Some(nested) = bundle
    .parts
    .iter()
    .find(|part| part.depth > 0 && part.is_mandatory())
  {
    return Err(unsupported(nested, Vec::new()));
  }
  admission.charge_items::<Taken>(bundle.top_level().count())?;
  let mut parts = Vec::with_capacity(bundle.top_level().count());
  for (index, part) in bundle.top_level() {
    let Some(handler) = handler_of(part)? else {
      continue;
    };
    let asks = asks(handler, (bundle, index, part), admission, take)?;
    if let Asks::Changegroup(_) = asks
      && parts
        .iter()
        .any(|taken: &Taken| matches!(taken.asks, Asks::Changegroup(_)))
    {
      return Err(Refusal::SecondChangegroup { id: part.id });
    }
    parts.push(Taken {
      id: part.id,
      mandatory: part.is_mandatory(),
      asks,
    });
  }
  Ok(Unbundle { parts })
}

/// The handler a part goes to: none for an advisory part no handler takes, or one with a mandatory parameter its
/// handler does not name; a mandatory such part refused as 7.2's `_gethandler` refuses it.
fn handler_of(part: &Part<'_>) -> Result<Option<Handler>, Refusal> {
  let Some((_, known, handler)) = HANDLERS.iter().find(|(name, _, _)| part.is(name)) else {
    return if part.is_mandatory() {
      Err(unsupported(part, Vec::new()))
    } else {
      Ok(None)
    };
  };
  let mut unknown: Vec<Vec<u8>> = part
    .mandatory()
    .iter()
    .filter(|param| !known.contains(&param.key))
    .map(|param| param.key.to_vec())
    .collect();
  if unknown.is_empty() {
    return Ok(Some(*handler));
  }
  if !part.is_mandatory() {
    return Ok(None);
  }
  unknown.sort();
  Err(unsupported(part, unknown))
}

/// The refusal of `part` as unsupported content, its type in lower case.
fn unsupported(part: &Part<'_>, params: Vec<Vec<u8>>) -> Refusal {
  Refusal::Unsupported {
    parttype: part.kind.to_ascii_lowercase(),
    params,
  }
}

/// What part `index`, which `handler` takes, asks, a changegroup's payload taken by `take`.
fn asks(
  handler: Handler,
  (bundle, index, part): (&Bundle2<'_>, usize, &Part<'_>),
  admission: &mut Admission,
  take: &mut TakePayload<'_>,
) -> Result<Asks, Refusal> {
  let id = part.id;
  Ok(match handler {
    Handler::ReplyCaps => Asks::ReplyCaps(owned(&whole(bundle, index, admission)?, admission)?),
    Handler::CheckHeads => {
      Asks::CheckHeads(nodes(&whole(bundle, index, admission)?, id, admission)?)
    }
    Handler::CheckUpdatedHeads => {
      Asks::CheckUpdatedHeads(nodes(&whole(bundle, index, admission)?, id, admission)?)
    }
    Handler::CheckPhases => Asks::CheckPhases(phase_heads(
      &whole(bundle, index, admission)?,
      id,
      admission,
    )?),
    Handler::CheckBookmarks => Asks::CheckBookmarks(bookmarks_of(
      &whole(bundle, index, admission)?,
      id,
      admission,
    )?),
    Handler::Changegroup => {
      Asks::Changegroup(changegroup_of((bundle, index, part), admission, take)?)
    }
    Handler::PhaseHeads => Asks::PhaseHeads(phase_heads(
      &whole(bundle, index, admission)?,
      id,
      admission,
    )?),
    Handler::Bookmarks => Asks::Bookmarks(bookmarks_of(
      &whole(bundle, index, admission)?,
      id,
      admission,
    )?),
    Handler::Pushkey => Asks::Pushkey(pushkey_of(part, admission)?),
    Handler::Obsmarkers => Asks::Obsmarkers(owned(&whole(bundle, index, admission)?, admission)?),
    Handler::Pushvars => Asks::Pushvars(pushvars_of(part, admission)?),
    Handler::Output => Asks::Output,
  })
}

/// Part `index`'s payload whole: borrowed where it arrived in one chunk, joined (charged first) where in several.
fn whole<'a>(
  bundle: &Bundle2<'a>,
  index: usize,
  admission: &mut Admission,
) -> Result<Cow<'a, [u8]>, Refusal> {
  let mut chunks = bundle.payload(index);
  match (chunks.next(), chunks.next()) {
    (None, _) => Ok(Cow::Borrowed(&[])),
    (Some(only), None) => Ok(Cow::Borrowed(only)),
    (Some(_), Some(_)) => Ok(Cow::Owned(bundle.payload_bytes(index, admission)?)),
  }
}

/// `bytes` copied, charged first.
fn owned(bytes: &[u8], admission: &mut Admission) -> Result<Vec<u8>, Refusal> {
  admission.charge(to_u64(bytes.len()))?;
  Ok(bytes.to_vec())
}

/// The nodes a heads payload names.
fn nodes(payload: &[u8], id: u32, admission: &mut Admission) -> Result<Vec<Node>, Refusal> {
  let heads = heads::decode(payload).map_err(|fault| Refusal::Payload {
    id,
    fault: Fault::Heads(fault),
  })?;
  admission.charge_items::<Node>(heads.len())?;
  Ok(heads.collect())
}

/// The entries a phases payload holds.
fn phase_heads(
  payload: &[u8],
  id: u32,
  admission: &mut Admission,
) -> Result<Vec<PhaseHead>, Refusal> {
  let entries = phases::decode(payload).map_err(|fault| Refusal::Payload {
    id,
    fault: Fault::Phases(fault),
  })?;
  admission.charge_items::<PhaseHead>(entries.clone().count())?;
  Ok(entries.collect())
}

/// The entries a bookmarks payload holds, each name copied; the entries and the names' bytes charged first.
fn bookmarks_of(
  payload: &[u8],
  id: u32,
  admission: &mut Admission,
) -> Result<Vec<BookmarkAt>, Refusal> {
  let entries = bookmarks::decode(payload).map_err(|fault| Refusal::Payload {
    id,
    fault: Fault::Bookmarks(fault),
  })?;
  let names = entries.clone().fold(0_u64, |total, entry| {
    total.saturating_add(to_u64(entry.name.len()))
  });
  admission.charge_items::<BookmarkAt>(entries.clone().count())?;
  admission.charge(names)?;
  Ok(
    entries
      .map(|entry| BookmarkAt {
        name: entry.name.to_vec(),
        node: entry.node,
      })
      .collect(),
  )
}

/// A `pushkey` part's request, copied.
fn pushkey_of(part: &Part<'_>, admission: &mut Admission) -> Result<PushkeyAsk, Refusal> {
  let request = pushkey::request(part).map_err(|fault| Refusal::Payload {
    id: part.id,
    fault: Fault::Pushkey(fault),
  })?;
  Ok(PushkeyAsk {
    namespace: owned(request.namespace, admission)?,
    key: owned(request.key, admission)?,
    old: owned(request.old, admission)?,
    new: owned(request.new, admission)?,
  })
}

/// A push variable: its name as the push's hooks see it, and its value.
type Pushvar = (Vec<u8>, Vec<u8>);

/// A `pushvars` part's variables: its advisory parameters, each key upper-cased behind `USERVAR_` (`bundle2getvars`).
fn pushvars_of(part: &Part<'_>, admission: &mut Admission) -> Result<Vec<Pushvar>, Refusal> {
  let advisory = part.advisory();
  let bytes = advisory.iter().fold(0_u64, |total, param| {
    total
      .saturating_add(to_u64(USERVAR.len()))
      .saturating_add(to_u64(param.key.len()))
      .saturating_add(to_u64(param.value.len()))
  });
  admission.charge_items::<Pushvar>(advisory.len())?;
  admission.charge(bytes)?;
  Ok(
    advisory
      .iter()
      .map(|param| {
        let key = [USERVAR, param.key.to_ascii_uppercase().as_slice()].concat();
        (key, param.value.to_vec())
      })
      .collect(),
  )
}

/// A changegroup part's payload copied out of a bundle its caller keeps: the only chunk copied, or several joined.
fn copied_payload(
  bundle: &Bundle2<'_>,
  index: usize,
  admission: &mut Admission,
) -> Result<Vec<u8>, Refusal> {
  match whole(bundle, index, admission)? {
    Cow::Owned(joined) => Ok(joined),
    Cow::Borrowed(only) => owned(only, admission),
  }
}

/// A `changegroup` part: its version (`01` to `03` taken), its numbers, and its payload, taken by `take`.
fn changegroup_of(
  (bundle, index, part): (&Bundle2<'_>, usize, &Part<'_>),
  admission: &mut Admission,
  take: &mut TakePayload<'_>,
) -> Result<ChangegroupPart, Refusal> {
  let id = part.id;
  let named = part.param(b"version");
  let version = Version::from_part_param(named)
    .ok()
    .filter(|version| matches!(version, Version::V01 | Version::V02 | Version::V03))
    .ok_or_else(|| Refusal::ChangegroupVersion {
      id,
      version: named.unwrap_or_default().to_vec(),
    })?;
  let changesets = number(part, b"nbchanges")?;
  let target_phase = target_phase(part)?;
  let payload = take(bundle, index, admission)?;
  Ok(ChangegroupPart {
    version,
    changesets,
    target_phase,
    tree_manifests: part.param(b"treemanifest").is_some(),
    payload,
  })
}

/// The decimal number parameter `key` holds, none when absent; refused when it is no number a `u64` holds.
fn number(part: &Part<'_>, key: &'static [u8]) -> Result<Option<u64>, Refusal> {
  part
    .param(key)
    .map(|value| {
      core::str::from_utf8(value)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or(Refusal::Parameter { id: part.id, key })
    })
    .transpose()
}

/// The `targetphase` a changegroup part names: public or draft; any other phase refused.
fn target_phase(part: &Part<'_>) -> Result<Option<Phase>, Refusal> {
  let key: &'static [u8] = b"targetphase";
  let Some(value) = part.param(key) else {
    return Ok(None);
  };
  let number: i32 = core::str::from_utf8(value)
    .ok()
    .and_then(|text| text.parse().ok())
    .ok_or(Refusal::Parameter { id: part.id, key })?;
  match Phase::from_number(number) {
    Some(phase @ (Phase::Public | Phase::Draft)) => Ok(Some(phase)),
    _ => Err(Refusal::TargetPhase {
      id: part.id,
      number,
    }),
  }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "work_tests.rs"]
mod work_tests;

#[cfg(test)]
mod in_place_tests {
  use super::{
    Asks, Gathering, OwnedBundle, Unbundle, read_bundle, read_in_place, take_owned_body_bytes,
  };
  use crate::Admission;
  use crate::bundle2::{Bundle2, Event, Param, Part};
  use crate::compression::{Engine, compress_bundle};

  /// Shape: the chunks a changegroup arrives in here, and the bytes of each but the last, unlike each other so a chunk
  /// out of its place shows.
  const CHUNKS: usize = 9;
  /// Shape: see [`CHUNKS`].
  const CHUNK_BYTES: usize = 4096;

  /// A changegroup's payload: bytes no two chunks share.
  fn payload() -> Vec<u8> {
    (0..CHUNKS * CHUNK_BYTES - 1)
      .map(|at| u8::try_from((at / CHUNK_BYTES * 31 + at % 251) % 256).unwrap())
      .collect()
  }

  /// A push's bundle as 7.2 sends one: what it wants of a reply, `payload` as a changegroup in `chunks` of it, an output
  /// part interrupting it where `interrupted`, and its heads' phases after it.
  fn bundle(payload: &[u8], chunks: usize, interrupted: bool) -> Vec<u8> {
    let version = Param {
      key: b"version",
      value: b"03",
    };
    let part = |kind: &'static [u8], id: u32, depth: u64| Part {
      kind,
      id,
      params: Vec::new(),
      mandatory_params: 0,
      depth,
    };
    let mut parts = vec![part(b"REPLYCAPS", 0, 0), part(b"CHANGEGROUP", 1, 0)];
    parts[1].params = vec![version];
    parts[1].mandatory_params = 1;
    let mut events = vec![
      Event::Open(0),
      Event::Chunk(b"HG20"),
      Event::Close,
      Event::Open(1),
    ];
    events.extend(payload.chunks(chunks.max(1)).map(Event::Chunk));
    if interrupted {
      parts.push(part(b"output", 2, 1));
      let inside = [
        Event::Interrupt,
        Event::Open(2),
        Event::Chunk(b"said"),
        Event::Close,
      ];
      events.splice(5..5, inside);
    }
    let last = parts.len();
    parts.push(part(b"PHASE-HEADS", 3, 0));
    events.extend([
      Event::Close,
      Event::Open(last),
      Event::Chunk(&[0; 24]),
      Event::Close,
    ]);
    let mut out = Vec::new();
    let bundle = Bundle2 {
      params: Vec::new(),
      parts,
      events,
    };
    bundle.encode(&mut out).unwrap();
    out
  }

  /// `bundle` behind `arguments` in one body, read in place and gathered `most` bytes a step.
  fn gathered(bundle: &[u8], arguments: &[u8], most: usize) -> Unbundle {
    let body = [arguments, bundle].concat();
    let owned = OwnedBundle::new(body, arguments.len());
    let read = read_in_place(owned, &mut Admission::new(u64::MAX)).unwrap();
    assert_eq!(read.bytes(), bundle, "the bytes that name the push");
    let mut gathering = read.gathering();
    while gathering.step(most) {}
    gathering.finish()
  }

  /// A-997. Do: read a push's bundle from a body given up, its changegroup in one chunk and in many, interrupted by
  /// another part, plain and compressed by each engine, behind arguments and alone, gathered a byte, a few and all at a
  /// time. Expect: what the bundle asks read from bytes its caller keeps, part for part, the changegroup whole.
  #[test]
  fn a_bundle_given_up_is_read_as_one_kept_is() {
    let payload = payload();
    let mut bundles = vec![
      bundle(&payload, payload.len(), false),
      bundle(&payload, CHUNK_BYTES, false),
      bundle(&payload, CHUNK_BYTES, true),
      bundle(&[], CHUNK_BYTES, false),
    ];
    for engine in [Engine::Zlib, Engine::Bzip2, Engine::Zstd] {
      let mut compressed = Vec::new();
      let level = *engine.levels().start();
      compress_bundle(&bundles[1], engine, level.max(1), &mut compressed).unwrap();
      bundles.push(compressed);
    }
    for bundle in &bundles {
      let kept = read_bundle(bundle, &mut Admission::new(u64::MAX)).unwrap();
      for (arguments, most) in [
        (&b""[..], usize::MAX),
        (b"heads=666f726365", 1000),
        (b"a", 1),
      ] {
        assert_eq!(gathered(bundle, arguments, most), kept);
      }
    }
  }

  /// The changegroup's payload `unbundle` asks to land.
  fn landed(unbundle: &Unbundle) -> &[u8] {
    let part = unbundle.parts.iter().find_map(|taken| match &taken.asks {
      Asks::Changegroup(part) => Some(part),
      _ => None,
    });
    &part.unwrap().payload
  }

  /// A-997. Do: read a push's bundle of many chunks in a room smaller than its changegroup: from bytes its caller keeps,
  /// and from a body given up. Expect: the first refused, since it must copy the changegroup; the second read, its
  /// payload in the body's own allocation, whole, and counted.
  #[test]
  fn a_bundle_given_up_is_read_without_room_for_a_second_changegroup() {
    let payload = payload();
    let bundle = bundle(&payload, CHUNK_BYTES, false);
    let room = || Admission::new(u64::try_from(payload.len() - 1).unwrap());
    read_bundle(&bundle, &mut room()).unwrap_err();
    let before = bundle.as_ptr();
    let _ = take_owned_body_bytes();
    let read = read_in_place(OwnedBundle::new(bundle, 0), &mut room()).unwrap();
    let unbundle = Gathering::finish(read.gathering());
    assert_eq!(landed(&unbundle), payload);
    assert_eq!(landed(&unbundle).as_ptr(), before, "the body's allocation");
    assert_eq!(
      take_owned_body_bytes(),
      u64::try_from(payload.len()).unwrap()
    );
  }

  /// A-724, A-997. Do: read a push's bundle from a body given up, plain and compressed, within every room from none to
  /// what it needs. Expect: refused in each, naming what it asked past what that room had left, until it is read; and a
  /// bundle cut short refused with no such word, room or not.
  #[test]
  fn a_bundle_given_up_that_needs_more_than_its_room_says_what_it_asked() {
    let plain = bundle(&payload()[..64], 16, true);
    let mut compressed = Vec::new();
    compress_bundle(&plain, Engine::Zstd, 1, &mut compressed).unwrap();
    for bundle in [&plain, &compressed] {
      let within = |room: u64| {
        read_in_place(
          OwnedBundle::new(bundle.clone(), 0),
          &mut Admission::new(room),
        )
        .map(|read| read.gathering().finish())
      };
      let mut room = 0;
      let read = loop {
        match within(room) {
          Ok(read) => break read,
          Err(unread) => {
            let past = unread.past.expect("what it asked past its room");
            assert!(past.asked > past.left && past.left <= room, "{past:?}");
            room += past.asked - past.left;
          }
        }
      };
      assert!(room > 0);
      assert_eq!(
        read,
        read_bundle(bundle, &mut Admission::new(u64::MAX)).unwrap()
      );
    }
    let cut = OwnedBundle::new(plain[..plain.len() - 1].to_vec(), 0);
    let unread = read_in_place(cut, &mut Admission::new(u64::MAX)).unwrap_err();
    assert_eq!(unread.past, None);
  }

  /// A-997. Do: read from bodies given up, and from bytes kept, each cut of a push's bundle, a bundle1, a headerless one,
  /// a version and a file no push is, and one whose bundle would begin past the body's end. Expect: the same outcome
  /// refusing each, whichever way it was read; the last refused as no bytes at all are.
  #[test]
  fn a_bundle_given_up_is_refused_as_one_kept_is() {
    let whole = bundle(&payload()[..64], 16, true);
    let mut refused: Vec<&[u8]> = (0..whole.len()).map(|cut| &whole[..cut]).collect();
    refused.extend([&b"HG10UN\0\0"[..], b"\0\0\0\0\0", b"HG21\0\0", b"GIF89a"]);
    for bundle in refused {
      let room = || Admission::new(u64::MAX);
      let kept = read_bundle(bundle, &mut room()).unwrap_err();
      let given = read_in_place(OwnedBundle::new(bundle.to_vec(), 0), &mut room()).unwrap_err();
      assert_eq!(given.outcome, kept, "{} bytes", bundle.len());
    }
    let past = OwnedBundle::new(whole.clone(), whole.len() + 1);
    assert_eq!(past.bytes(), b"");
    assert_eq!(
      read_in_place(past, &mut Admission::new(u64::MAX))
        .unwrap_err()
        .outcome,
      read_bundle(b"", &mut Admission::new(u64::MAX)).unwrap_err()
    );
  }
}
