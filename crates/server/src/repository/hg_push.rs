//! Mercurial's pushes landed (A-657; §4.17.3 "Push" steps 3 to 7, decisions 1 to 3 and 6; A-641 part 3): a push's
//! bundle, read and verified by slates-hg, placed by its classifier on the repository's lines and bookmarks (each a
//! green of the repository's namespace), its race checks made positions the append compares (A-642), its phase roots
//! moved in the same entry, one entry appended through A-635's [`push::RepositoryLogs::append`], its revisions kept in the
//! repository's index once the entry commits, and its reply written as 7.2's server writes it.
//!
//! **The namespace (decided here).** A Mercurial repository's namespace holds two kinds of name, each its own range:
//! a line, one head of a named branch (decision 1), is `branch:<label>:<number>`; a bookmark (decision 2) is
//! `bookmark:<label>:`. The label is the name's bytes, its valid UTF-8 kept and every `:`, `%`, control character and
//! byte that is not UTF-8 written `%` and two upper-case hexadecimal digits, so a label never holds `:`. The names are
//! therefore prefix-free by construction: the two tags differ at their second byte and end in `:`, so no name of one
//! kind begins as one of the other; a label ends at the first `:` after its tag, so `branch:<B>:` begins exactly the
//! lines of branch `B` and no other branch's (`stable` and `stable2`, `a` and `a/b` stay apart), and `bookmark:<M>:`
//! begins exactly one name, so a [`RepositoryCheck::Names`] under it checks that bookmark's presence or absence.
//! Every name a stock client can make reads as itself, since Mercurial refuses `:` in a label (`scmutil.checknewlabel`
//! \[C\]); the escapes only keep a hostile or damaged name from meeting another. A line made by a push takes the lowest
//! number its branch does not use; a Mercurial repository's first line, the green its verb makes, is
//! `branch:default:0`, empty until its first push, whose new head on `default` it takes.
//!
//! **The race checks as positions** (A-642: a check of a log a push does not move compares that log's position). Each
//! check the client sent, judged against the view the push read, is also handed to the append as positions, so it
//! holds where the entry commits: `check:heads`, the names under `branch:` with every line's green at the version read
//! and the markers log's position (an obsolete changeset leaves the served view); `check:updated-heads`, each named
//! head's line at its version and its branch's names; `check:bookmarks`, the bookmark's green at its version and its
//! name, or its name absent; `check:phases`, the phases log's position. Every branch whose lines the push moves, makes
//! or retires has its names checked, every bookmark the push changes its name, and a push that moves phase roots the
//! phases log's position. The phases log is one position for the whole repository, so a phase moved anywhere since the
//! read races a push that checks or moves phases, where 7.2 races only when a node the client listed left its phase:
//! the price of judging a phase by a position, paid only by a push whose read and append a hook's run separates.
//!
//! **Answers.** An append refused because something the push read moved (a line's verdict meeting another push's head,
//! a moved or retired branch, a name taken meanwhile, a check or a state change that no longer holds) is 7.2's race:
//! `error:pushraced`, "remote repository changed while pushing - please try again". Any other refusal is `error:abort`
//! in slates' words naming it.
//!
//! **Two steps.** [`prepare`] reads the repository once (its lines, the bookmarks the push names, the view the caller
//! made) and builds every work, holding nothing of the repository; [`land`] keeps the push's revisions in a fork of the
//! repository's index in its store on this shard (A-662's Mercurial arm, `crate::vcs_store`), appends the entry, and
//! puts the fork in the index's place once the entry committed, or releases it, each step over the store lent the
//! shard's room and settled after, so what the push brings is charged to the shard as the store's. The admission (the
//! repository's policy and its hooks) runs between the two.
//!
//! **The driver** ([`unbundle`], A-680 part 2b; 7.2's `wireprotov1server.unbundle` and `exchange.unbundle`): what both
//! edges call with a push's principal, its `heads` argument and its bundle, in one step on the repository's owner
//! shard, so nothing moves between what the push read and its entry. In 7.2's order: the `heads` argument judged
//! against the served view (`crate::vcs_store::hg_view`, the view every client is answered from), a race or a view
//! that cannot be judged answered before the bundle is read (7.2's `pusherr`); the bundle read (`push::read_bundle`);
//! then [`prepare`] over that view and what the store's index holds, [`admitted`], the hook gate, and [`land`]. Its
//! name is hashed from its repository and its bundle, so a push sent again after a lost answer makes the same works.
//!
//! **The hook gate** (§4.17.3 "Hooks"). A repository whose policy configures a Mercurial hook refuses every push,
//! naming the hook, until the hook's view of the push is served (piece 9's revlog view): no push lands that a configured
//! hook was not asked about, and no hook is passed over without a word, as git's push refuses (`crate::git_push`).
//!
//! **Durable** (A-680 part 2c). The entry a push appends holds its lines', bookmarks' and phase roots' moves and its
//! record in A-687's kind (`slates_hg::import::record::write_push`, `Source::Push`), which a recovery replays into the
//! index after the import's (`vcs_store::replay_hg`); a push that brought no revision records none.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

#[cfg(unix)]
use slates_db::catalog::{HookPointName, RepositoryPolicy};
use slates_db::catalog::{
  NameBinding, Principal, RepositoryCheck, RepositoryId, StateChange, StateLog, VcsTool,
  VolumeId as DbVolumeId,
};
use slates_hg::changegroup::Version;
use slates_hg::import::record;
use slates_hg::index::HgIndex;
use slates_hg::push::check::{self, CheckRefusal, HeadsArgument, Moment, RACED};
use slates_hg::push::classify::ReadChangeset;
use slates_hg::push::classify::{
  self, BookmarkMove, BookmarkRead, DRAFT, LineMove, LineRead, Plan, RootChange,
};
use slates_hg::push::commit::Unindexed;
use slates_hg::push::held::IndexHeld;
use slates_hg::push::intake::{
  self, Intake, Intaken, PushSegment, Refused as IntakeRefused, Stepped,
};
use slates_hg::push::reply::{Refused, Replied, Reply};
use slates_hg::push::tree::{self, LayoutRefusal, Move, WorkRefused};
use slates_hg::push::verify::{LogOf, PathFault, Unverified, Verified};
use slates_hg::push::{Asks, Outcome as PushOutcome, Unbundle, read_bundle};
use slates_hg::serve::Repository;
use slates_hg::{Admission, Node};
use slates_ipc::protocol::{DatabaseRefusal, Refusal};
use slates_merge::engine::Increment;
use slates_vcs::{ContentStore, IndexRefused};

use super::push::{self, AppendRefused, BranchChange, ChangeRefusal, EntryParts};
#[cfg(unix)]
use crate::hook_driver::{self, Launch};
use crate::state::ShardState;
#[cfg(unix)]
use crate::vcs_hooks::{self, CommittedView, ExitStatus, HookInput, Lesson, Outcome, PendingView};
use crate::vcs_http::git::{ShardLender, ThisShard};
use crate::vcs_policy::{self, Asked, Name, Namespace, PushRefusal, Right};
use crate::vcs_store;
use crate::vcs_store::hg_view;
use crate::verbs::hex_of;

// Its history builders serve the edge's push tests too (`crate::vcs_http`'s daemon edge, A-680 part 2b).
mod rebase;
#[cfg(test)]
pub(crate) mod tests;

/// Format: the tag a line's name begins with, before its branch's label, `:` and its number (module docs).
pub(crate) const LINE_TAG: &str = "branch:";

/// Format: the tag a bookmark's name begins with, before its label and `:` (module docs).
pub(crate) const BOOKMARK_TAG: &str = "bookmark:";

/// Format: the byte that ends a label, which a label never holds.
const END: u8 = b':';

/// Format: the byte an escape begins with, before two upper-case hexadecimal digits.
const ESCAPE: u8 = b'%';

/// Format: the hexadecimal digits an escape writes, and the bits one of them holds.
const HEX: &[u8; 16] = b"0123456789ABCDEF";
/// Format: see [`HEX`].
const NIBBLE: u32 = 4;
/// Format: see [`HEX`].
const LOW_NIBBLE: u8 = 0x0f;

/// Format: the most bytes a character's UTF-8 takes.
const UTF8_MAX: usize = 4;

/// Slates' words for a refusal 7.2 has no words of its own for, each before what it names.
const NOT_AVAILABLE: &[u8] = b"a branch of this repository is not available here now; try again";
/// See [`NOT_AVAILABLE`].
const VIEW_REFUSED: &[u8] = b"the repository's history could not be read";
/// See [`NOT_AVAILABLE`].
const REFUSED: &[u8] = b"push refused: ";

/// Format: `acl`'s words for a name it refuses (`hgext/acl.py`, 7.2, read from Homebrew's 7.2 on 2026-11-19): `acl:
/// user "%s" denied on branch "%s" (changeset "%s")`, `not allowed on` for a list that leaves the user out, bookmarks
/// alike (a branch's changeset `short`'s twelve digits, a bookmark's the pushkey's `new`: all forty, or none when
/// deleted); the user here is the principal's record until §4.13's Mercurial identity names it.
const ACL_USER: &[u8] = b"acl: user \"";
/// Format: see [`ACL_USER`].
const ACL_DENIED: &[u8] = b"\" denied on ";
/// Format: see [`ACL_USER`].
const ACL_NOT_ALLOWED: &[u8] = b"\" not allowed on ";
/// Format: see [`ACL_USER`].
const ACL_CHANGESET: &[u8] = b" (changeset \"";
/// Format: see [`ACL_USER`].
const ACL_END: &[u8] = b"\")";
/// Format: the hexadecimal digits of 7.2's `short`, a node's first six bytes, which `acl` writes a changeset as.
const SHORT_DIGITS: usize = 12;
/// hgweb's words for a push its principal holds no right to make (`hgweb/common.py` `checkauthz`).
const NOT_AUTHORIZED: &[u8] = b"push not authorized";
/// Slates' words: the repository's policy holds a rule its matcher cannot read (the guard keeps such rules out).
const POLICY_UNREADABLE: &[u8] = b"the repository's policy cannot be read";
/// Slates' words for a push whose fork was made from an index another push replaced before it landed (A-720 part 2a; a
/// later part re-bases it instead).
const MOVED: &[u8] = b"the repository changed while this push was taken; push again";
/// Slates' words for a push whose changesets its fork could not give back (A-720).
const UNREAD: &[u8] = b"the push's changesets could not be read back";
/// Slates' words for a push whose record could not be written (A-680 part 2c).
const UNRECORDED: &[u8] = b"the push's record could not be written";
/// Format: slates' words for a push the node's changeset log refused (its owner busy or gone, or its write failed).
const UNLANDED: &[u8] = b"the push could not be landed on the repository's changeset log";
/// Format: slates' words for a push whose changeset fell short of its homes in the region within its budget (ruling R;
/// A-727's rule: no record names content not durable at `f + 1`): nothing of it is recorded, so it may be sent again.
const HOMED_SHORT: &[u8] =
  b"the push's changeset was not made durable at its homes in the region in time: send it again";
/// Format: slates' words for a push refused before it homed anything because the shard's pushes in flight and the
/// settles it owes the region were at their bound (`homes::settle_bound`): nothing of it is recorded.
const PUSHES_AT_BOUND: &[u8] =
  b"the server has as many pushes in flight as it holds at once: send it again once they end";

/// Slates' words for a push whose object's homing `refused` it ([`HOMED_SHORT`], [`PUSHES_AT_BOUND`]).
fn unhomed_words(refused: &crate::vcs_store::homes::HomeRefused) -> &'static [u8] {
  match refused {
    crate::vcs_store::homes::HomeRefused::AttemptsAtBound => PUSHES_AT_BOUND,
    _ => HOMED_SHORT,
  }
}

/// Counter: pushes landed as a changeset on the node's changeset log (A-767 C4).
pub(crate) const PUSH_LANDED: &str = "hg_push.landed";
/// Counter: the slices a push's intake took (A-783's paced turn): a slice that yielded at its first quantum took one
/// step, so a push of hg-src's history was a slice a revision. Format: a counter name in the status report.
pub(crate) const INTAKE_SLICES: &str = "hg_push.intake_slices";
/// Counter: the most kept revisions one intake step's pins looked at (`slates_hg::push::pins::Counted::count_kept`),
/// kept as a maximum: the step's new revisions, never every revision the push keeps unlanded (main's 57k push at
/// 2dd25afe6: 615,194 slices each looking at every kept revision, 5 min 13 s of CPU 10 minutes in), nor a slice's
/// (main's A/B at 608930048: 3,646 revisions pinned after one slice's steps, outside its pace). Format: a counter name in
/// the status report.
pub(crate) const PIN_REVISIONS_STEP_MOST: &str = "hg_push.pin_revisions_step_most";
/// Counter: the most windows one intake step's pins pinned (`ContentStore::pin_unlanded`), kept as a maximum. Format: a
/// counter name in the status report.
pub(crate) const PIN_WINDOWS_STEP_MOST: &str = "hg_push.pin_windows_step_most";
/// Counter: pushes the changeset log refused, answered `UNLANDED`: nothing of them is in the register.
pub(crate) const PUSH_UNLANDED: &str = "hg_push.unlanded";
/// Slates' words for a push refused while a Mercurial hook is configured (module docs, "The hook gate"), before the
/// hook's configured name and after it.
const HOOK_NOT_RUN: &[u8] = b"the repository's ";
/// See [`HOOK_NOT_RUN`].
const HOOK_NOT_RUN_AFTER: &[u8] = b" hook cannot run here yet: its view of the push is not served";

/// Format: the BLAKE3 context a Mercurial push's name is derived in, from its repository and its bundle (module docs,
/// "The driver").
const PUSH_NAME_CONTEXT: &str = "slates 2026-11-19 a Mercurial push's name (A-680)";

/// Appends `byte` escaped.
fn escape(byte: u8, out: &mut String) {
  out.push(char::from(ESCAPE));
  let high = byte.checked_shr(NIBBLE).unwrap_or_default();
  out.extend(HEX.get(usize::from(high)).map(|digit| char::from(*digit)));
  out.extend(
    HEX
      .get(usize::from(byte & LOW_NIBBLE))
      .map(|digit| char::from(*digit)),
  );
}

/// Appends the label of a Mercurial name (module docs).
fn label(bytes: &[u8], out: &mut String) {
  for chunk in bytes.utf8_chunks() {
    for character in chunk.valid().chars() {
      let escaped =
        character == char::from(END) || character == char::from(ESCAPE) || character.is_control();
      if !escaped {
        out.push(character);
        continue;
      }
      let mut buffer = [0; UTF8_MAX];
      for byte in character.encode_utf8(&mut buffer).bytes() {
        escape(byte, out);
      }
    }
    for byte in chunk.invalid() {
      escape(*byte, out);
    }
  }
}

/// The name's bytes a label holds; none for a text no label is.
fn unlabel(text: &str) -> Option<Vec<u8>> {
  let digit = |byte: u8| {
    HEX
      .iter()
      .position(|held| *held == byte)
      .and_then(|at| u8::try_from(at).ok())
  };
  let mut out = Vec::with_capacity(text.len());
  let mut bytes = text.bytes();
  while let Some(byte) = bytes.next() {
    if byte == END {
      return None;
    }
    if byte != ESCAPE {
      out.push(byte);
      continue;
    }
    let high = digit(bytes.next()?)?;
    let low = digit(bytes.next()?)?;
    out.push(high.checked_shl(NIBBLE)? | low);
  }
  Some(out)
}

/// The names of every line of `branch` begin with this.
pub(crate) fn branch_prefix(branch: &[u8]) -> String {
  let mut name = String::from(LINE_TAG);
  label(branch, &mut name);
  name.push(char::from(END));
  name
}

/// The name of line `number` of `branch` (module docs).
pub(crate) fn line_name(branch: &[u8], number: u32) -> String {
  let mut name = branch_prefix(branch);
  name.push_str(&number.to_string());
  name
}

/// The namespace's name of a branch the owner's verbs name in a Mercurial repository (A-575; §4.17.1's table: a slates
/// branch is a bookmark, names one to one): a line's or a bookmark's name as the namespace spells it stays as it is, and
/// any other name is the bookmark of that name.
pub(crate) fn owner_name(name: &str) -> String {
  if line_of(name).is_some() || bookmark_of(name).is_some() {
    name.to_owned()
  } else {
    bookmark_name(name.as_bytes())
  }
}

/// The name of the bookmark `name` (module docs).
pub(crate) fn bookmark_name(name: &[u8]) -> String {
  let mut named = String::from(BOOKMARK_TAG);
  label(name, &mut named);
  named.push(char::from(END));
  named
}

/// The branch and number a line's name names; none for a name [`line_name`] does not write exactly so (another
/// spelling of a label or a number is no line's name, so no two names read as one line).
pub(crate) fn line_of(name: &str) -> Option<(Vec<u8>, u32)> {
  let rest = name.strip_prefix(LINE_TAG)?;
  let (label, number) = rest.split_once(char::from(END))?;
  let branch = unlabel(label)?;
  let number: u32 = number.parse().ok()?;
  (line_name(&branch, number) == name).then_some((branch, number))
}

/// The bookmark a bookmark's name names (A-680 part 2: the served view lists the register's bookmarks); none for a name
/// [`bookmark_name`] does not write exactly so, as [`line_of`] reads a line's.
pub(crate) fn bookmark_of(name: &str) -> Option<Vec<u8>> {
  let label = name
    .strip_prefix(BOOKMARK_TAG)?
    .strip_suffix(char::from(END))?;
  let bookmark = unlabel(label)?;
  (bookmark_name(&bookmark) == name).then_some(bookmark)
}

/// A line or a bookmark as a push read it: its name, its green, the version the green was at and its head there.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Named {
  /// Its name in the namespace.
  name: String,
  /// The green it binds.
  green: DbVolumeId,
  /// The green's version: the position the push read (A-642).
  version: u64,
  /// The green's head there; none for an empty line.
  head: Option<Node>,
}

/// What a push read of the repository.
#[derive(Debug, Default)]
struct Read {
  /// Every name under the lines' tag and its green, in name order, as `check:heads`'s names check lists them.
  names: Vec<(String, DbVolumeId)>,
  /// The lines among them, in name order: each as read, its branch and its number.
  lines: Vec<(Named, Vec<u8>, u32)>,
  /// Each bookmark the push names, by name, as read where it is bound.
  marks: Vec<(Vec<u8>, Option<Named>)>,
  /// The phases log's position, and the markers log's.
  logs: (u64, u64),
}

/// `green` as read, bound to `name`.
fn named(state: &ShardState, (name, green): (&str, DbVolumeId)) -> Named {
  let version = state.db.partition().green_head(green);
  let head = vcs_store::hg_made::head_of(state, green);
  Named {
    name: name.to_owned(),
    green,
    version,
    head,
  }
}

/// The bookmarks a push names: in its `bookmarks` parts, its `check:bookmarks` parts and its `bookmarks` pushkeys.
fn named_marks(unbundle: &Unbundle) -> Vec<Vec<u8>> {
  let mut names: Vec<Vec<u8>> = Vec::new();
  for taken in &unbundle.parts {
    let named: Vec<&[u8]> = match &taken.asks {
      Asks::Bookmarks(entries) | Asks::CheckBookmarks(entries) => {
        entries.iter().map(|entry| entry.name.as_slice()).collect()
      }
      Asks::Pushkey(ask) if ask.namespace == b"bookmarks" => vec![ask.key.as_slice()],
      _ => Vec::new(),
    };
    for name in named {
      if !names.iter().any(|held| held == name) {
        names.push(name.to_vec());
      }
    }
  }
  names
}

impl Read {
  /// What `unbundle` reads of `repository` on this shard.
  fn of(state: &ShardState, repository: RepositoryId, unbundle: &Unbundle) -> Read {
    let repositories = state.db.partition().repositories();
    let names: Vec<(String, DbVolumeId)> = repositories
      .branches(repository, LINE_TAG)
      .map(|(name, green)| (name.to_owned(), green))
      .collect();
    let lines = names
      .iter()
      .filter_map(|(name, green)| {
        let (branch, number) = line_of(name)?;
        Some((named(state, (name, *green)), branch, number))
      })
      .collect();
    let marks = named_marks(unbundle)
      .into_iter()
      .map(|mark| {
        let name = bookmark_name(&mark);
        let bound = repositories.branch(repository, &name);
        (mark, bound.map(|green| named(state, (&name, green))))
      })
      .collect();
    let position = |log| {
      repositories
        .log_position(repository, log)
        .unwrap_or_default()
    };
    Read {
      names,
      lines,
      marks,
      logs: (position(StateLog::Phases), position(StateLog::Markers)),
    }
  }

  /// The lines as the classifier reads them, in the same order.
  fn line_reads(&self) -> Vec<LineRead> {
    self
      .lines
      .iter()
      .map(|(named, branch, number)| LineRead {
        branch: branch.clone(),
        number: *number,
        head: named.head,
      })
      .collect()
  }

  /// The bound bookmarks as the classifier reads them.
  fn mark_reads(&self) -> Vec<BookmarkRead> {
    self
      .marks
      .iter()
      .filter_map(|(mark, named)| {
        let head = named.as_ref()?.head?;
        Some(BookmarkRead {
          name: mark.clone(),
          head,
        })
      })
      .collect()
  }

  /// The line at `line` among the lines read.
  fn line(&self, line: usize) -> Result<&Named, Box<Refused>> {
    self
      .lines
      .get(line)
      .map(|(named, ..)| named)
      .ok_or_else(|| abort(NOT_AVAILABLE.to_vec()))
  }

  /// The bookmark `mark` as read, where it is bound.
  fn mark(&self, mark: &[u8]) -> Result<&Named, Box<Refused>> {
    self
      .marks
      .iter()
      .find(|(held, _)| held == mark)
      .and_then(|(_, named)| named.as_ref())
      .ok_or_else(|| abort(NOT_AVAILABLE.to_vec()))
  }

  /// The check that the names under `prefix` are exactly those read.
  fn names_under(&self, prefix: String) -> RepositoryCheck {
    let bound = self
      .names
      .iter()
      .filter(|(name, _)| name.starts_with(&prefix))
      .map(|(name, green)| NameBinding {
        name: name.clone(),
        green: *green,
      })
      .collect();
    RepositoryCheck::Names { prefix, bound }
  }

  /// The check that bookmark `mark` is bound as read, or absent.
  fn mark_name(&self, mark: &[u8]) -> RepositoryCheck {
    let prefix = bookmark_name(mark);
    let bound = self
      .marks
      .iter()
      .find(|(held, _)| held == mark)
      .and_then(|(_, named)| named.as_ref())
      .map(|named| NameBinding {
        name: named.name.clone(),
        green: named.green,
      })
      .into_iter()
      .collect();
    RepositoryCheck::Names { prefix, bound }
  }
}

/// `error:abort` with slates' words.
fn abort(message: Vec<u8>) -> Box<Refused> {
  Box::new(Refused::Abort {
    message,
    hint: None,
  })
}

/// Slates' words for a refusal: `push refused: ` and what refused it.
fn refused_words(what: &impl core::fmt::Debug) -> Vec<u8> {
  let mut words = REFUSED.to_vec();
  words.extend_from_slice(format!("{what:?}").as_bytes());
  words
}

/// A push ready to land: the entry it appends, what it keeps in the index, its reply, what its admission asks and what
/// its hooks read.
#[derive(Debug)]
pub(crate) struct Prepared {
  /// The branches it changes.
  changes: Vec<BranchChange>,
  /// The entry's checks and state.
  parts: EntryParts,
  /// The fork its changegroup was taken into (A-720), none for a push without one.
  forked: Option<Forked>,
  /// The reply's parts, in stream order.
  replied: Vec<Replied>,
  /// Whether the client asked for a reply (`replycaps`).
  wanted: bool,
  /// Each name it changes as its admission asks about it.
  pub(crate) asked: Vec<Ask>,
  /// Its works' increments held before its landing's step (`crate::held_ahead`): none for works built in that step.
  held_ahead: Vec<crate::held_ahead::HeldAhead>,
}

/// One name a push changes as its admission asks about it (A-622 part 2's `admit`): its namespace and label, the right
/// its change needs, and the changeset `acl` names when it refuses (the first the push brings on a branch, none for a
/// branch it brings none on; the node a bookmark moves to, none for a bookmark deleted).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Ask {
  /// The namespace.
  pub(crate) namespace: Namespace,
  /// The name's label.
  pub(crate) name: String,
  /// The right its change needs.
  pub(crate) right: Right,
  /// The changeset a refusal names.
  pub(crate) changeset: Option<Node>,
}

impl Prepared {
  /// What the push asks the repository's policy, in `admit`'s form.
  pub(crate) fn asks(&self) -> Vec<Asked<'_>> {
    self
      .asked
      .iter()
      .map(|ask| Asked {
        name: Name::Hg(ask.namespace, &ask.name),
        right: ask.right,
        // The requirements (A-644) are git's alone: a Mercurial change brings nothing they read.
        brings: None,
      })
      .collect()
  }
}

/// The push's own terms: whether the repository publishes, the push's name (every work's identity begins with it), and
/// the room each work is built within.
pub(crate) type Terms = (bool, [u8; 32], u64);

/// Prepares `unbundle` for `repository` (module docs): its checks judged against `view`, its changesets placed, every
/// work taken from `works` (built before, through the push's fork) and the entry made; or 7.2's answer refusing it.
pub(crate) fn prepare<V: Repository>(
  state: &ShardState,
  repository: RepositoryId,
  unbundle: &Unbundle,
  view: &V,
  (brought, held_changesets): (&[ReadChangeset], &[Node]),
  terms: Terms,
  (works, admission): (&mut Works<'_>, &mut Admission),
) -> Result<Prepared, Box<Refused>> {
  check::judge(unbundle, view, admission).map_err(|refused| match refused {
    CheckRefusal::Raced { words } => Box::new(Refused::PushRaced { message: words }),
    CheckRefusal::View(_) => abort(VIEW_REFUSED.to_vec()),
  })?;
  let read = Read::of(state, repository, unbundle);
  let (publishing, name, _) = terms;
  let plan = classify::classify(
    unbundle,
    (brought, held_changesets),
    view,
    (&read.line_reads(), &read.mark_reads()),
    publishing,
    admission,
  )
  .map_err(|refused| refused.refused())?;
  let changes = changes((&plan, &read), (name, works))?;
  let parts = entry_parts(unbundle, &plan, &read);
  Ok(Prepared {
    changes,
    parts,
    replied: plan.replied.clone(),
    wanted: unbundle.reply_caps().is_some(),
    asked: asked(&plan, &read),
    forked: None,
    held_ahead: Vec::new(),
  })
}

/// Format: the BLAKE3 context a push's Mercurial transaction id is derived from its name in.
const TRANSACTION_CONTEXT: &str = "slates 2026-11-19 a Mercurial push's transaction id";
/// Format: what 7.2's transaction id begins with, before the hexadecimal of a SHA-1's digest (`localrepo.transaction`).
const TRANSACTION_TAG: &str = "TXN:";

/// The push's transaction id (`HG_TXNID`), the same for every hook of the push and another for every other push: `TXN:`
/// and forty hexadecimal digits, as 7.2 writes the SHA-1 of its transaction's start, here a BLAKE3 key derived from
/// the push's name, whose first twenty bytes a node's hexadecimal writes.
pub(crate) fn transaction_id(name: &[u8; 32]) -> String {
  let mut hasher = blake3::Hasher::new_derive_key(TRANSACTION_CONTEXT);
  hasher.update(name);
  let digest = hasher.finalize();
  let mut id = TRANSACTION_TAG.to_owned();
  if let Some(node) = digest
    .as_bytes()
    .first_chunk::<{ core::mem::size_of::<Node>() }>()
  {
    id.push_str(&hex_of(node));
  }
  id
}

/// Prefixes `detail` with [`REFUSED`] for a bundle2 `error:abort` wire refusal.
fn refused_message(detail: &str) -> Vec<u8> {
  let mut words = REFUSED.to_vec();
  words.extend_from_slice(detail.as_bytes());
  words
}

/// Formats a revlog refusal with its revlog kind and `detail` first, placing any file path last so
/// 40-char lowercase hex node IDs always precede arbitrary-length paths inside bundle2's 255-byte cap.
fn log_message(log: &LogOf, detail: &str) -> String {
  match log {
    LogOf::Changelog => format!("changelog {detail}"),
    LogOf::Manifests => format!("manifest {detail}"),
    LogOf::File(path) => format!("file {detail} for '{}'", String::from_utf8_lossy(path)),
  }
}

/// Plain-English wire text for a node-integrity refusal (`node::Refusal`), placing 40-char lowercase
/// hex node IDs before any file path so both hashes fit untruncated inside a 255-byte bundle2 parameter value.
fn node_fault_words(log: &LogOf, node: &Node, fault: &slates_hg::node::Refusal) -> String {
  let detail = match fault {
    slates_hg::node::Refusal::Mismatch { claimed, computed } => format!(
      "node mismatch: claimed {}, computed {}",
      hex_of(claimed),
      hex_of(computed)
    ),
    slates_hg::node::Refusal::CollisionAttack(attack) => format!(
      "sha1 collision attack detected on {} (sha1 {})",
      hex_of(node),
      hex_of(&attack.sha1)
    ),
  };
  log_message(log, &detail)
}

/// Plain-English wire text for a changegroup framing refusal, formatting any node as 40-char lowercase hex.
fn changegroup_fault_words(fault: &slates_hg::changegroup::Refusal) -> String {
  match fault {
    slates_hg::changegroup::Refusal::UnknownVersion { name } => format!(
      "unknown changegroup version '{}'",
      String::from_utf8_lossy(name)
    ),
    slates_hg::changegroup::Refusal::Truncated(truncated) => {
      format!("truncated changegroup ({truncated:?})")
    }
    slates_hg::changegroup::Refusal::ChunkLength { value } => {
      format!("invalid changegroup chunk length {value}")
    }
    slates_hg::changegroup::Refusal::ShortChunk { len, header } => {
      format!("changegroup chunk length {len} shorter than header {header}")
    }
    slates_hg::changegroup::Refusal::Delta { node, refusal } => {
      format!("invalid delta for {}: {refusal:?}", hex_of(node))
    }
    slates_hg::changegroup::Refusal::TrailingBytes { bytes } => {
      format!("changegroup has {bytes} trailing bytes")
    }
    slates_hg::changegroup::Refusal::PastAdmission(past) => {
      format!("changegroup exceeds admission limit ({past:?})")
    }
  }
}

/// Plain-English wire text for a path audit refusal (`PathFault`), never printing raw decimal byte arrays.
fn path_fault_words(path: &[u8], fault: &PathFault) -> String {
  let shown = String::from_utf8_lossy(path);
  match fault {
    PathFault::EndsInSeparator => format!("path ends in directory separator: {shown}"),
    PathFault::IllegalComponent => format!("path contains illegal component: {shown}"),
    PathFault::NestedRepository { base } => format!(
      "path '{shown}' is inside nested repo '{}'",
      String::from_utf8_lossy(base)
    ),
    PathFault::NotHeld => format!("path cannot be held: {shown}"),
  }
}

/// Plain-English wire text for revlog graph and flag variants of [`Unverified`], formatting every node in 40-char
/// lowercase hex before any file path.
fn unverified_graph_words(fault: &Unverified) -> Option<String> {
  match fault {
    Unverified::UnknownParent { log, node, parent } => Some(log_message(
      log,
      &format!("unknown parent {} of {}", hex_of(parent), hex_of(node)),
    )),
    Unverified::UnknownDeltaBase { log, node, base } => Some(log_message(
      log,
      &format!("unknown delta base {} of {}", hex_of(base), hex_of(node)),
    )),
    Unverified::UnknownLink { log, node, link } => Some(log_message(
      log,
      &format!(
        "unknown link changeset {} of {}",
        hex_of(link),
        hex_of(node)
      ),
    )),
    Unverified::NotWhole { log, node } => Some(log_message(
      log,
      &format!("revision {} is not a whole text", hex_of(node)),
    )),
    Unverified::Flags { log, node, flags } => Some(log_message(
      log,
      &format!(
        "revision {} has unsupported flags 0x{flags:04x}",
        hex_of(node)
      ),
    )),
    _ => None,
  }
}

/// Plain-English wire text for object-decoding and integrity variants of [`Unverified`], formatting every node in
/// 40-char lowercase hex before any file path.
fn unverified_object_words(fault: &Unverified) -> Option<String> {
  match fault {
    Unverified::Delta { log, node, fault } => Some(log_message(
      log,
      &format!("delta for {} failed ({fault:?})", hex_of(node)),
    )),
    Unverified::Node { log, node, fault } => Some(node_fault_words(log, node, fault)),
    Unverified::Changeset { node, fault } => {
      Some(format!("invalid changeset {}: {fault:?}", hex_of(node)))
    }
    Unverified::Manifest { node, fault } => {
      Some(format!("invalid manifest {}: {fault:?}", hex_of(node)))
    }
    Unverified::FileRevision { path, node, fault } => Some(format!(
      "invalid file revision {} ({fault:?}) for '{}'",
      hex_of(node),
      String::from_utf8_lossy(path)
    )),
    _ => None,
  }
}

/// Plain-English wire text for framing, tree-manifest, path, missing-object, and admission variants of [`Unverified`].
fn unverified_other_words(fault: &Unverified) -> String {
  match fault {
    Unverified::Changegroup(refusal) => changegroup_fault_words(refusal),
    Unverified::TreeManifests => "tree manifests are not supported".to_owned(),
    Unverified::Path { path, fault } => path_fault_words(path, fault),
    Unverified::MissingManifest {
      changeset,
      manifest,
    } => format!(
      "missing manifest {} for changeset {}",
      hex_of(manifest),
      hex_of(changeset)
    ),
    Unverified::MissingFile { path, node } => format!(
      "missing file data {} for '{}'",
      hex_of(node),
      String::from_utf8_lossy(path)
    ),
    Unverified::PastAdmission(past) => format!("exceeds admission limit ({past:?})"),
    _ => format!("{fault:?}"),
  }
}

/// Slates' words for a changegroup verification refusal in plain English with 40-char lowercase hex node ids.
fn unverified_words(fault: &Unverified) -> Vec<u8> {
  let detail = unverified_graph_words(fault)
    .or_else(|| unverified_object_words(fault))
    .unwrap_or_else(|| unverified_other_words(fault));
  refused_message(&detail)
}

/// Plain-English wire text for a revlog index refusal (`slates_hg::index::Refused`), formatting every node as 40-char
/// lowercase hex.
fn index_refused_words(refused: &slates_hg::index::Refused) -> String {
  match refused {
    slates_hg::index::Refused::MissingParent { node } => {
      format!("missing parent {} in index", hex_of(node))
    }
    slates_hg::index::Refused::MissingLink { node } => {
      format!("missing link changeset {} in index", hex_of(node))
    }
    slates_hg::index::Refused::LogFull => "revlog is full".to_owned(),
    slates_hg::index::Refused::Unread { rev } => {
      format!("could not read revision {rev} from index")
    }
    slates_hg::index::Refused::Index(inner) => format!("index refused: {inner:?}"),
    slates_hg::index::Refused::NotANode { len } => {
      format!("object id length {len} is not a 20-byte node")
    }
    slates_hg::index::Refused::SizedOutOfOrder { rev } => {
      format!("chunk sizing out of order at revision {rev}")
    }
    slates_hg::index::Refused::Unsizable { rev } => {
      format!("could not size revision {rev} chunk")
    }
    slates_hg::index::Refused::RenderedOverflow => "rendered stream length overflow".to_owned(),
  }
}

/// Plain-English detail for [`Unindexed`], formatting every node as 40-char lowercase hex.
fn unindexed_detail(fault: &Unindexed) -> String {
  match fault {
    Unindexed::Index(refused) => index_refused_words(refused),
    Unindexed::Fork(refused) => format!("index fork failed: {refused:?}"),
    Unindexed::Content(refused) => format!("content store refused: {refused:?}"),
    Unindexed::Changeset { node, fault } => {
      format!("invalid changeset {}: {fault:?}", hex_of(node))
    }
    Unindexed::FileRevision { node, fault } => {
      format!("invalid file revision {}: {fault:?}", hex_of(node))
    }
    Unindexed::PastAdmission(past) => format!("exceeds admission limit ({past:?})"),
    Unindexed::Unreleased { cause, release } => format!(
      "{} (release also failed: {release:?})",
      unindexed_detail(cause)
    ),
  }
}

/// Plain-English wire text for a manifest tree-layout refusal, formatting every node as 40-char lowercase hex.
fn layout_refused_words(fault: &LayoutRefusal) -> String {
  match fault {
    LayoutRefusal::MissingChangeset { node } => format!("missing changeset {}", hex_of(node)),
    LayoutRefusal::Changeset { node, fault } => {
      format!("invalid changeset {}: {fault:?}", hex_of(node))
    }
    LayoutRefusal::MissingManifest { node } => format!("missing manifest {}", hex_of(node)),
    LayoutRefusal::Manifest { node, fault } => {
      format!("invalid manifest {}: {fault:?}", hex_of(node))
    }
    LayoutRefusal::Unnamed => "directory identity could not be named".to_owned(),
    LayoutRefusal::NotAtHand { log, node } => {
      format!("text not at hand in {log:?} for {}", hex_of(node))
    }
    LayoutRefusal::PastAdmission(past) => {
      format!("tree layout exceeds admission limit ({past:?})")
    }
  }
}

/// Plain-English wire text for path- and object-carrying variants of [`slates_merge::push::PushRefused`].
fn push_refused_path_words(fault: &slates_merge::push::PushRefused) -> Option<String> {
  match fault {
    slates_merge::push::PushRefused::Object { path, id, why } => Some(format!(
      "object {} unavailable ({why:?}) for '{path}'",
      hex_of(id.as_bytes())
    )),
    slates_merge::push::PushRefused::NameNotHeld { path } => Some(format!(
      "path cannot be held: {}",
      String::from_utf8_lossy(path)
    )),
    slates_merge::push::PushRefused::DuplicateName { path } => {
      Some(format!("duplicate path '{path}'"))
    }
    slates_merge::push::PushRefused::TargetNotHeld { path } => {
      Some(format!("symlink target at '{path}' cannot be held"))
    }
    slates_merge::push::PushRefused::KindChanged { path } => {
      Some(format!("entry kind changed at '{path}'"))
    }
    _ => None,
  }
}

/// Plain-English wire text for [`slates_merge::push::PushRefused`].
fn push_refused_words(fault: &slates_merge::push::PushRefused) -> String {
  push_refused_path_words(fault).unwrap_or_else(|| match fault {
    slates_merge::push::PushRefused::UnknownBase { base, head } => {
      format!("base version {base} is past branch head {head}")
    }
    slates_merge::push::PushRefused::PastRoom { asked, room } => {
      format!("work needs {asked} bytes with {room} available")
    }
    slates_merge::push::PushRefused::Compose(err) => {
      format!("work composition refused: {err:?}")
    }
    slates_merge::push::PushRefused::Unplaced { path } => {
      format!("unplaced content at '{path}'")
    }
    _ => format!("{fault:?}"),
  })
}

/// Slates' words for a push work-building refusal in plain English with 40-char lowercase hex node ids.
fn work_refused_words(fault: &WorkRefused) -> Vec<u8> {
  let detail = match fault {
    WorkRefused::Layout(layout) => layout_refused_words(layout),
    WorkRefused::Push(push) => push_refused_words(push),
  };
  refused_message(&detail)
}

/// A push's work by what it moves (A-767 C1, the push spin; main's ruling (1)): the green, the version it is based on and
/// that version's head changeset, and the head it moves to.
pub(crate) type WorkKey = (DbVolumeId, u64, Option<Node>, Node);

/// Where a push's works come from (A-767 C1, the push spin w-balance found: a 64 MiB file's work built in the landing's
/// one step spun its shard past the watchdog; main's ruling (1) of 2026-11-21 13:26).
pub(crate) enum Works<'a> {
  /// Built before the landing a unit a turn ([`built_works`]): taken from here. One the landing's plan names that is
  /// not here marks `missed`, and the landing gives its fork back to its driver, which builds again.
  Built {
    /// The works built, by key.
    built: &'a mut BTreeMap<WorkKey, Increment>,
    /// Whether one the plan names was missing.
    missed: bool,
    /// Remaining uses of each key in this landing's plan, so a key named by more than one change clones until its last.
    uses: &'a mut BTreeMap<WorkKey, usize>,
    /// Their increments held in the content store before the landing (`crate::held_ahead`), which its step names.
    ahead: &'a [crate::held_ahead::HeldAhead],
  },
  /// Planned: each move's key listed and nothing built, a placeholder in each work's place that the plan's caller
  /// drops ([`built_works`]).
  Planning(&'a mut Vec<WorkKey>),
}

/// Format: slates' words for a push whose works' increments the content store lacked room to hold before its landing:
/// nothing of it is kept, and the client may push again.
const UNHELD: &[u8] = b"push refused: the content store could not hold its increments; push again";

/// Format: slates' words for a push whose staged increment failed content-store integrity checks while held ahead:
/// nothing of it is kept, and it is not a retryable push race.
const HOLD_CORRUPT: &[u8] =
  b"push refused: staged increment failed content-store integrity verification";

/// Format: slates' words for a push whose works, built before its landing, are not those its landing's plan names.
const UNBUILT: &[u8] = b"push refused: its works were built for another plan than its landing's";

/// The work moving `named` to `head`: by `works` (module docs of [`Works`]).
fn work((named, head): (&Named, &Node), works: &mut Works<'_>) -> Result<Increment, Box<Refused>> {
  let key = (named.green, named.version, named.head, *head);
  match works {
    Works::Planning(keys) => {
      keys.push(key);
      Ok(Increment {
        id: [0; 32],
        base: named.version,
        doc: slates_merge::ops_doc::OpsDoc::default(),
        post_state: Vec::new(),
        evidence: Vec::new(),
        named: slates_merge::named::Named::default(),
      })
    }
    Works::Built {
      built,
      missed,
      uses,
      ..
    } => {
      let left = uses.get(&key).copied().unwrap_or(0);
      if left > 1 {
        uses.insert(key, left.saturating_sub(1));
        if let Some(work) = built.get(&key) {
          // A clone carries no named run's bytes: the judge reads them from the content store, which holds them whole
          // by the landing's step (A-887, `bring_back_named`).
          return Ok(work.clone());
        }
      }
      if let Some(work) = built.remove(&key) {
        return Ok(work);
      }
      *missed = true;
      Err(abort(UNBUILT.to_vec()))
    }
  }
}

/// The branches the plan changes, as A-635's append takes them: each moved line's work, and each new line owing its push
/// ([`owed_line`]), so no new line's work is built before its green is first reached.
fn changes(
  (plan, read): (&Plan, &Read),
  (name, works): ([u8; 32], &mut Works<'_>),
) -> Result<Vec<BranchChange>, Box<Refused>> {
  let mut changes = Vec::new();
  for moved in &plan.lines {
    changes.push(match moved {
      LineMove::Moved { line, head } => {
        let named = read.line(*line)?;
        BranchChange::Update {
          green: named.green,
          work: work((named, head), works)?,
        }
      }
      LineMove::Retired { line } => {
        let named = read.line(*line)?;
        BranchChange::Delete {
          name: named.name.clone(),
          version: named.version,
        }
      }
    });
  }
  for made in &plan.created {
    let base = read.line(made.base)?;
    changes.push(BranchChange::CreateDeferred {
      name: line_name(&made.branch, made.number),
      from: base.green,
      version: base.version,
      push: owed_line(name, base, &made.head)?,
    });
  }
  for moved in &plan.bookmarks {
    changes.push(mark_change((moved, read), works)?);
  }
  Ok(changes)
}

/// The push a new line owes from `base`, the line it is made from as the push read it, to changeset `head` (P2 for
/// Mercurial, main's ruling (A) of 2026-11-26; the many-heads push's (2) and (3)): based at the new green's version 0,
/// which holds `base`'s version, its trees named by their changesets (`slates_hg::push::tree::changeset_tree`), its head
/// the changeset. Its work is built, a unit a turn, only when the green is first reached (`crate::green_ready`), over the
/// trees laid out then: the work its eager create would have made, the same builder over the same trees, though the
/// work's identity hashes its base (0 here; the eager create hashed `base`'s version and was rebased to 0). Before, every
/// new line's work was built ahead of the landing and committed in it, its whole tree when its base was empty (a fresh
/// history's every line), and its chain entry carried that tree into the landing's one record.
fn owed_line(
  name: [u8; 32],
  base: &Named,
  head: &Node,
) -> Result<slates_merge::push::DeferredPush, Box<Refused>> {
  let tree =
    slates_hg::push::tree::changeset_tree(head).ok_or_else(|| abort(NOT_AVAILABLE.to_vec()))?;
  let base_tree = base
    .head
    .filter(|node| *node != slates_hg::NULL_NODE)
    .as_ref()
    .and_then(slates_hg::push::tree::changeset_tree);
  Ok(slates_merge::push::DeferredPush::of(
    &slates_merge::push::Push {
      name,
      base_version: 0,
      base_tree,
      tree,
      head: Some(head.as_slice()),
    },
  ))
}

/// One bookmark's change as A-635's append takes it: a move on its own green, a green made from a line's version (no
/// work where that version's head is the bookmark's node), or its name retired.
fn mark_change(
  (moved, read): (&BookmarkMove, &Read),
  works: &mut Works<'_>,
) -> Result<BranchChange, Box<Refused>> {
  Ok(match moved {
    BookmarkMove::Moved { name, to, .. } => {
      let named = read.mark(name)?;
      BranchChange::Update {
        green: named.green,
        work: work((named, to), works)?,
      }
    }
    BookmarkMove::Created { name, to, base } => {
      let base = read.line(*base)?;
      let work = if base.head == Some(*to) {
        None
      } else {
        Some(work((base, to), works)?)
      };
      BranchChange::Create {
        name: bookmark_name(name),
        from: base.green,
        version: base.version,
        work,
      }
    }
    BookmarkMove::Deleted { name, .. } => {
      let named = read.mark(name)?;
      BranchChange::Delete {
        name: named.name.clone(),
        version: named.version,
      }
    }
  })
}

/// Pushes `check` unless the entry has it already.
fn check_once(checks: &mut Vec<RepositoryCheck>, check: RepositoryCheck) {
  if !checks.contains(&check) {
    checks.push(check);
  }
}

/// The checks the client's own check parts become (module docs).
fn client_checks(unbundle: &Unbundle, read: &Read, checks: &mut Vec<RepositoryCheck>) {
  let head_of = |named: &Named| RepositoryCheck::Head {
    green: named.green,
    version: named.version,
  };
  for taken in &unbundle.parts {
    match &taken.asks {
      Asks::CheckHeads(_) => {
        check_once(checks, read.names_under(LINE_TAG.to_owned()));
        for (named, ..) in &read.lines {
          check_once(checks, head_of(named));
        }
        let (_, markers) = read.logs;
        check_once(
          checks,
          RepositoryCheck::Log {
            log: StateLog::Markers,
            position: markers,
          },
        );
      }
      Asks::CheckUpdatedHeads(nodes) => {
        for (named, branch, _) in read
          .lines
          .iter()
          .filter(|(named, ..)| named.head.is_some_and(|head| nodes.contains(&head)))
        {
          check_once(checks, head_of(named));
          check_once(checks, read.names_under(branch_prefix(branch)));
        }
      }
      Asks::CheckBookmarks(entries) => {
        for entry in entries {
          check_once(checks, read.mark_name(&entry.name));
          if let Ok(named) = read.mark(&entry.name) {
            check_once(checks, head_of(named));
          }
        }
      }
      Asks::CheckPhases(_) => {
        let (phases, _) = read.logs;
        check_once(
          checks,
          RepositoryCheck::Log {
            log: StateLog::Phases,
            position: phases,
          },
        );
      }
      _ => {}
    }
  }
}

/// The entry's checks and state (module docs): the client's checks as positions, the names of every branch and
/// bookmark the push changes, the phases log where it moves roots, the phases and markers logs where it keeps markers
/// (a marker was judged against the phases and the markers held as read), and the roots' changes, then the markers.
fn entry_parts(unbundle: &Unbundle, plan: &Plan, read: &Read) -> EntryParts {
  let mut checks = Vec::new();
  client_checks(unbundle, read, &mut checks);
  for branch in &plan.touched {
    check_once(&mut checks, read.names_under(branch_prefix(branch)));
  }
  for moved in &plan.bookmarks {
    let (BookmarkMove::Moved { name, .. }
    | BookmarkMove::Created { name, .. }
    | BookmarkMove::Deleted { name, .. }) = moved;
    check_once(&mut checks, read.mark_name(name));
  }
  let (phases, markers) = read.logs;
  if !plan.roots.is_empty() || !plan.markers.is_empty() {
    check_once(
      &mut checks,
      RepositoryCheck::Log {
        log: StateLog::Phases,
        position: phases,
      },
    );
  }
  if !plan.markers.is_empty() {
    check_once(
      &mut checks,
      RepositoryCheck::Log {
        log: StateLog::Markers,
        position: markers,
      },
    );
  }
  let state = plan
    .roots
    .iter()
    .map(|change| match change {
      RootChange::Removed(node) => StateChange::PhaseRootRemoved {
        phase: DRAFT,
        node: node.to_vec(),
      },
      RootChange::Added(node) => StateChange::PhaseRootAdded {
        phase: DRAFT,
        node: node.to_vec(),
      },
    })
    .chain(plan.markers.iter().map(|marker| StateChange::MarkerAdded {
      marker: marker.clone(),
    }))
    .collect();
  EntryParts {
    checks,
    names: Vec::new(),
    state,
    objects: Vec::new(),
  }
}

/// The label of a name as the policy reads it (`Name::Hg` takes text).
fn policy_name(name: &[u8]) -> String {
  let mut text = String::new();
  label(name, &mut text);
  text
}

/// Each name the plan changes and the right its change needs (`vcs_policy::admit`), once each, in the order 7.2's `acl`
/// meets them: a line moved, merged away or made on a new branch submits to its branch, a line made beside another head
/// of its branch rewrites it (Mercurial's forced push); a bookmark moved forward or made submits, moved elsewhere
/// rewrites, and deleted deletes. The branches come first, in the order the push brings its first changeset on each,
/// since `acl`'s `_txnhook` walks the new changesets in revision order and refuses at the first a rule refuses (a
/// branch the push brings none on, whose line a merge retires, after them); then the bookmarks, whose part 7.2 applies
/// after the changegroup's.
fn asked(plan: &Plan, read: &Read) -> Vec<Ask> {
  let firsts: BTreeMap<&[u8], (usize, Node)> = plan
    .firsts
    .iter()
    .enumerate()
    .map(|(arrival, (branch, node))| (branch.as_slice(), (arrival, *node)))
    .collect();
  let headed: BTreeSet<&[u8]> = read
    .lines
    .iter()
    .filter(|(named, _, _)| named.head.is_some())
    .map(|(_, branch, _)| branch.as_slice())
    .collect();
  let mut branches: Vec<(usize, Ask)> = Vec::new();
  for moved in &plan.lines {
    let (LineMove::Moved { line, .. } | LineMove::Retired { line }) = moved;
    if let Some((_, branch, _)) = read.lines.get(*line) {
      branches.push(branch_ask(&firsts, branch, Right::Submit));
    }
  }
  for made in &plan.created {
    let right = if headed.contains(made.branch.as_slice()) {
      Right::Rewrite
    } else {
      Right::Submit
    };
    branches.push(branch_ask(&firsts, &made.branch, right));
  }
  branches.sort_by_key(|(arrival, _)| *arrival);
  let mut seen = HashSet::new();
  branches
    .into_iter()
    .map(|(_, ask)| ask)
    .chain(plan.bookmarks.iter().map(bookmark_ask))
    .filter(|ask| seen.insert(ask.clone()))
    .collect()
}

/// The ask about `branch` for `right`, and where `acl` meets the branch: the arrival of the first changeset the push
/// brings on it (`Plan::firsts`), which the ask names; past every arrival, naming none, when it brings none on it.
fn branch_ask(
  firsts: &BTreeMap<&[u8], (usize, Node)>,
  branch: &[u8],
  right: Right,
) -> (usize, Ask) {
  let first = firsts.get(branch).copied();
  let ask = Ask {
    namespace: Namespace::Branch,
    name: policy_name(branch),
    right,
    changeset: first.map(|(_, node)| node),
  };
  (first.map_or(usize::MAX, |(arrival, _)| arrival), ask)
}

/// The ask about a bookmark the plan moves, makes or deletes, naming the node `acl` names: the one it moves to, none for
/// a deletion (7.2 hands `prepushkey` an empty `new`, `bundle2_part_handlers.handlebookmark`).
fn bookmark_ask(moved: &BookmarkMove) -> Ask {
  let (name, right, changeset) = match moved {
    BookmarkMove::Moved {
      name, to, forward, ..
    } => {
      let right = if *forward {
        Right::Submit
      } else {
        Right::Rewrite
      };
      (name, right, Some(*to))
    }
    BookmarkMove::Created { name, to, .. } => (name, Right::Submit, Some(*to)),
    BookmarkMove::Deleted { name, .. } => (name, Right::Delete, None),
  };
  Ask {
    namespace: Namespace::Bookmark,
    name: policy_name(name),
    right,
    changeset,
  }
}

/// The repository's policy asked about every name a prepared push changes, before its verdict (A-622 part 2's
/// `vcs_policy::admit`, §4.17.3 "Push" step 5): refused in `acl`'s words for a rule that denies a name or a list that
/// leaves the principal out, in hgweb's for a principal no rule lets push.
pub(crate) fn admitted(
  state: &ShardState,
  (principal, repository): (&Principal, RepositoryId),
  prepared: &Prepared,
) -> Result<(), Box<Refused>> {
  let record = state
    .db
    .partition()
    .repositories()
    .repository(repository)
    .ok_or_else(|| abort(NOT_AUTHORIZED.to_vec()))?;
  vcs_policy::admit(record, principal, &prepared.asks())
    .map_err(|refusal| policy_refused(refusal, &prepared.asked, principal))
}

/// The answer to a push the policy refused.
fn policy_refused(refusal: PushRefusal, asked: &[Ask], principal: &Principal) -> Box<Refused> {
  let named = |index: u32| usize::try_from(index).ok().and_then(|at| asked.get(at));
  let words = match refusal {
    PushRefusal::Denied { index, .. } => {
      named(index).map(|ask| acl_words(principal, ask, ACL_DENIED))
    }
    PushRefusal::NotListed { index } => {
      named(index).map(|ask| acl_words(principal, ask, ACL_NOT_ALLOWED))
    }
    PushRefusal::NotPermitted { .. } | PushRefusal::OtherTool { .. } => None,
    PushRefusal::Unreadable { .. } => Some(POLICY_UNREADABLE.to_vec()),
    // A requirement's refusals (A-644) never reach a Mercurial push: the database's guard holds the requirement
    // rules to git, and a Mercurial change brings nothing they read (`Prepared::asks`). Answered as hgweb answers a
    // refusal it does not word.
    PushRefusal::MergeCommit { .. }
    | PushRefusal::UnsignedCommit { .. }
    | PushRefusal::Unjudged { .. } => None,
  };
  abort(words.unwrap_or_else(|| NOT_AUTHORIZED.to_vec()))
}

/// `acl`'s words refusing `ask` to `principal` (`verdict` its `denied on` or `not allowed on`): a branch's changeset in
/// `short`'s digits, as `_txnhook` writes a changeset, none for a branch the push brings no changeset on; a bookmark's
/// as `_pkhook` writes the pushkey's `new`, every digit of the node it moves to, none for a deletion.
fn acl_words(principal: &Principal, ask: &Ask, verdict: &[u8]) -> Vec<u8> {
  let kind: &[u8] = match ask.namespace {
    Namespace::Branch => b"branch",
    Namespace::Bookmark => b"bookmark",
    Namespace::Topic => b"topic",
  };
  let mut words = ACL_USER.to_vec();
  words.extend_from_slice(format!("{principal:?}").as_bytes());
  words.extend_from_slice(verdict);
  words.extend_from_slice(kind);
  words.extend_from_slice(b" \"");
  words.extend_from_slice(ask.name.as_bytes());
  words.push(b'"');
  let hex = |node: Node| hex_of(&node).into_bytes();
  let named = match ask.namespace {
    Namespace::Bookmark => Some(ask.changeset.map(hex).unwrap_or_default()),
    Namespace::Branch | Namespace::Topic => ask.changeset.map(|node| {
      let mut digits = hex(node);
      digits.truncate(SHORT_DIGITS);
      digits
    }),
  };
  if let Some(digits) = named {
    words.extend_from_slice(ACL_CHANGESET);
    words.extend_from_slice(&digits);
    words.extend_from_slice(ACL_END);
  }
  words
}

/// One hook the repository's policy configures, as a push runs it: its configured name, its program, and what it is
/// started with (A-597's builders).
#[cfg(unix)]
#[derive(Clone, Debug)]
pub(crate) struct Hook {
  /// Its configured name (`pretxnchangegroup.acl`).
  pub(crate) name: String,
  /// Its program.
  pub(crate) program: std::path::PathBuf,
  /// Its point's arguments, environment and standard input.
  pub(crate) input: HookInput,
}

/// What a push's hooks name of it: the first and last changesets it adds (none when it adds none), and its
/// transaction's id ([`Prepared`]'s).
#[cfg(unix)]
pub(crate) type Added<'a> = (Option<(Node, Node)>, &'a str);

/// The hooks `policy` configures at `point`, in the order it gives them, each started with what `input` makes for its
/// name; none when the push added no changeset (7.2 runs its changegroup hooks only then).
#[cfg(unix)]
fn configured(
  policy: &RepositoryPolicy,
  (point, (added, transaction)): (HookPointName, Added<'_>),
  url: &str,
  input: impl Fn(&str, &vcs_hooks::Changegroup) -> HookInput,
) -> Vec<Hook> {
  let Some((first, last)) = added else {
    return Vec::new();
  };
  let changes = vcs_hooks::Changegroup {
    first: hex_of(&first),
    last: hex_of(&last),
    url: url.to_owned(),
    transaction: transaction.to_owned(),
  };
  policy
    .hooks
    .iter()
    .filter(|hook| hook.point == point)
    .map(|hook| Hook {
      name: hook.name.clone(),
      program: std::path::PathBuf::from(&hook.program),
      input: input(&hook.name, &changes),
    })
    .collect()
}

/// The `pretxnchangegroup` hooks a prepared push runs before its verdict (§4.17.3 "Hooks": admission), over its pending
/// view, `HG_NODE` and `HG_NODE_LAST` the first and last changesets it adds, `HG_TXNID` its transaction, `HG_URL` the
/// transport's `url`.
#[cfg(unix)]
pub(crate) fn admission_hooks(
  policy: &RepositoryPolicy,
  added: Added<'_>,
  (view, url): (PendingView, &str),
) -> Vec<Hook> {
  configured(
    policy,
    (HookPointName::HgPretxnchangegroup, added),
    url,
    |name, changes| vcs_hooks::hg_pretxnchangegroup(view, name, changes),
  )
}

/// The `changegroup` hooks a landed push runs after its commit (§4.17.3 "Hooks": observing), over the committed view,
/// in the admission hooks' transaction.
#[cfg(unix)]
pub(crate) fn observing_hooks(
  policy: &RepositoryPolicy,
  added: Added<'_>,
  (view, url): (CommittedView, &str),
) -> Vec<Hook> {
  configured(
    policy,
    (HookPointName::HgChangegroup, added),
    url,
    |name, changes| vcs_hooks::hg_changegroup(view, name, changes),
  )
}

/// What running a push's hooks answered: the `output` parts their words make, the first refusal's answer, and each
/// run's lesson for its hook's learned times, in order.
#[cfg(unix)]
#[derive(Debug, Default)]
pub(crate) struct HooksRan {
  /// The `output` parts.
  pub(crate) output: Vec<Replied>,
  /// The first refusal, in 7.2's words.
  pub(crate) refused: Option<Refused>,
  /// Each run's lesson.
  pub(crate) lessons: Vec<Lesson>,
}

/// How a hook that did not accept ended, in 7.2's words (`hook.py` `_exthook`, `procutil.explainexit`: `%s hook %s`,
/// `exited with status %d` or `killed by signal %d`), and slates' for a run past its learned bound, a client gone, or a
/// program that could not be started.
#[cfg(unix)]
fn hook_words(name: &str, outcome: &Outcome) -> Vec<u8> {
  let status = |status: ExitStatus| match status {
    ExitStatus::Code(code) => format!("exited with status {code}"),
    ExitStatus::Signal(signal) => format!("killed by signal {signal}"),
  };
  let desc = match outcome {
    Outcome::Refused { status: ended, .. } => status(*ended),
    Outcome::TimedOut { bound_ns, .. } => format!("ran past its bound of {bound_ns} ns"),
    Outcome::Unstartable { cause } => format!("could not be started ({cause:?})"),
    Outcome::Abandoned => "was ended: its client left".to_owned(),
    Outcome::Accepted { .. } => "accepted".to_owned(),
  };
  format!("{name} hook {desc}").into_bytes()
}

/// Runs `hooks` in their order (§4.17.3 "Hooks"), each held to its bound in `bounds` (its learned times', none before
/// its first finished run) and over the view at `view_root`, its words kept up to `words_cap` and written as `output`
/// parts naming `in_reply_to`; the first that does not accept stops the rest and answers in 7.2's words, as 7.2 stops
/// at a throwing hook. Ended at once when `client_gone` resolves.
#[cfg(unix)]
pub(crate) async fn run_hooks<G: core::future::Future<Output = ()> + Unpin>(
  (hooks, bounds): (&[Hook], &[Option<u64>]),
  (view_root, words_cap, in_reply_to): (&std::path::Path, usize, Option<u32>),
  client_gone: &mut G,
) -> HooksRan {
  let mut ran = HooksRan::default();
  for (at, hook) in hooks.iter().enumerate() {
    let launch = Launch {
      program: &hook.program,
      input: &hook.input,
      view_root,
      words_cap,
    };
    let bound = bounds.get(at).copied().flatten();
    let ended = hook_driver::run(launch, bound, &mut *client_gone).await;
    ran.lessons.push(ended.lesson);
    let words = match &ended.outcome {
      Outcome::Accepted { words }
      | Outcome::Refused { words, .. }
      | Outcome::TimedOut { words, .. } => words.kept.clone(),
      Outcome::Abandoned | Outcome::Unstartable { .. } => Vec::new(),
    };
    if !words.is_empty() {
      ran.output.push(Replied::Output { in_reply_to, words });
    }
    if !matches!(ended.outcome, Outcome::Accepted { .. }) {
      ran.refused = Some(*abort(hook_words(&hook.name, &ended.outcome)));
      break;
    }
  }
  ran
}

/// What a landing answered, and what it gave back.
#[derive(Debug)]
pub(crate) struct Landed {
  /// The reply to an accepted push, or the error part refusing it.
  pub(crate) answer: Result<Reply, Refused>,
  /// The release of the index the landing let go of: the one replaced once the push committed, or the fork when it did
  /// not; refused, the store's count of holds is off, which its caller reports.
  pub(crate) released: Result<(), IndexRefused>,
}

/// Lands `prepared` on `repository` by `principal` (module docs, "Two steps"): its revisions kept in a fork of the
/// repository's index in its store on this shard, its entry appended, and the fork put in the index's place once the
/// entry committed, or released.
pub(crate) fn land(
  state: &mut ShardState,
  (principal, repository): (&Principal, RepositoryId),
  prepared: Prepared,
  creates: Option<&mut push::PreparedCreates>,
) -> Landed {
  let Prepared {
    changes,
    parts,
    forked,
    replied,
    wanted,
    held_ahead,
    ..
  } = prepared;
  // A fork made from an index another push replaced since names its parents by numbers that index no longer gives:
  // never put in the index's place (A-720 part 2b re-bases it before its landing).
  if forked
    .as_ref()
    .is_some_and(|forked| is_stale(state, repository, forked))
  {
    let released = match forked {
      Some(Forked { fork, .. }) => release_index(state, fork),
      None => Ok(()),
    };
    return Landed {
      answer: Err(*abort(MOVED.to_vec())),
      released,
    };
  }
  let mut forked = forked;
  // Its revisions sized in the fork that takes the index's place, after any re-base (goal 93, cut 2).
  if let Some(forked) = forked.as_mut() {
    vcs_store::hg_sized::size_fork(state, forked);
  }
  let Some(Forked {
    fork,
    intaken,
    record: written,
    ..
  }) = forked
  else {
    // A push bringing no changesets (`hg push -B` over changesets held) lands its creates made ahead too: their works
    // were taken out of `changes` when they were planned.
    let appended = push::push_unrecorded(
      state,
      (principal, repository),
      (changes, &held_ahead, creates),
      parts,
    );
    if appended.is_ok() {
      crate::vcs_http::hg_cache::invalidate_revlogs_in(state, repository);
    }
    return Landed {
      answer: appended
        .map(|_| Reply::accepted(&replied, wanted))
        .map_err(|refused| *append_refused(&refused)),
      released: Ok(()),
    };
  };
  // The push's record, the revisions it kept written from the fork in the order kept, within the room the landing runs
  // within (A-680 part 2c, A-720); a push that kept none records none.
  // A push that kept revisions carries the reference to its run on the node's store (`recorded`); without one
  // it is refused, never recorded in the register instead (main's ruling of 2026-11-20, decision 1).
  let written = (!intaken.logs.is_empty()).then_some(written);
  let record = match written {
    None => None,
    Some(Some(bytes)) => Some(bytes),
    Some(None) => {
      return Landed {
        answer: Err(*abort(UNRECORDED.to_vec())),
        released: release_index(state, fork),
      };
    }
  };
  let appended = match record {
    Some(record) => push::push_hg(
      state,
      (principal, repository),
      (changes, &held_ahead, creates),
      parts,
      record,
    ),
    None => push::push_unrecorded(
      state,
      (principal, repository),
      (changes, &held_ahead, creates),
      parts,
    ),
  };
  match appended {
    Ok(_) => Landed {
      answer: Ok(Reply::accepted(&replied, wanted)),
      released: replace_index(state, repository, fork),
    },
    Err(refused) => Landed {
      answer: Err(*append_refused(&refused)),
      released: release_index(state, fork),
    },
  }
}

/// Puts `fork` in repository `repository`'s index's place and gives back the index it replaces, settling the shard's
/// charge; a store no longer held gives the fork back instead. Pending green `NameHold`s are applied first so an
/// object a just-committed green named outlives the old index's release (A-760 (b) 4d). The replies cached over the index
/// replaced are invalidated in this same step, so no reader on any shard is answered one once the push is committed,
/// however long its let-go runs after.
fn replace_index(
  state: &mut ShardState,
  repository: RepositoryId,
  fork: HgIndex,
) -> Result<(), IndexRefused> {
  hg_view::walks_noted(state, &fork);
  let to_release = vcs_store::within_budget(state, 0, |stores| {
    let Some((_, store)) = stores.mercurial(repository) else {
      return fork;
    };
    let old = core::mem::replace(&mut store.index, fork);
    stores.index_changed(repository);
    old
  });
  crate::vcs_http::hg_cache::invalidate_revlogs_in(state, repository);
  release_index(state, to_release)
}

/// Gives back a fork no entry committed, settling the shard's charge, applying pending green
/// `NameHold`s before any hold drops (A-760 (b) 4d).
fn release_index(state: &mut ShardState, index: HgIndex) -> Result<(), IndexRefused> {
  vcs_store::name_holds::freeing(state, |content| {
    content.map_or(Ok(()), |content| index.release(content))
  })
}

/// What a push brings over a transport (module docs, "The driver"): who sends it, its `heads` argument read, and its
/// bundle's bytes.
pub(crate) type Pushing<'p> = (&'p Principal, &'p HeadsArgument, &'p [u8]);

/// A push's changegroup taken into its own fork (A-720): the fork, what it brought, and the generation of the index it
/// was forked from, so a landing knows whether another push landed meanwhile.
#[derive(Debug)]
pub(crate) struct Forked {
  /// The fork: the repository's revisions as they were, and the push's.
  pub(crate) fork: HgIndex,
  /// What the push brought.
  pub(crate) intaken: Intaken,
  /// The generation of the index the fork was made from (`vcs_store::VcsStores::generation_of`).
  pub(crate) generation: u64,
  /// Its record, the changegroup as it arrived, written a part a slice before its landing (A-732's writer, A-729 part
  /// 2); none until written. A re-base keeps it: the changegroup is the same whatever the fork's numbers.
  pub(crate) record: Option<Vec<u8>>,
  /// The changegroup as it arrived, its version and bytes: the push's record (A-729 part 2).
  pub(crate) changegroup: (Version, Vec<u8>),
  /// The room the push's intake began within, which its record names so a replay's intake runs within it too.
  pub(crate) room: u64,
  /// Its kept texts' segments cut and not yet landed, each with its record written as it was cut
  /// ([`hg_run`](super::hg_run)): a test's driver's, landed at its landing (`store_blocking`, the tests'); the daemon's
  /// driver lands each as it is cut.
  pub(crate) segments: Vec<RecordedSegment>,
  /// Each kept revision of its segments landed so far, its chunk's length as the segment made it: what its fork is
  /// sized by at its landing ([`vcs_store::hg_sized::size_fork`]; goal 93, cut 2).
  pub(crate) sized: Vec<slates_hg::push::sized::Landed>,
}

/// A segment cut and its `Record`, written from the fork it was cut from as it was cut (record v10, its rows by node,
/// so it lands over whatever index the push's fork is re-based onto).
pub(crate) type RecordedSegment = (PushSegment, Vec<u8>);

/// One `unbundle` on `repository`'s owner shard (module docs, "The driver"; A-720): its `heads` argument judged and its
/// bundle read over the served view; its changegroup taken into its own fork a slice at a time, each slice within the
/// shard's step quantum and a yield between, so a push of any size never holds the shard past a step and pushes to one
/// repository are taken side by side; then, in one step, judged over the view as it is at landing and landed. What it
/// came to, as 7.2 answers it before a transport frames the answer; none when no served view could be made.
///
/// The push is counted as its repository's intake (A-724 piece 3c, §4.17.5): live among the shard's intakes from its
/// start until it ends however it ends (`crate::vcs_share::Live`, so other repositories' rooms are divided while it
/// runs), begun on the repository's usage row with its principal, and answered there with its bundle's bytes, learned
/// as the repository's next intake (`slates_vcs::Rates`), once it comes to an answer.
pub(crate) async fn unbundle(
  repository: RepositoryId,
  pushing: Pushing<'_>,
  room: &mut Admission,
) -> Option<PushOutcome> {
  let (principal, _, bundle) = pushing;
  let _live = crate::vcs_share::Live::begin(repository);
  let _ = crate::state::with_state(|state| {
    let now = slates_rt::futures::now_ns();
    state
      .vcs_usage
      .begun(&repository, principal, slates_vcs::Work::Intake, now);
  });
  // A-724 piece 3 (w-hg's leave): a bundle larger than what its room has left, where the room is the repository's share
  // while others push (or the snapshot slot's room), is refused before it is read, in words naming that bound, never
  // as a push past the server's room.
  let past = crate::state::with_state(|state| {
    past_its_bound(state, repository, lend_of(bundle), room.left())
  });
  let outcome = match past.flatten() {
    Some(words) => Some(PushOutcome::Unprocessed(words)),
    None => unbundled(repository, pushing, room).await,
  };
  if outcome.is_some() {
    let _ = crate::state::with_state(|state| {
      let now = slates_rt::futures::now_ns();
      state
        .vcs_usage
        .answered(&repository, slates_vcs::Work::Intake, lend_of(bundle), now);
    });
  }
  outcome
}

/// 7.2's `pusherr` words for a push of `asked` bytes whose room had `left` (A-724 piece 3, §4.17.5 "Admission and
/// backpressure"), where the room is bound by the repository's share while other repositories push, or by its
/// partition's snapshot slot's room: worded as git's `PushFailed::PastShare` and `PastSnapshot` are, naming the bound and
/// that a retry may pass. None where the bundle fits, or where the room is all the shard can admit (a push past that is
/// refused as it is read, in the words of a push past the server's room).
fn past_its_bound(
  state: &mut ShardState,
  repository: RepositoryId,
  asked: u64,
  left: u64,
) -> Option<Vec<u8>> {
  if asked <= left {
    return None;
  }
  match crate::vcs_share::room(state, repository).bound {
    crate::vcs_share::Bound::Share { share, held } => Some(
      format!(
        "push refused: the push needs {asked} bytes where the repository's share of this server had {left} left (its \
         share {share} bytes, {held} of them held) while other repositories push: retry once their pushes end\n"
      )
      .into_bytes(),
    ),
    crate::vcs_share::Bound::Snapshot { room } => Some(
      format!(
        "push refused: the push needs {asked} bytes where its partition's snapshot had {left} left of {room}: retry once \
         the server lays its snapshot out larger\n"
      )
      .into_bytes(),
    ),
    crate::vcs_share::Bound::Shard => None,
  }
}

/// [`unbundle`]'s push, uncounted.
async fn unbundled(
  repository: RepositoryId,
  (principal, heads, bundle): Pushing<'_>,
  room: &mut Admission,
) -> Option<PushOutcome> {
  // A-740: a shard stuck in this step names it.
  let _doing = slates_rt::futures::doing("hg_push::unbundle");
  let fronted = {
    let _doing = slates_rt::futures::doing("hg_push::front");
    crate::state::with_state(|state| {
      vcs_store::lent_state(state, |state| {
        front(state, repository, (heads, bundle), room)
      })
    })
  };
  let mut unbundle = match fronted.flatten()? {
    Ok(unbundle) => unbundle,
    Err(outcome) => return Some(outcome),
  };
  let name = named_push(repository, bundle).await;
  let Some(changegroup) = unbundle.take_changegroup() else {
    return landed_after_builds(repository, (principal, name), &unbundle, None, None, room).await;
  };
  // Taken, its segments landed as they are cut, apart from the landing turn (`hg_run`); its entry committed in one step
  // under the turn, its fork re-based first where another landing replaced its index meanwhile (`Committing`).
  let (forked, mut run) = match take_sliced(repository, changegroup, lend_of(bundle), room).await? {
    Ok(taken) => taken,
    Err(outcome) => return Some(outcome),
  };
  let started = start_recorded(repository, &forked, &mut run).await?;
  let outcome = match started {
    Ok(pending) => {
      landed_recorded(
        repository,
        (principal, name),
        &unbundle,
        forked,
        pending.map(|land| (&mut run, land)),
        room,
      )
      .await
    }
    Err(outcome) => {
      give_back(Some(forked));
      Some(outcome)
    }
  };
  settle_run(run, outcome.as_ref()).await;
  outcome
}

/// [`unbundled`]'s landing once its segment-list landing is launched ([`landed_after_builds`]),
/// settling the segment-list barrier first when a test armed `TEST_HOLD_NEXT_LANDING`, or
/// overlapping the `SLSF` sync barrier with worktree builds otherwise.
async fn landed_recorded(
  repository: RepositoryId,
  (principal, name): (&Principal, [u8; 32]),
  unbundle: &Unbundle,
  forked: Forked,
  pending_record: Option<(&mut super::hg_run::Run, super::hg_run::PendingListLand)>,
  room: &mut Admission,
) -> Option<PushOutcome> {
  #[cfg(test)]
  let (forked, pending_record) = {
    let mut forked = forked;
    let mut pending_record = pending_record;
    if TEST_HOLD_NEXT_LANDING.with(core::cell::Cell::get) {
      if let Some((run, pending)) = pending_record.take()
        && let Err(outcome) = finish_recorded(&mut forked, run, pending).await?
      {
        give_back(Some(forked));
        return Some(outcome);
      }
      held_before_landing().await;
    }
    (forked, pending_record)
  };
  landed_after_builds(
    repository,
    (principal, name),
    unbundle,
    Some(forked),
    pending_record,
    room,
  )
  .await
}

#[cfg(test)]
std::thread_local! {
  /// Set by a test on this shard's thread ([`hold_next_landing`]): the next push to reach its landing, its changegroup
  /// taken and its segments landed, holds there until the test releases it ([`release_held_landing`]), so another push
  /// can land between its intake and its landing. A test hold, since the product holds a push before its landing nowhere:
  /// a green whose write policy asks for an approval refuses a push `ApprovalRequired` (`repository::push`), never
  /// waiting on one, so a race between a push's read and its landing can be staged only so (main's ruling of
  /// 2026-11-26 for hg_push's race histories).
  static TEST_HOLD_NEXT_LANDING: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
  /// Whether a push is held at its landing now ([`landing_held`]).
  static TEST_LANDING_HELD: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
  /// Set by [`release_held_landing`]: the held push goes on.
  static TEST_LANDING_RELEASED: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
  /// The held push's task, woken by its release.
  static TEST_HELD_LANDING: core::cell::RefCell<Option<core::task::Waker>> =
    const { core::cell::RefCell::new(None) };
}

/// Holds a push at its landing where a test asked for the next one to hold ([`TEST_HOLD_NEXT_LANDING`]), until the test
/// releases it: woken by the release itself, no timed poll (R3).
#[cfg(test)]
async fn held_before_landing() {
  if !TEST_HOLD_NEXT_LANDING.with(|hold| hold.replace(false)) {
    return;
  }
  TEST_LANDING_HELD.with(|held| held.set(true));
  core::future::poll_fn(|context| {
    if TEST_LANDING_RELEASED.with(|released| released.replace(false)) {
      return core::task::Poll::Ready(());
    }
    TEST_HELD_LANDING.with(|held| *held.borrow_mut() = Some(context.waker().clone()));
    core::task::Poll::Pending
  })
  .await;
  TEST_LANDING_HELD.with(|held| held.set(false));
}

/// Asks the next push to reach its landing on this shard's thread to hold there ([`held_before_landing`]).
#[cfg(test)]
pub(crate) fn hold_next_landing() {
  TEST_HOLD_NEXT_LANDING.with(|hold| hold.set(true));
}

/// Whether a push is held at its landing on this shard's thread now.
#[cfg(test)]
pub(crate) fn landing_held() -> bool {
  TEST_LANDING_HELD.with(core::cell::Cell::get)
}

/// Releases the push held at its landing on this shard's thread: its flag set and its task woken.
#[cfg(test)]
pub(crate) fn release_held_landing() {
  TEST_LANDING_RELEASED.with(|released| released.set(true));
  if let Some(waker) = TEST_HELD_LANDING.with(|held| held.borrow_mut().take()) {
    waker.wake();
  }
}

/// A push's run once its outcome stands. Committed, its file revisions are noted for a home and let go a turn at a time
/// (`hg_run::let_go_committed`): a whole history's are hundreds of thousands, never one poll's work. Else its run is
/// forgotten.
async fn settle_run(run: super::hg_run::Run, outcome: Option<&PushOutcome>) {
  if matches!(outcome, Some(PushOutcome::Accepted(_))) {
    let (repository, contents) = run.committed();
    super::hg_run::let_go_committed(
      repository,
      contents,
      (
        super::hg_run::TEXT_BYTES_LET_GO,
        super::hg_run::TEXTS_PINNED,
      ),
    )
    .await;
  } else {
    let _ = crate::state::with_state(move |state| run.abandon(state));
  }
}

/// An overlapped segment-list landing in flight during worktree builds, paired with its owning
/// [`hg_run::Run`] so any `slates-store` readback or fork rebase can settle it on demand.
type PendingRecord<'a> = Option<(&'a mut super::hg_run::Run, super::hg_run::PendingListLand)>;

/// Settles an overlapped [`hg_run::PendingListLand`] before any `slates-store` readback, fork
/// rebase, or landing turn so every buffered segment row is published in `store.rows`. On the
/// uncontended `wb_reads == 0` path this is called only after `WorkBuild` finishes, keeping 100%
/// overlap at zero extra latency.
async fn settle_pending_if_any(
  pending_record: &mut PendingRecord<'_>,
  forked: &mut Option<Forked>,
) -> Option<Result<(), PushOutcome>> {
  let Some((run, pending)) = pending_record.take() else {
    return Some(Ok(()));
  };
  match forked.as_mut() {
    Some(forked_ref) => finish_recorded(forked_ref, run, pending).await,
    None => Some(Ok(())),
  }
}

/// Settles an overlapped [`hg_run::PendingListLand`] strictly before taking the landing turn or
/// committing any register entry, releasing `ahead` and `forked` if the barrier fails.
async fn settle_pending_record(
  pending_record: &mut PendingRecord<'_>,
  forked: &mut Option<Forked>,
  ahead: &[crate::held_ahead::HeldAhead],
) -> Option<Result<(), PushOutcome>> {
  if let Err(outcome) = settle_pending_if_any(pending_record, forked).await? {
    let _ = crate::state::with_state(|state| crate::held_ahead::give_back(state, ahead));
    give_back(forked.take());
    return Some(Err(outcome));
  }
  Some(Ok(()))
}

/// Runs [`fresh_works_held_ahead`] and settles any overlapped [`hg_run::PendingListLand`]
/// strictly before taking the landing turn or committing a register entry.
async fn prepare_landing_try(
  repository: RepositoryId,
  (principal, name): (&Principal, [u8; 32]),
  unbundle: &Unbundle,
  (committing, forked, pending_record): (
    &mut Committing,
    &mut Option<Forked>,
    &mut PendingRecord<'_>,
  ),
  (room, pinned): (&Admission, &mut crate::green_ready::Pinned),
) -> Option<Result<(Vec<WorkKey>, BuiltWorks, Vec<crate::held_ahead::HeldAhead>), PushOutcome>> {
  let held = fresh_works_held_ahead(
    repository,
    (principal, name),
    unbundle,
    (committing, forked, pending_record),
    (room, pinned),
  )
  .await?;
  let (plan, built, ahead) = match held {
    Ok(prepared) => prepared,
    Err(outcome) => {
      give_back(forked.take());
      return Some(Err(outcome));
    }
  };
  if let Err(outcome) = settle_pending_record(pending_record, forked, &ahead).await? {
    return Some(Err(outcome));
  }
  Some(Ok((plan, built, ahead)))
}

/// [`unbundle`]'s landing: its works built and held ahead, then `forked` recorded and landed in one step against the
/// index as it is then, its repository's landing turn taken for that step alone ([`hg_run`](super::hg_run),
/// [`Committing`]); a fork another landing made stale meanwhile re-based first, and its works built again.
async fn landed_after_builds(
  repository: RepositoryId,
  (principal, name): (&Principal, [u8; 32]),
  unbundle: &Unbundle,
  mut forked: Option<Forked>,
  mut pending_record: Option<(&mut super::hg_run::Run, super::hg_run::PendingListLand)>,
  room: &mut Admission,
) -> Option<PushOutcome> {
  let mut last_plan: Option<Vec<WorkKey>> = None;
  let mut committing = Committing::default();
  // The lines owing their pushes this push moves, made through the door and held until it ends (P2).
  let mut pinned = crate::green_ready::Pinned::default();
  loop {
    let prepared = prepare_landing_try(
      repository,
      (principal, name),
      unbundle,
      (&mut committing, &mut forked, &mut pending_record),
      (room, &mut pinned),
    )
    .await?;
    let (plan, (mut built, named), ahead) = match prepared {
      Ok(prepared) => prepared,
      Err(outcome) => return Some(outcome),
    };
    // Its named texts held whole for the landing's judge, through its end (A-887).
    let _pins = match readied(repository, (&mut committing, &mut forked), &named, &ahead).await? {
      Readied::Land(pins) => pins,
      Readied::Again => continue,
      Readied::Refused(outcome) => {
        give_back(forked);
        return Some(outcome);
      }
    };
    let judging_step = slates_rt::futures::doing("hg_push::landing");
    let tried = crate::state::with_state(|state| {
      judge_built(
        state,
        (repository, (principal, name), unbundle),
        (forked.take(), &mut built, &plan, &ahead),
        room,
      )
    });
    drop(judging_step);
    let landed = match tried? {
      Judging::Done(outcome) => outcome,
      // Its creates made a slice a turn ahead of its landing's step, under the turn it holds (goal 93, the landing spin).
      Judging::Judged(prepared) => {
        land_sliced((principal, repository), prepared, &ahead, room).await
      }
      // The landing's plan named a work not built: the view moved between the plan and the landing. Built again while
      // the plan changes; the same plan missing twice is refused, typed, never looped on.
      Judging::Unbuilt(back) => {
        crate::state::with_state(|state| crate::held_ahead::give_back(state, &ahead))?;
        forked = *back;
        if last_plan.as_ref() == Some(&plan) {
          give_back(forked);
          return Some(PushOutcome::refused(&abort(UNBUILT.to_vec())));
        }
        last_plan = Some(plan);
        continue;
      }
    };
    // What its entry did not name given back whatever it answered, and its turn noted landed.
    crate::state::with_state(|state| {
      crate::held_ahead::give_back(state, &ahead);
      committing.landed(state);
    })?;
    return landed;
  }
}

/// Where a push stands once its works are built and held ahead ([`readied`]).
enum Readied {
  /// It lands now, its named texts held whole by these pins until the landing ends (A-887).
  Land(Vec<vcs_store::named_objects::ReadPin>),
  /// Its fork was re-based: its works are built again over the index as it is now.
  Again,
  /// It is refused so.
  Refused(PushOutcome),
}

/// A push's landing turn taken ([`Committing::ready`]) and the named texts its works name brought back through its fork
/// ([`bring_back_named`]): it lands, it is built again, or it is refused, what it held ahead given back but for the
/// first. None where the store went away.
async fn readied(
  repository: RepositoryId,
  (committing, forked): (&mut Committing, &mut Option<Forked>),
  named: &[NamedRevision],
  ahead: &[crate::held_ahead::HeldAhead],
) -> Option<Readied> {
  let readied = match committing.ready(repository, forked).await? {
    Ok(true) => match bring_back_named(repository, forked.as_ref(), named).await {
      Ok(pins) => return Some(Readied::Land(pins)),
      Err(_) => Readied::Refused(PushOutcome::refused(&abort(WORK_TEXT_UNREAD.to_vec()))),
    },
    Ok(false) => Readied::Again,
    Err(outcome) => Readied::Refused(outcome),
  };
  crate::state::with_state(|state| crate::held_ahead::give_back(state, ahead))?;
  Some(readied)
}

/// A push's landing judged in a step of its own, over its works built ([`judged_landing`]): its driver lands what it
/// judged ([`land_sliced`]), then gives back what its entry did not name and notes its turn landed.
fn judge_built(
  state: &mut ShardState,
  (repository, (principal, name), unbundle): (RepositoryId, (&Principal, [u8; 32]), &Unbundle),
  (forked, built, plan, ahead): (
    Option<Forked>,
    &mut BTreeMap<WorkKey, Increment>,
    &[WorkKey],
    &[crate::held_ahead::HeldAhead],
  ),
  room: &mut Admission,
) -> Judging {
  judged_landing(
    state,
    repository,
    (principal, name),
    unbundle,
    forked,
    (
      &mut Works::Built {
        built,
        missed: false,
        ahead,
        uses: &mut uses_of(plan),
      },
      room,
    ),
  )
}

/// A push's entry's commit under its repository's landing turn (main 01a20182's rulings of 2026-11-22 07:32 and 12:00):
/// the turn, taken for the landing's step and held from then to its end, and the re-bases its fork took. A fork another
/// landing made stale while its segments landed apart from the turn is re-based by node ([`rebase::rebase_sliced`])
/// before its works are planned over it, off the turn; found stale again once the turn is taken, it is re-based holding
/// it, and its works built again under it. Held from its first taking to the end, the turn bounds the retries: at most
/// one re-base off it and one holding it, and no other landing can change the plan between a landing's tries (main's
/// bound: never an unbounded retry). A turn still held when it drops gives itself back.
#[derive(Default)]
struct Committing {
  /// The turn, once taken.
  holding: Option<crate::repository::svn_commit::landing::Turn>,
}

impl Committing {
  /// `forked` fresh before its works are planned: re-based off the turn where another landing made it stale, before the
  /// turn is first taken (none can after). The push's refusal where its re-base was refused; none where the store went
  /// away.
  async fn fresh(
    &mut self,
    repository: RepositoryId,
    forked: &mut Option<Forked>,
  ) -> Option<Result<(), PushOutcome>> {
    if self.holding.is_some() || !stale(repository, forked.as_ref())? {
      return Some(Ok(()));
    }
    crate::state::with_state(|state| state.count(super::hg_run::REBASED, 1))?;
    let rebased = rebase::rebase_sliced(repository, forked.take()?).await?;
    #[cfg(test)]
    if super::hg_run::TEST_STALE_AFTER_REBASE.with(core::cell::Cell::take) {
      crate::state::with_state(|state| state.vcs_stores.index_changed(repository))?;
    }
    Some(rebased.map(|rebased| *forked = Some(rebased)))
  }

  /// Ready to land `forked`: the turn held (a push that brought a changegroup's), its fork fresh. False where it was
  /// re-based holding the turn, its works to be built again under it; the push's refusal past the turn's patience or
  /// where its re-base was refused; none where the store went away.
  async fn ready(
    &mut self,
    repository: RepositoryId,
    forked: &mut Option<Forked>,
  ) -> Option<Result<bool, PushOutcome>> {
    if forked.is_none() {
      return Some(Ok(true));
    }
    if self.holding.is_none() {
      match super::hg_run::commit_turn(repository).await? {
        Ok(turn) => self.holding = Some(turn),
        Err(words) => return Some(Err(PushOutcome::refused(&abort(words)))),
      }
    }
    if !stale(repository, forked.as_ref())? {
      return Some(Ok(true));
    }
    crate::state::with_state(|state| {
      state.count(super::hg_run::REBASED, 1);
      state.count(super::hg_run::REBASED_IN_TURN, 1);
    })?;
    let rebased = rebase::rebase_sliced(repository, forked.take()?).await?;
    Some(rebased.map(|rebased| {
      *forked = Some(rebased);
      false
    }))
  }

  /// The landing's step ended with its outcome: the turn given back.
  fn landed(&mut self, state: &mut ShardState) {
    if let Some(turn) = self.holding.take() {
      turn.give_back(state);
    }
  }
}

/// Whether `forked` was made from an index another landing of `repository` has replaced since; none where the shard's
/// state is gone.
fn stale(repository: RepositoryId, forked: Option<&Forked>) -> Option<bool> {
  crate::state::with_state(|state| forked.is_some_and(|fork| is_stale(state, repository, fork)))
}

/// How many of a plan's changes each of its works moves ([`Works::Built`]'s `uses`).
fn uses_of(plan: &[WorkKey]) -> BTreeMap<WorkKey, usize> {
  let mut uses = BTreeMap::new();
  for key in plan {
    let counted: &mut usize = uses.entry(*key).or_insert(0);
    *counted = counted.saturating_add(1);
  }
  uses
}

/// Gives a push's fork back where its landing will not take it.
fn give_back(forked: Option<Forked>) {
  if forked.is_some() {
    let _ = crate::state::with_state(|state| give_back_in(state, forked));
  }
}

/// [`give_back`] on a shard whose state the caller holds already (a nested `with_state` would answer nothing).
fn give_back_in(state: &mut ShardState, forked: Option<Forked>) {
  let Some(forked) = forked else {
    return;
  };
  if release_index(state, forked.fork).is_err() {
    state.count(vcs_store::RELEASE_REFUSED, 1);
  }
}

/// Counter: a push's work built a unit a turn before its landing (A-767 C1, the push spin; main's ruling (1)). Format: a
/// counter name in the status report.
pub(crate) const WORKS_BUILT: &str = "vcs.hg.push_works_built";
/// Counter: the turns a push's works took to build. Format: a counter name in the status report.
pub(crate) const WORK_TURNS: &str = "vcs.hg.push_work_turns";

/// [`landed_after_builds`]' try, before its judge: a fork another landing made stale while its segments landed re-based
/// first ([`Committing::fresh`], settling any in-flight `PendingListLand` before rebase can query `slates-store`), then
/// its works built and held ahead over it ([`works_held_ahead`]). The push's refusal where either refused it; `None`
/// where the store went away.
async fn fresh_works_held_ahead(
  repository: RepositoryId,
  (principal, name): (&Principal, [u8; 32]),
  unbundle: &Unbundle,
  (committing, forked, pending_record): (
    &mut Committing,
    &mut Option<Forked>,
    &mut PendingRecord<'_>,
  ),
  (room, pinned): (&Admission, &mut crate::green_ready::Pinned),
) -> Option<Result<(Vec<WorkKey>, BuiltWorks, Vec<crate::held_ahead::HeldAhead>), PushOutcome>> {
  if committing.holding.is_none() && stale(repository, forked.as_ref())? {
    if let Err(outcome) = settle_pending_if_any(pending_record, forked).await? {
      return Some(Err(outcome));
    }
    if let Err(outcome) = committing.fresh(repository, forked).await? {
      return Some(Err(outcome));
    }
  }
  works_held_ahead(
    repository,
    (principal, name),
    unbundle,
    (forked, pending_record),
    (room, pinned),
  )
  .await
}

/// A landing try's works and their increments, held ahead of its step. The works first, a unit a turn (main's ruling
/// (1)): the landing's one step takes them, never builds them. Their increments held in the content store next, a unit
/// a turn: the landing's step names them, never hashes or copies them (`crate::held_ahead`). The push's refusal where
/// either was refused; `None` where the store went away.
async fn works_held_ahead(
  repository: RepositoryId,
  (principal, name): (&Principal, [u8; 32]),
  unbundle: &Unbundle,
  (forked, pending_record): (&mut Option<Forked>, &mut PendingRecord<'_>),
  (room, pinned): (&Admission, &mut crate::green_ready::Pinned),
) -> Option<Result<(Vec<WorkKey>, BuiltWorks, Vec<crate::held_ahead::HeldAhead>), PushOutcome>> {
  let (plan, built) = match built_works(
    repository,
    (principal, name),
    unbundle,
    (forked, pending_record),
    (room, pinned),
  )
  .await?
  {
    Ok(planned) => planned,
    Err(outcome) => return Some(Err(outcome)),
  };
  let ahead = match held_ahead_waiting(repository, &built.0).await? {
    Ok(ahead) => ahead,
    Err(refusal) => return Some(Err(hold_refused_outcome(refusal))),
  };
  Some(Ok((plan, built, ahead)))
}

/// A push's works by key, and each file revision they name by its stored bytes' object (A-887): the object, the path
/// and the node it is brought back by, each once.
type BuiltWorks = (BTreeMap<WorkKey, Increment>, Vec<NamedRevision>);

/// A file revision a push's work names by its stored bytes' object (A-887): the object, the file's path and the
/// revision's node.
type NamedRevision = (slates_merge::named::Identity, Vec<u8>, Node);

/// Brings back from the node's changeset store, through `forked`'s fork, each of `named` whose windows the content store
/// let go once its segment was durable (A-887; main 01a20182's ruling of 2026-11-24 00:16 on the window before the
/// entry commits): each pinned from a landed let-go before it is asked for, so none goes while another comes back, and
/// kept until the pins drop at the landing's end. The judge then reads every named run from the content store
/// (`svn_commit::read_named`), a clone's as the work's own. Refused as the first refused bring-back.
async fn bring_back_named(
  repository: RepositoryId,
  forked: Option<&Forked>,
  named: &[NamedRevision],
) -> Result<Vec<vcs_store::named_objects::ReadPin>, BringBackRefused> {
  let mut pins = Vec::new();
  for (identity, path, node) in named {
    let whole = crate::state::with_state(|state| vcs_store::hg_named::held_whole(state, *identity));
    if whole.unwrap_or(false) {
      continue;
    }
    let (pin, _) = vcs_store::named_objects::pin_range(*identity, (0, identity.len))
      .map_err(|_| BringBackRefused::NotHeld)?;
    pins.push(pin);
    let revision = (path.clone(), *node);
    match forked {
      Some(forked) => bring_back_file_on(&mut ThisShard, repository, forked, revision).await?,
      None => bring_back_file_on(&mut ThisShard, repository, Committed, revision).await?,
    }
    let whole = crate::state::with_state(|state| vcs_store::hg_named::held_whole(state, *identity));
    if !whole.unwrap_or(false) {
      return Err(BringBackRefused::NotWhole);
    }
    crate::state::with_state(|state| state.count(PUSHED_TEXTS_BROUGHT_BACK, 1));
  }
  Ok(pins)
}

/// Counter: a push's named file text brought back from the node's changeset store through its fork before its landing,
/// its windows let go once its segment was durable (A-887). Format: a counter name in the status report.
pub(crate) const PUSHED_TEXTS_BROUGHT_BACK: &str = "vcs.hg.pushed_texts_brought_back";

/// The shard's content arena and repository content store as a push's planning reads them ([`built_works`]): the
/// arena's held frees, capacity, mapped, allocated bytes and allocations, then the content store's used bytes, objects
/// and windows kept, for a log line.
fn planning_reading(state: &ShardState) -> String {
  // Inside a lend the shard's chunk store is the windows' (`vcs_store::lent_state`), the shard's a placeholder.
  let arena = vcs_store::chunk_windows(&state.vcs_stores)
    .map(vcs_store::arena_windows::ChunkWindows::lent_chunks)
    .filter(|chunks| chunks.arena().capacity() > 0)
    .unwrap_or(&state.store.content)
    .arena();
  let census = state
    .vcs_stores
    .content()
    .map(slates_vcs::ContentStore::census);
  format!(
    "(arena held {} capacity {} mapped {} allocated {} allocations {}; content {:?})",
    arena.deferred_bytes(),
    arena.capacity(),
    arena.mapped_bytes(),
    arena.allocated_bytes(),
    arena.allocations(),
    census.map(|census| (census.used, census.objects, census.stored)),
  )
}

/// The works `forked`'s push makes, built before its landing a unit a turn (A-767 C1, the push spin; main's ruling (1)
/// of 2026-11-21 13:26): its moves planned as the landing will judge them ([`Works::Planning`], within a copy of
/// `room`), each one's trees laid out in a turn of its own (`tree::begin_work`), then its builder advanced a turn at a
/// time under A-783 adaptive pacing ([`work_built`]), the push's revisions read through its fork. The plan and the works, by
/// key; what refused them; none when the store went away. Nothing reads a work before the landing takes it, and a
/// daemon killed meanwhile leaves nothing: the push is retried whole.
async fn built_works(
  repository: RepositoryId,
  (principal, name): (&Principal, [u8; 32]),
  unbundle: &Unbundle,
  (forked, pending_record): (&mut Option<Forked>, &mut PendingRecord<'_>),
  (room, pinned): (&Admission, &mut crate::green_ready::Pinned),
) -> Option<Result<(Vec<WorkKey>, BuiltWorks), PushOutcome>> {
  // A-740: a shard stuck in a work's turn names it.
  let _doing = slates_rt::futures::doing("hg_push::works");
  let mut plan = Vec::new();
  let mut planning_room = *room;
  let planned = crate::state::with_state(|state| {
    // What the planning holds and frees, read at its four points (main's 57k of 2026-11-27 19:57: one planning borrow
    // freed 4,708,360,192 bytes into the frees held for the committed image, the arena's capacity and allocations
    // unchanged across it): a line a push.
    let before = planning_reading(state);
    let (planned, (lent, judged)) = vcs_store::lent_state(state, |state| {
      let lent = planning_reading(state);
      let planned = judged_over(
        state,
        repository,
        (principal, name),
        unbundle,
        forked.as_ref(),
        (&mut Works::Planning(&mut plan), &mut planning_room),
      );
      (planned, (lent, planning_reading(state)))
    });
    slates_machine::log_line!(
      "slates-server: partition {}: a push's planning ({} moves planned): before the lend {before}; lent {lent}; \
       judged {judged}; handed back {}",
      state.partition,
      plan.len(),
      planning_reading(state)
    );
    planned
  })
  .flatten()?;
  if let Err(outcome) = planned {
    return Some(Err(outcome));
  }
  // Each line the push moves that owes its push (P2: a line an earlier push made) is made through the door first, as a
  // command reaches any green, and held made until the push ends: its work is built on its content.
  let moved: BTreeSet<DbVolumeId> = plan.iter().map(|(green, ..)| *green).collect();
  if let Err(outcome) = made_for_moved(moved, pinned).await? {
    return Some(Err(outcome));
  }
  let mut built = BTreeMap::new();
  let mut named: Vec<NamedRevision> = Vec::new();
  for key in &plan {
    if built.contains_key(key) {
      continue;
    }
    match built_one(repository, name, (forked, pending_record), key, room).await? {
      Ok((increment, mut found)) => {
        named.append(&mut found);
        built.insert(*key, increment);
      }
      Err(outcome) => return Some(Err(outcome)),
    }
  }
  // Each once, in n log n: a push of a history's tree names thousands of files, a scan for each was quadratic.
  named.sort_unstable();
  named.dedup();
  Some(Ok((plan, (built, named))))
}

/// [`built_works`]'s lines: each line the push moves that owes its push (P2: a line an earlier push made) made through
/// the door, as a command reaches any green, and held made until the push ends. Refused not available for a line that
/// could not be made; none when the store went away.
async fn made_for_moved(
  moved: BTreeSet<DbVolumeId>,
  pinned: &mut crate::green_ready::Pinned,
) -> Option<Result<(), PushOutcome>> {
  for green in moved {
    if !crate::green_ready::made_for(green, pinned).await? {
      return Some(Err(PushOutcome::refused(&abort(NOT_AVAILABLE.to_vec()))));
    }
  }
  Some(Ok(()))
}

/// [`built_works`]'s work for one planned `key`: begun ([`begun_work`]) and built ([`work_built`]), with the revisions
/// its objects name. What refused it; none when the store went away.
async fn built_one(
  repository: RepositoryId,
  name: [u8; 32],
  (forked, pending_record): (&mut Option<Forked>, &mut PendingRecord<'_>),
  key: &WorkKey,
  room: &Admission,
) -> Option<Result<(Increment, Vec<NamedRevision>), PushOutcome>> {
  let (green, base_version, base, head) = *key;
  let moved = Move {
    name,
    base_version,
    base: base.as_ref(),
    head: &head,
  };
  let mut building = match begun_work(repository, (forked, pending_record), &moved, room).await? {
    Ok(building) => building,
    Err(outcome) => return Some(Err(outcome)),
  };
  let (increment, objects) = match work_built(
    repository,
    (forked, pending_record),
    green,
    &mut building,
    room,
  )
  .await?
  {
    Ok(built) => built,
    Err(outcome) => return Some(Err(outcome)),
  };
  let named = objects
    .into_iter()
    .filter_map(|object| {
      let node = Node::try_from(object.key.as_bytes()).ok()?;
      Some((object.identity, object.path.into_bytes(), node))
    })
    .collect();
  Some(Ok((increment, named)))
}

/// Settles any in-flight `PendingListLand` before reading a let-go changelog or manifest text from
/// `slates-store` for [`begun_work`].
async fn read_layout_log(
  repository: RepositoryId,
  (forked, pending_record): (&mut Option<Forked>, &mut PendingRecord<'_>),
  (log, node): (slates_hg::index::Log<'static>, Node),
) -> Option<Result<Vec<u8>, PushOutcome>> {
  if let Err(outcome) = settle_pending_if_any(pending_record, forked).await? {
    return Some(Err(outcome));
  }
  let read = match forked.as_ref() {
    Some(forked) => log_text_read(&mut ThisShard, (repository, forked), (log, node)).await,
    None => log_text_read(&mut ThisShard, (repository, Committed), (log, node)).await,
  };
  match read {
    Some(text) => {
      let _ = crate::state::with_state(|state| state.count(WORK_LOG_TEXTS_READ, 1));
      Some(Ok(text))
    }
    None => Some(Err(PushOutcome::refused(&abort(WORK_TEXT_UNREAD.to_vec())))),
  }
}

/// `moved`'s work begun ([`built_works`]): its base's and its head's trees laid out in a turn of their own
/// (`tree::begin_work`), a changeset or manifest the repository holds whose text was let go once landed read whole from
/// the node's changeset store and given to the layout in its object's place, and the trees laid out again (goal 93, C1
/// (1)), each text once, at most [`LAYOUT_TEXTS`]. What refused it; none when the store went away.
async fn begun_work(
  repository: RepositoryId,
  (forked, pending_record): (&mut Option<Forked>, &mut PendingRecord<'_>),
  moved: &Move<'_>,
  room: &Admission,
) -> Option<Result<tree::WorkBuild, PushOutcome>> {
  let verified = Verified::default();
  let mut given: Vec<(Node, Vec<u8>)> = Vec::new();
  loop {
    let mut layout_room = *room;
    let begun = crate::state::with_state(|state| {
      vcs_store::lent_state(state, |state| {
        let held = held_over(state, repository, forked.as_ref(), &given)?;
        let pace = slates_merge::pace::Pace::new(slates_rt::futures::now_ns);
        Some(tree::begin_work(
          moved,
          (&verified, &held),
          (room.left(), pace),
          &mut layout_room,
        ))
      })
    })
    .flatten()?;
    match begun {
      Ok(building) => {
        let touched = building.diff_entries_touched();
        let _ = crate::state::with_state(|state| state.count(TREE_DIFF_ENTRIES_TOUCHED, touched));
        return Some(Ok(building));
      }
      Err(tree::WorkRefused::Layout(tree::LayoutRefusal::NotAtHand { log, node }))
        if given.len() < LAYOUT_TEXTS && !given.iter().any(|(read, _)| *read == node) =>
      {
        match read_layout_log(repository, (forked, pending_record), (log, node)).await? {
          Ok(text) => given.push((node, text)),
          Err(outcome) => return Some(Err(outcome)),
        }
      }
      Err(refused) => {
        return Some(Err(PushOutcome::refused(&abort(work_refused_words(
          &refused,
        )))));
      }
    }
  }
}

/// The whole text of the changeset or manifest `node` a reader found not at hand (goal 93, C1 (1): let go once landed;
/// a work's layout, a made changeset's parent, a named file's resolution), read from the node's changeset store under
/// its log's path within the length its row records over the push's fork or the store's own index (`over`): given to the reader
/// in its object's place, so no delta chain is brought back link by link. None where the repository holds no such
/// revision or the store gave no text.
pub(crate) async fn log_text_read<L: ShardLender, O: IndexOver>(
  lender: &mut L,
  (repository, over): (RepositoryId, O),
  (log, node): (slates_hg::index::Log<'static>, Node),
) -> Option<Vec<u8>> {
  let path = match log {
    slates_hg::index::Log::Changelog => slates_hg::push::intake::CHANGELOG_PATH,
    _ => slates_hg::push::intake::MANIFEST_PATH,
  };
  let len = lender
    .lend(|state| log_held(state, (repository, over.forked()), log, &node))
    .flatten()?
    .len;
  let (_, _, text) = asked_text_on(lender, repository, (path.to_vec(), node), len)
    .await
    .ok()?;
  Some(text)
}

/// A-783 adaptive pacing environment for this shard: yields at the shard's quantum when another
/// task waits on the shard and extends up to the shard's ceiling when running alone (`S7b`).
fn shard_pace_env(state: &ShardState) -> slates_pace::Env {
  let quantum_ns = vcs_store::hg_import::quantum_of(state);
  slates_pace::Env {
    clock: slates_rt::futures::now_ns,
    waiting: slates_rt::futures::others_waiting,
    quantum_ns,
    ceiling_ns: slates_rt::futures::step_ceiling_ns().unwrap_or(quantum_ns),
    target_ppm: crate::git_push::target_ppm(slates_rt::futures::scheduler_overrun_ns(), quantum_ns),
  }
}

/// Settles any in-flight `PendingListLand` before [`waited_text_brought`] queries `slates-store`
/// so buffered segment rows are published in `store.rows`.
async fn bring_waited_text(
  repository: RepositoryId,
  (forked, pending_record): (&mut Option<Forked>, &mut PendingRecord<'_>),
  building: &mut tree::WorkBuild,
) -> Option<Result<(), PushOutcome>> {
  if let Err(outcome) = settle_pending_if_any(pending_record, forked).await? {
    return Some(Err(outcome));
  }
  if !waited_text_brought(repository, forked.as_ref(), building).await? {
    return Some(Err(PushOutcome::refused(&abort(WORK_TEXT_UNREAD.to_vec()))));
  }
  Some(Ok(()))
}

/// `building`'s work built ([`built_works`]): its builder advanced a turn at a time over `green` under A-783 adaptive
/// pacing, the push's revisions read through its fork, a file revision a turn waited for read from the node's
/// changeset store between turns ([`waited_text_brought`]). Its increment and the files it names by their stored objects
/// (A-887), or what refused it; none when the store went
/// away.
async fn work_built(
  repository: RepositoryId,
  (forked, pending_record): (&mut Option<Forked>, &mut PendingRecord<'_>),
  green: DbVolumeId,
  building: &mut tree::WorkBuild,
  room: &Admission,
) -> Option<Result<(Increment, Vec<slates_merge::push::NamedObject>), PushOutcome>> {
  let verified = Verified::default();
  loop {
    let advanced = crate::state::with_state(|state| {
      let began = slates_rt::futures::now_ns();
      let env = shard_pace_env(state);
      let slices = slates_merge::pace::Slices {
        copy_bytes: state.config.copy_slice_bytes_within(env.quantum_ns).max(1),
        hash_bytes: state
          .config
          .archive_slice_bytes_within(env.quantum_ns)
          .max(1),
      };
      building.pace().turn_from(began, (env, slices));
      state.count(WORK_TURNS, 1);
      vcs_store::lent_state(state, |state| {
        let engine = state.greens.get(&green)?;
        let held = held_over(state, repository, forked.as_ref(), &[])?;
        Some(building.advance(&engine, (&verified, &held)))
      })
    })
    .flatten()?;
    match advanced {
      None if building.ask_waited(room.left()) => {
        if let Err(outcome) =
          bring_waited_text(repository, (forked, pending_record), building).await?
        {
          return Some(Err(outcome));
        }
      }
      None => slates_rt::futures::yield_now().await,
      Some(Ok(work)) => {
        let _ = crate::state::with_state(|state| {
          state.count(WORKS_BUILT, 1);
          state.count(crate::repository::push::FILES_NAMED, work.reads.named);
        });
        return Some(Ok((work.increment, work.named)));
      }
      Some(Err(refused)) => {
        return Some(Err(PushOutcome::refused(&abort(work_refused_words(
          &refused,
        )))));
      }
    }
  }
}

/// The file revision a work's turn waited for, the repository's whose text is not at hand (A-767 C1: one an import let
/// go), read from the node's changeset store between turns and brought back into the content store: its window goes back
/// into the shard's chunk store, lent to the content store within the room its bytes take (`brought_back`'s
/// `within_budget`, which grows the arena first: never inside a `lent_state`). Whether it was brought back; none where
/// the store did not answer.
async fn waited_text_brought(
  repository: RepositoryId,
  forked: Option<&Forked>,
  building: &mut tree::WorkBuild,
) -> Option<bool> {
  if !vcs_store::hg_view::answer_store_wants(building, repository).await {
    return None;
  }
  let brought = crate::state::with_state(|state| {
    let ok = brought_back(state, repository, forked, building);
    if ok.is_some() {
      state.count(HG_PUSH_WORKBUILD_STORE_READS, 1);
    }
    ok
  })
  .flatten();
  Some(brought.is_some())
}

/// Why [`held_ahead_waiting`] could not hold a push's works in the content store before its landing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoldRefusal {
  /// The content store did not have room even after waiting for space to free.
  Capacity,
  /// A competing stage superseded or dropped the target green's placement while this push held ahead
  /// (`ContentRefusal::StaleStage` or `ContentRefusal::Unstaged`).
  Raced,
  /// A non-race integrity or extent-bounds fault (`Malformed`, `Incomplete`, `IdentityMismatch`,
  /// `Unreferenced`, or an out-of-range extent).
  Corrupt,
}

/// The bundle2 refusal for [`HoldRefusal`]: stock 7.2's `error:pushraced` only when another placement raced the
/// stage, `error:abort` with [`UNHELD`] on capacity exhaustion, and a non-retryable `error:abort` with
/// [`HOLD_CORRUPT`] on integrity faults.
fn hold_refused_outcome(refusal: HoldRefusal) -> PushOutcome {
  match refusal {
    HoldRefusal::Capacity => PushOutcome::refused(&abort(UNHELD.to_vec())),
    HoldRefusal::Raced => PushOutcome::refused(&Refused::PushRaced {
      message: RACED.to_vec(),
    }),
    HoldRefusal::Corrupt => PushOutcome::refused(&abort(HOLD_CORRUPT.to_vec())),
  }
}

/// [`held_ahead`], waiting for room where the content store cannot hold the increments for now (the content store giving
/// windows back, or others releasing theirs; main 01a20182's order of 2026-11-22 03:35): what the earlier works held is
/// given back, the wait shared with git's sees the room grow past what the store could hold, and the increments are held
/// again. `Err(HoldRefusal::Raced)` where a competing stage invalidated the hold (`AheadRefusal::Raced`),
/// `Err(HoldRefusal::Corrupt)` on a non-race integrity fault (`AheadRefusal::Corrupt`), and `Err(HoldRefusal::Capacity)`
/// where the room wait gives up; none where the shard's state is gone.
async fn held_ahead_waiting(
  repository: RepositoryId,
  built: &BTreeMap<WorkKey, Increment>,
) -> Option<Result<Vec<crate::held_ahead::HeldAhead>, HoldRefusal>> {
  loop {
    match held_ahead(built).await? {
      Ok(ahead) => return Some(Ok(ahead)),
      Err(crate::held_ahead::AheadRefusal::NoCapacity { available }) => {
        let _ = crate::state::with_state(|state| state.count(HELD_AHEAD_ROOM_WAITS, 1));
        // What the store could hold when it refused is what the wait must see the room grow past.
        if room_after_wait(repository, available, None).await?.is_err() {
          return Some(Err(HoldRefusal::Capacity));
        }
      }
      Err(crate::held_ahead::AheadRefusal::Raced) => {
        return Some(Err(HoldRefusal::Raced));
      }
      Err(crate::held_ahead::AheadRefusal::Corrupt) => {
        return Some(Err(HoldRefusal::Corrupt));
      }
    }
  }
}

/// Each of `built`'s works that moves its green from the head it is at, its increment held in the content store a unit a
/// turn before the landing (`crate::held_ahead`): the turn runs units for half the shard's quantum, then yields. A work
/// for a new green, or from a version that is no longer its green's head, is left to the landing's step, which holds it
/// whole. None where the shard's state is gone; refused typed where the content store refuses a hold, whose hold leaves
/// nothing, and what the earlier works held is given back.
async fn held_ahead(
  built: &BTreeMap<WorkKey, Increment>,
) -> Option<Result<Vec<crate::held_ahead::HeldAhead>, crate::held_ahead::AheadRefusal>> {
  let _doing = slates_rt::futures::doing("hg_push::held_ahead");
  #[cfg(test)]
  if TEST_HOLD_REFUSED.with(|refused| refused.replace(false)) {
    return Some(Err(crate::held_ahead::AheadRefusal::NoCapacity {
      available: 0,
    }));
  }
  let mut ahead = Vec::new();
  let mut costs = vcs_store::TurnCosts::ZERO;
  for (&(green, base_version, ..), work) in built {
    let begun = crate::state::with_state(|state| {
      let head = state.greens.get(&green).map(|engine| engine.head());
      (head == Some(base_version))
        .then(|| crate::held_ahead::AheadHold::new(green, base_version.saturating_add(1), work))
    })?;
    let Some(mut hold) = begun else {
      continue;
    };
    loop {
      let turned = crate::state::with_state(|state| {
        let quantum = vcs_store::hg_import::quantum_of(state);
        let mut paced = vcs_store::paced_turn(quantum, slates_rt::futures::now_ns());
        let outcome = loop {
          if !paced.more(vcs_store::ANSWER_STEP, &mut costs) {
            break Ok(crate::held_ahead::Ahead::More);
          }
          match hold.unit(state) {
            Ok(crate::held_ahead::Ahead::More) => {}
            other => break other,
          }
        };
        paced.close(slates_rt::futures::now_ns(), &mut costs);
        outcome
      })?;
      match turned {
        Ok(crate::held_ahead::Ahead::More) => slates_rt::futures::yield_now().await,
        Ok(crate::held_ahead::Ahead::Held(held)) => {
          ahead.push(held);
          break;
        }
        Err(refusal) => {
          let _ = crate::state::with_state(|state| crate::held_ahead::give_back(state, &ahead));
          return Some(Err(refusal));
        }
      }
    }
  }
  Some(Ok(ahead))
}

/// Format: slates' words for a push whose work waited for a file revision the repository holds that its changeset store
/// could not give back (A-767 C1): nothing of the push is kept, and the client may push again.
const WORK_TEXT_UNREAD: &[u8] =
  b"push refused: a file revision the repository holds could not be read from its changeset store; push again";

/// Counter: a file revision's text a push's work read back from the node's changeset store, its text not at hand (A-767
/// C1: an import let it go). Format: a counter name in the status report.
pub(crate) const WORK_TEXTS_READ: &str = "vcs.hg.push_work_texts_read";

/// The text `building` was given for the file revision it waited for, brought back into repository `id`'s content
/// store by the identities the push's index (its fork's, else the store's) names: none where nothing was given or the
/// store refused it (its budget, bytes not the revision's own). Called outside any `lent_state`, since its
/// [`vcs_store::within_budget`] grows the arena before it lends the chunks (refused `OutOfReach` inside one).
fn brought_back(
  state: &mut ShardState,
  id: RepositoryId,
  forked: Option<&Forked>,
  building: &mut tree::WorkBuild,
) -> Option<()> {
  let given = building.take_given()?;
  text_brought_back(state, (id, forked), given)
}

/// The text `given` for a file revision (its path, node and text), brought back into repository `id`'s content store
/// by the identities the index names (`forked`'s, else the store's): [`brought_back`]'s, and a new line's owed build's
/// at its materialization (`crate::green_ready`). None where the store refused it. Called outside any `lent_state`.
pub(crate) fn text_brought_back(
  state: &mut ShardState,
  (id, forked): (RepositoryId, Option<&Forked>),
  (path, node, text): (Vec<u8>, Node, Vec<u8>),
) -> Option<()> {
  // Brought back within the room its bytes take, lent to the content store for the step.
  let lend = u64::try_from(text.len()).unwrap_or(u64::MAX);
  vcs_store::within_budget(state, lend, |stores| {
    let (content, store) = stores.mercurial(id)?;
    let index = forked.map_or(&store.index, |forked| &forked.fork);
    slates_hg::push::held::bring_back_file((index, content), (&path, &node), &text).ok()
  })?;
  state.count(WORK_TEXTS_READ, 1);
  Some(())
}

/// Counter: a batch of a line's let-go texts that asked every let-go revision its trees name
/// (`slates_hg::push::tree::BatchStop::Drained`; goal 93, main 01a20182's order of 2026-11-28 07:21: which bound held
/// the real push's batches to one text). Format: a counter name in the status report.
pub(crate) const TEXT_BATCH_DRAINED: &str = "vcs.hg.text_batch_drained";
/// Counter: a batch the step's bytes stopped (`BatchStop::Step`). Format: a counter name.
pub(crate) const TEXT_BATCH_STEP: &str = "vcs.hg.text_batch_step";
/// Counter: a batch the room stopped, the lesser bound (`BatchStop::Room`). Format: a counter name.
pub(crate) const TEXT_BATCH_ROOM: &str = "vcs.hg.text_batch_room";
/// Counter: the bytes each batch was held to, summed (over the batches, its mean). Format: a counter name.
pub(crate) const TEXT_BATCH_BOUND_BYTES: &str = "vcs.hg.text_batch_bound_bytes";
/// Counted most: the let-go revisions a batch left unasked. Format: a counter name.
pub(crate) const TEXT_BATCH_LEFT_MOST: &str = "vcs.hg.text_batch_left_most";
/// Counter: a batch of more than one text whose texts' bytes, the waited revision's counted, passed its bound: expected
/// none. Format: a counter name.
pub(crate) const TEXT_BATCH_PAST_BOUND: &str = "vcs.hg.text_batch_past_bound";
/// Counter: a revision a batch asked whose bytes were at hand already, asked again: expected none. Format: a counter
/// name.
pub(crate) const TEXT_BATCH_HELD_ASKED: &str = "vcs.hg.text_batch_held_asked";

/// Counts a batch of a line's let-go texts as `batched` tells it ([`TEXT_BATCH_DRAINED`] and its kin): an owner's owed
/// build's and a holder's replica build's alike.
pub(crate) fn batch_noted(state: &mut ShardState, batched: slates_hg::push::tree::Batched) {
  let stop = match batched.stop {
    slates_hg::push::tree::BatchStop::Drained => TEXT_BATCH_DRAINED,
    slates_hg::push::tree::BatchStop::Step => TEXT_BATCH_STEP,
    slates_hg::push::tree::BatchStop::Room => TEXT_BATCH_ROOM,
  };
  state.count(stop, 1);
  state.count(TEXT_BATCH_BOUND_BYTES, batched.bound);
  state.count_max(TEXT_BATCH_LEFT_MOST, batched.left);
  if batched.asked > 1 && batched.bytes > batched.bound {
    state.count(TEXT_BATCH_PAST_BOUND, 1);
  }
  state.count(TEXT_BATCH_HELD_ASKED, batched.held);
}

/// `ask`'s texts, `answered` by the node's changeset store, brought back into repository `repository`'s content store
/// ([`text_brought_back`]): how many; none where the store answered no text, or one would not come back. The one
/// bring-back of a batch of a line's let-go texts (`slates_hg::push::held::FilesAsk`; goal 93, main 01a20182's rulings
/// of 2026-11-28 03:47 and 04:44), an owner's owed build's and a holder's replica build's alike.
pub(crate) fn files_brought_back(
  state: &mut ShardState,
  repository: RepositoryId,
  (ask, answered): (slates_hg::push::held::FilesAsk, bool),
) -> Option<u64> {
  let given = answered
    .then(|| ask.taken())
    .filter(|given| !given.is_empty())?;
  let mut brought = 0_u64;
  for text in given {
    text_brought_back(state, (repository, None), text)?;
    brought = brought.saturating_add(1);
  }
  Some(brought)
}

/// Counter: a file revision's text brought back whole from the node's changeset store by its (path, node), its windows
/// let go once its segment landed (goal 93 item 2b(b): a home reading a landed revision). Format: a counter name in the
/// status report.
pub(crate) const LANDED_TEXTS_BROUGHT_BACK: &str = "vcs.hg.landed_texts_brought_back";

/// Derived: the most texts a work's layout reads from the node's changeset store before it lays both trees out
/// (goal 93, C1 (1)): it lays out two trees, the move's base and its head, each from a changeset and its manifest, and
/// each text read is given to it when it lays out again.
const LAYOUT_TEXTS: usize = 4;

/// Counter: a changeset's or a manifest's text a push's work read from the node's changeset store, its windows let go
/// once landed (goal 93, C1 (1)), before its trees were laid out: what main's P5 measures as a push's asks, the parent's
/// manifest read back named apart from [`LANDED_LOG_TEXTS_BROUGHT_BACK`]'s homes. Format: a counter name in the status
/// report.
pub(crate) const WORK_LOG_TEXTS_READ: &str = "vcs.hg.push_work_log_texts_read";

/// Counter: manifest entries decoded/emitted by `tree::begin_work` across pushed works
/// (non-vacuity counter proving `O(Delta)` manifest diff runs instead of full-manifest layout).
/// Format: a counter name in the status report.
pub(crate) const TREE_DIFF_ENTRIES_TOUCHED: &str = "vcs.hg.push_tree_diff_entries_touched";

/// Counter: a landed revision's bring-back refused, the repository holding no such revision on the shard
/// ([`BringBackRefused::NotHeld`]). Format: a counter name in the status report.
pub(crate) const BRING_BACK_NOT_HELD: &str = "vcs.hg.landed_bring_back_not_held";
/// Counter: a landed revision's bring-back refused, the node's changeset store not answering the ask for its text
/// ([`BringBackRefused::StoreUnanswered`]). Format: a counter name in the status report.
pub(crate) const BRING_BACK_STORE_UNANSWERED: &str = "vcs.hg.landed_bring_back_store_unanswered";
/// Counter: a landed revision's bring-back refused, the store keeping no such revision or giving no text
/// ([`BringBackRefused::NoText`]). Format: a counter name in the status report.
pub(crate) const BRING_BACK_NO_TEXT: &str = "vcs.hg.landed_bring_back_no_text";
/// Counter: a landed revision's bring-back refused by the content store ([`BringBackRefused::Content`]). Format: a
/// counter name in the status report.
pub(crate) const BRING_BACK_CONTENT_REFUSED: &str = "vcs.hg.landed_bring_back_content_refused";
/// Counter: a landed revision put back, yet not held whole after ([`BringBackRefused::NotWhole`]). Format: a counter
/// name in the status report.
pub(crate) const BRING_BACK_NOT_WHOLE: &str = "vcs.hg.landed_bring_back_not_whole";

/// Why [`bring_back`] did not bring a landed revision's windows back whole (goal 93 item 2b(b)): each kind counted where
/// it is refused ([`BringBackRefused::counter`]) and handed to the home's read that asked
/// (`vcs_store::homes::LandedRefused::Revision`), never a bare false (§2 item 9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BringBackRefused {
  /// The repository holds no such revision on this shard.
  NotHeld,
  /// The node's changeset store did not answer the ask for its text: its owner busy, gone or refusing
  /// ([`hg_view::answer_store_wants`]).
  StoreUnanswered,
  /// The store answered, but kept no such revision or gave no text for it.
  NoText,
  /// The content store refused the text: its room, or bytes not the revision's own.
  Content(slates_vcs::ContentRefused),
  /// Put back, yet its object not held whole after.
  NotWhole,
}

impl BringBackRefused {
  /// This kind's counter in the status report.
  pub(crate) const fn counter(self) -> &'static str {
    match self {
      BringBackRefused::NotHeld => BRING_BACK_NOT_HELD,
      BringBackRefused::StoreUnanswered => BRING_BACK_STORE_UNANSWERED,
      BringBackRefused::NoText => BRING_BACK_NO_TEXT,
      BringBackRefused::Content(_) => BRING_BACK_CONTENT_REFUSED,
      BringBackRefused::NotWhole => BRING_BACK_NOT_WHOLE,
    }
  }
}

/// Brings back the windows of the revision `node` that repository `repository` holds under `path` (goal 93 item 2b(b);
/// w-shared's seam 1, main's ruling of 2026-11-22 18:43): a file's, or the changelog's or manifest log's by the path
/// their kept texts are named with (`bring_back_log`). Where any window was let go once its segment landed
/// ([`hg_run::let_go_windows`](super::hg_run::let_go_windows)), its whole text is read from the node's changeset store
/// off the shard's step ([`hg_view::answer_store_wants`]), then put back by the identities the repository's index
/// names, within the room its bytes take ([`file_put_back`]). Ok where it is held whole after (brought back, or never
/// let go); otherwise the refusal, counted by its kind. The shard's state is this thread's, lent a step at a time
/// ([`bring_back_on`] over `ThisShard`).
pub(crate) async fn bring_back(
  repository: RepositoryId,
  revision: (Vec<u8>, Node),
) -> Result<(), BringBackRefused> {
  bring_back_on(&mut ThisShard, repository, revision).await
}

/// [`bring_back`] over the shard's state as `lender` lends it a step at a time: this thread's (`ThisShard`), or one a
/// caller holds already (`vcs_store::HeldShard`, a recovery's).
pub(crate) async fn bring_back_on<L: ShardLender>(
  lender: &mut L,
  repository: RepositoryId,
  (path, node): (Vec<u8>, Node),
) -> Result<(), BringBackRefused> {
  let brought = match whole_log(&path) {
    Some(log) => bring_back_log_on(lender, repository, Committed, (log, path), node).await,
    None => bring_back_file_on(lender, repository, Committed, (path, node)).await,
  };
  if let Err(refused) = brought {
    lender.lend(|state| state.count(refused.counter(), 1));
  }
  brought
}

/// Which index a bring-back finds a revision's names in (A-887): the repository's own ([`Committed`]), or a push's fork
/// before its entry commits (`&Forked`). A type, not an `Option<&Forked>`, so the bring-back a read parks on, which
/// never has a fork, holds nothing across its waits that cannot move between threads (a fork's index keeps cells).
pub(crate) trait IndexOver: Copy {
  /// The fork, if any.
  fn forked(&self) -> Option<&Forked>;
}

/// The repository's own index ([`IndexOver`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Committed;

impl IndexOver for Committed {
  fn forked(&self) -> Option<&Forked> {
    None
  }
}

impl IndexOver for &Forked {
  fn forked(&self) -> Option<&Forked> {
    Some(self)
  }
}

/// [`bring_back_on`] for a file's revision, its refusal not yet counted: by the revision the repository's index holds,
/// or, for a push not yet landed, its fork's (A-887: a push's texts leave once their segment is durable, before its
/// entry).
async fn bring_back_file_on<L: ShardLender, O: IndexOver>(
  lender: &mut L,
  repository: RepositoryId,
  over: O,
  (path, node): (Vec<u8>, Node),
) -> Result<(), BringBackRefused> {
  let (len, whole) = lender
    .lend(|state| held_whole(state, (repository, over.forked()), (&path, &node)))
    .flatten()
    .ok_or(BringBackRefused::NotHeld)?;
  if whole {
    return Ok(());
  }
  let (path, node, text) = asked_text_on(lender, repository, (path, node), len).await?;
  lender
    .lend(|state| file_put_back(state, (repository, over.forked()), (&path, &node), &text))
    .unwrap_or(Err(BringBackRefused::NotHeld))
}

/// Puts the text `text` of `path`'s revision `node` back into repository `repository`'s content store by the identities
/// its index names, within the room its bytes take, counted once held whole. [`vcs_store::within_budget`] grows the
/// shard's arena from its pool before it lends the chunks, so it runs outside any `lent_state`: inside one the room
/// is out of reach (`ContentRefused::OutOfReach`). Before 2026-11-23 it ran inside one, with only the arena's slack, and
/// once a publication had given the idle extents back the 49th of 120 bring-backs was refused `OverBudget` (w-tsan).
fn file_put_back(
  state: &mut ShardState,
  (repository, forked): (RepositoryId, Option<&Forked>),
  (path, node): (&[u8], &Node),
  text: &[u8],
) -> Result<(), BringBackRefused> {
  let lend = u64::try_from(text.len()).unwrap_or(u64::MAX);
  let (_, whole) = vcs_store::within_budget(state, lend, |stores| {
    let (content, store) = stores
      .mercurial(repository)
      .ok_or(BringBackRefused::NotHeld)?;
    let index = forked.map_or(&store.index, |forked| &forked.fork);
    slates_hg::push::held::bring_back_file((index, content), (path, node), text)
      .map_err(BringBackRefused::Content)?;
    slates_hg::push::held::file_text_held((index, content), (path, node))
      .ok_or(BringBackRefused::NotHeld)
  })?;
  if !whole {
    return Err(BringBackRefused::NotWhole);
  }
  state.count(LANDED_TEXTS_BROUGHT_BACK, 1);
  Ok(())
}

/// Counter: a changelog's or a manifest's revision brought back whole from the node's changeset store by its node, its
/// windows let go once landed (goal 93, C1 (1): those logs' texts off the content store), apart from file texts
/// ([`LANDED_TEXTS_BROUGHT_BACK`]). Format: a counter name in the status report.
pub(crate) const LANDED_LOG_TEXTS_BROUGHT_BACK: &str = "vcs.hg.landed_log_texts_brought_back";

/// The changelog or the manifest log, by the path its kept texts are named with in the changeset store
/// ([`slates_hg::push::intake::CHANGELOG_PATH`], [`slates_hg::push::intake::MANIFEST_PATH`]); none for a file's path.
fn whole_log(path: &[u8]) -> Option<slates_hg::index::Log<'static>> {
  if path == slates_hg::push::intake::CHANGELOG_PATH {
    Some(slates_hg::index::Log::Changelog)
  } else if path == slates_hg::push::intake::MANIFEST_PATH {
    Some(slates_hg::index::Log::Manifest)
  } else {
    None
  }
}

/// [`bring_back_on`] for the changelog's or the manifest log's revision `node` (goal 93, C1 (1)): where its object was
/// let go, its text read from the node's changeset store under `path`, and for a manifest kept as a delta the text of
/// the revision it is against too, the delta made again from the two and put back only as the very delta its row names
/// ([`slates_hg::push::held::bring_back_log`]). Ok where its object is held whole after; its refusal not yet counted.
pub(crate) async fn bring_back_log_on<L: ShardLender, O: IndexOver>(
  lender: &mut L,
  repository: RepositoryId,
  over: O,
  (log, path): (slates_hg::index::Log<'static>, Vec<u8>),
  node: Node,
) -> Result<(), BringBackRefused> {
  let held = lender
    .lend(|state| log_held(state, (repository, over.forked()), log, &node))
    .flatten()
    .ok_or(BringBackRefused::NotHeld)?;
  if held.whole {
    return Ok(());
  }
  let (path, _, text) = asked_text_on(lender, repository, (path, node), held.len).await?;
  let against = match held.against {
    Some(against) => {
      let len = lender
        .lend(|state| log_held(state, (repository, over.forked()), log, &against))
        .flatten()
        .ok_or(BringBackRefused::NotHeld)?
        .len;
      let (_, _, text) = asked_text_on(lender, repository, (path, against), len).await?;
      Some(text)
    }
    None => None,
  };
  lender
    .lend(|state| {
      log_put_back(
        state,
        (repository, over.forked(), log, &node),
        (&text, against.as_deref()),
      )
    })
    .unwrap_or(Err(BringBackRefused::NotHeld))
}

/// Puts the changelog's or the manifest log's revision `node` back into repository `repository`'s content store from its
/// `text` (and for a delta the text it is `against`), within the room its bytes take, counted once held whole: outside
/// any `lent_state`, as [`file_put_back`] puts a file's.
fn log_put_back(
  state: &mut ShardState,
  (repository, forked, log, node): (
    RepositoryId,
    Option<&Forked>,
    slates_hg::index::Log<'static>,
    &Node,
  ),
  (text, against): (&[u8], Option<&[u8]>),
) -> Result<(), BringBackRefused> {
  let lend = u64::try_from(text.len()).unwrap_or(u64::MAX);
  let held = vcs_store::within_budget(state, lend, |stores| {
    let (content, store) = stores
      .mercurial(repository)
      .ok_or(BringBackRefused::NotHeld)?;
    let index = forked.map_or(&store.index, |forked| &forked.fork);
    slates_hg::push::held::bring_back_log((index, content), log, node, (text, against))
      .map_err(BringBackRefused::Content)?;
    slates_hg::push::held::log_text_held((index, content), log, node)
      .ok_or(BringBackRefused::NotHeld)
  })?;
  if !held.whole {
    return Err(BringBackRefused::NotWhole);
  }
  state.count(LANDED_LOG_TEXTS_BROUGHT_BACK, 1);
  Ok(())
}

/// A manifest endpoint whose delta chain hits a let-go revision on `vcs_disk` (goal 93 C1 (1)):
/// the first away ancestor `(away, away_len)` to fetch from the changeset store, plus any resident
/// deltas above it (oldest first) to apply in memory to reconstruct `target`.
pub(crate) struct NeededManifest {
  /// The target manifest node needed by `tree::begin_work` / `hg_made`.
  pub(crate) target: Node,
  /// The first let-go ancestor in the delta chain (equals `target` if `target` itself is away).
  pub(crate) away: Node,
  /// Full-text length of `away`.
  pub(crate) away_len: u64,
  /// Resident deltas above `away`, oldest first (empty when `away == target`).
  pub(crate) deltas: Vec<Vec<u8>>,
}

/// Applies `needed.deltas` on top of `away_text` (oldest first) to reconstruct `needed.target`.
pub(crate) fn apply_needed_manifest(mut text: Vec<u8>, deltas: &[Vec<u8>]) -> Option<Vec<u8>> {
  for delta in deltas {
    let mut room = slates_hg::Admission::new(u64::MAX);
    text = slates_hg::delta::apply(&text, delta, &mut room).ok()?;
  }
  Some(text)
}

/// Which changesets among `endpoints` and their manifests lack resident full texts in `index`
/// (goal 93 C1 (1): let go to the changeset store), returning `(missing_changesets, needed_manifests)`.
pub(crate) fn missing_endpoint_logs(
  index: &HgIndex,
  content: &slates_vcs::ContentStore,
  endpoints: &[Option<Node>],
) -> (Vec<(Node, u64)>, Vec<NeededManifest>) {
  let mut missing_cs = Vec::new();
  let mut missing_mf: Vec<NeededManifest> = Vec::new();
  for node in endpoints.iter().flatten().copied() {
    if node == slates_hg::NULL_NODE {
      continue;
    }
    let Some(cs_rev) = index.rev(content, slates_hg::index::Log::Changelog, &node) else {
      continue;
    };
    let Some(cs_row) = index.changeset(content, cs_rev) else {
      continue;
    };
    if !content.holds_whole(&cs_row.text) && !missing_cs.iter().any(|(seen, _)| *seen == node) {
      missing_cs.push((node, cs_row.len));
    }
    if cs_row.manifest != slates_hg::NULL_NODE
      && !missing_mf.iter().any(|seen| seen.target == cs_row.manifest)
      && let Some(needed) = needed_manifest_chain(index, content, cs_row.manifest)
    {
      missing_mf.push(needed);
    }
  }
  (missing_cs, missing_mf)
}

/// Walks `target`'s manifest delta chain in `index`: returns `None` when every link is resident in
/// `content`, or `Some(NeededManifest)` naming the first let-go ancestor plus any resident deltas
/// sitting above it (handles both already-landed let-go manifests and fresh unlanded resident
/// deltas sitting on top of a let-go base).
fn needed_manifest_chain(
  index: &HgIndex,
  content: &slates_vcs::ContentStore,
  target: Node,
) -> Option<NeededManifest> {
  let mut rev = index.rev(content, slates_hg::index::Log::Manifest, &target)?;
  let mut deltas = Vec::new();
  loop {
    let row = index.revision(content, slates_hg::index::Log::Manifest, rev)?;
    if row.base != slates_hg::index::NONE && row.stored == 0 {
      rev = row.base;
      continue;
    }
    if row.base == slates_hg::index::NONE && row.len == 0 {
      return None;
    }
    if !content.holds_whole(&row.bytes) {
      deltas.reverse();
      return Some(NeededManifest {
        target,
        away: row.node,
        away_len: row.len,
        deltas,
      });
    }
    if row.base == slates_hg::index::NONE {
      return None;
    }
    let delta = content.object_bytes(&row.bytes, row.stored)?;
    deltas.push(delta);
    rev = row.base;
  }
}

/// Fetched let-go endpoint changeset and manifest texts overlaid onto an `IndexHeld` during
/// `tree::begin_work` or `hg_made::made_of` without mutating `ContentStore`.
#[derive(Default)]
pub(crate) struct EndpointOverlay {
  /// Reconstructed or fetched changeset texts by node.
  pub(crate) changesets: BTreeMap<Node, Vec<u8>>,
  /// Reconstructed or fetched manifest texts by node.
  pub(crate) manifests: BTreeMap<Node, Vec<u8>>,
}

/// Fetches any missing endpoint changeset and manifest texts from the node's changeset store
/// (applying resident manifest deltas on top of the fetched away ancestor).
pub(crate) async fn fetch_missing_endpoints(
  repository: RepositoryId,
  (missing_cs, missing_mf): (Vec<(Node, u64)>, Vec<NeededManifest>),
) -> Result<EndpointOverlay, ()> {
  let mut overlay = EndpointOverlay::default();
  for (node, len) in missing_cs {
    let (_, _, text) = asked_text_on(
      &mut ThisShard,
      repository,
      (slates_hg::push::intake::CHANGELOG_PATH.to_vec(), node),
      len,
    )
    .await
    .map_err(|_| ())?;
    overlay.changesets.insert(node, text);
  }
  for needed in missing_mf {
    let (_, _, away_text) = asked_text_on(
      &mut ThisShard,
      repository,
      (slates_hg::push::intake::MANIFEST_PATH.to_vec(), needed.away),
      needed.away_len,
    )
    .await
    .map_err(|_| ())?;
    let text = apply_needed_manifest(away_text, &needed.deltas).ok_or(())?;
    overlay.manifests.insert(needed.target, text);
  }
  Ok(overlay)
}

/// The whole text of the revision `node` kept under `path`, at most `most` bytes, read from the node's changeset store
/// off the shard's step ([`hg_view::answer_store_wants_on`], over the state `lender` lends), with the path and node it
/// was asked by: refused where the store did not answer, or kept no such revision or gave no text.
async fn asked_text_on<L: ShardLender>(
  lender: &mut L,
  repository: RepositoryId,
  (path, node): (Vec<u8>, Node),
  most: u64,
) -> Result<(Vec<u8>, Node, Vec<u8>), BringBackRefused> {
  let mut ask = slates_hg::push::held::TextAsk::new(path, node, most);
  if !hg_view::answer_store_wants_on(lender, &mut ask, repository).await {
    return Err(BringBackRefused::StoreUnanswered);
  }
  ask.taken().ok_or(BringBackRefused::NoText)
}

/// [`slates_hg::push::held::log_text_held`] in repository `id`, read with the shard's chunks lent.
fn log_held(
  state: &mut ShardState,
  (id, forked): (RepositoryId, Option<&Forked>),
  log: slates_hg::index::Log<'static>,
  node: &Node,
) -> Option<slates_hg::push::held::LogTextHeld> {
  vcs_store::lent_state(state, |state| {
    vcs_store::within_budget(state, 0, |stores| {
      let (content, store) = stores.mercurial(id)?;
      let index = forked.map_or(&store.index, |forked| &forked.fork);
      slates_hg::push::held::log_text_held((index, content), log, node)
    })
  })
}

/// The length of the text of `path`'s revision `node` repository `id` holds (in `forked`'s fork, for a push not yet
/// landed), and whether its windows are held whole ([`slates_hg::push::held::file_text_held`]), read with the shard's
/// chunks lent; none where it holds no such revision.
fn held_whole(
  state: &mut ShardState,
  (id, forked): (RepositoryId, Option<&Forked>),
  (path, node): (&[u8], &Node),
) -> Option<(u64, bool)> {
  vcs_store::lent_state(state, |state| {
    vcs_store::within_budget(state, 0, |stores| {
      let (content, store) = stores.mercurial(id)?;
      let index = forked.map_or(&store.index, |forked| &forked.fork);
      slates_hg::push::held::file_text_held((index, content), (path, node))
    })
  })
}

/// The trees a new line's owed push reads, laid out for its materialization (P2 for Mercurial, main's ruling (A) of
/// 2026-11-26; `crate::green_ready`): its base's changeset and its head's, as the push names them
/// (`slates_hg::push::tree::changeset_tree`), a turn each over the repository's committed index, within its room now. A
/// changeset's or manifest's text let go once landed is read whole from the node's changeset store and given in its
/// object's place, then the layout made again, as a push's work's layout reads one ([`begun_work`]), each text once, at
/// most [`LAYOUT_TEXTS`]. The layout, or slates' words for why not; none when the shard's state went away.
pub(crate) async fn owed_layout(
  repository: RepositoryId,
  owed: &slates_merge::push::DeferredPush,
) -> Option<Result<tree::Layout, Vec<u8>>> {
  let push = owed.push();
  let changesets: Vec<Node> = [push.base_tree, Some(push.tree)]
    .into_iter()
    .flatten()
    .filter_map(|key| Node::try_from(key.as_bytes()).ok())
    .collect();
  let verified = Verified::default();
  let mut layout = tree::Layout::default();
  let mut given: Vec<(Node, Vec<u8>)> = Vec::new();
  for changeset in &changesets {
    loop {
      let laid = crate::state::with_state(|state| {
        let mut room = Admission::new(crate::vcs_share::room(state, repository).bytes);
        let held = held_over(state, repository, None, &given)?;
        Some(layout.lay_out_owed(changeset, (&verified, &held), &mut room))
      })
      .flatten()?;
      match laid {
        Ok(()) => break,
        Err(tree::LayoutRefusal::NotAtHand { log, node })
          if given.len() < LAYOUT_TEXTS && !given.iter().any(|(read, _)| *read == node) =>
        {
          match log_text_read(&mut ThisShard, (repository, Committed), (log, node)).await {
            Some(text) => {
              let _ = crate::state::with_state(|state| state.count(OWED_LOG_TEXTS_READ, 1));
              given.push((node, text));
            }
            None => return Some(Err(WORK_TEXT_UNREAD.to_vec())),
          }
        }
        Err(refused) => return Some(Err(refused_message(&layout_refused_words(&refused)))),
      }
    }
    slates_rt::futures::yield_now().await;
  }
  Some(Ok(layout))
}

/// Counter: a changeset's or a manifest's text a new line's owed build read from the node's changeset store, let go once
/// landed, before its trees were laid out at its materialization ([`owed_layout`]). Format: a counter name in the status
/// report.
pub(crate) const OWED_LOG_TEXTS_READ: &str = "vcs.hg.owed_log_texts_read";

/// `layout`, a new line's owed push's trees ([`owed_layout`]), over repository `id`'s committed index and content store,
/// handed to `read` as the objects its owed build reads this turn: the Mercurial half of
/// `vcs_store::with_owed_push_objects`. Whether the repository's store is held here.
pub(crate) fn lend_owed(
  state: &ShardState,
  id: RepositoryId,
  layout: &mut tree::Layout,
  read: &mut dyn FnMut(&dyn slates_merge::push::PushObjects),
) -> bool {
  let Some(held) = held_over(state, id, None, &[]) else {
    return false;
  };
  layout.lend((&Verified::default(), &held), read);
  true
}

/// What repository `id` holds as a push's works read it: through the push's fork where it has one, else the store's
/// own index, the changesets' and manifests' texts `given` by node read in their let-go objects' place; none where the
/// store is not held here.
fn held_over<'s>(
  state: &'s ShardState,
  id: RepositoryId,
  forked: Option<&'s Forked>,
  given: &'s [(Node, Vec<u8>)],
) -> Option<IndexHeld<'s>> {
  let (content, store) = state.vcs_stores.mercurial_ref(id)?;
  let index = forked.map_or(&store.index, |forked| &forked.fork);
  Some(IndexHeld::with_given(index, content, given))
}

/// Launches [`hg_run::start_list_landed`] for a push that kept revisions so `slates-store` runs
/// its single `SLSF` sync barrier and buffered-segment row drain concurrently with shard-0
/// worktree building. Returns `Ok(None)` when no revisions were kept or the record is already set.
async fn start_recorded(
  repository: RepositoryId,
  forked: &Forked,
  run: &mut super::hg_run::Run,
) -> Option<Result<Option<super::hg_run::PendingListLand>, PushOutcome>> {
  if forked.record.is_some() || forked.intaken.logs.is_empty() {
    return Some(Ok(None));
  }
  match super::hg_run::start_list_landed(run, repository).await? {
    Ok(pending) => Some(Ok(Some(pending))),
    Err(unlanded) => crate::state::with_state(|state| {
      state.count(PUSH_UNLANDED, 1);
      let words = match unlanded {
        super::hg_run::ListUnlanded::Unhomed(refused) => unhomed_words(&refused),
        _ => UNLANDED,
      };
      Err(PushOutcome::refused(&abort(words.to_vec())))
    }),
  }
}

/// Awaits `pending` ([`hg_run::finish_list_landed`]) and writes `forked.record` (record v12) once
/// every segment and the segment list are durable on disk and at every region home.
async fn finish_recorded(
  forked: &mut Forked,
  run: &mut super::hg_run::Run,
  pending: super::hg_run::PendingListLand,
) -> Option<Result<(), PushOutcome>> {
  let listed = super::hg_run::finish_list_landed(run, pending).await?;
  let attempt = run.attempt();
  crate::state::with_state(|state| match (listed, attempt) {
    (Ok((list, len, sequence)), Some(attempt)) => {
      state.count(PUSH_LANDED, 1);
      forked.record = Some(slates_hg::import::record::write_homed_run_reference(
        forked.room,
        (list.0, len),
        (sequence, attempt),
      ));
      Ok(())
    }
    // A list homed has its attempt: none is no run this push homed.
    (Ok(_), None) => {
      state.count(PUSH_UNLANDED, 1);
      Err(PushOutcome::refused(&abort(UNLANDED.to_vec())))
    }
    (Err(unlanded), _) => {
      state.count(PUSH_UNLANDED, 1);
      let words = match unlanded {
        super::hg_run::ListUnlanded::Unhomed(refused) => unhomed_words(&refused),
        _ => UNLANDED,
      };
      Err(PushOutcome::refused(&abort(words.to_vec())))
    }
  })
}

/// A push's changeset as the node's store lands it (A-767 C4): the store's handle, the header at the repository's next
/// sequence, the sections (Record: the v6 head; Payload: the changegroup, moved out of `forked`, never copied; Texts:
/// each kept revision's text, base and place), and the register's reference to it. None where the node holds no store
/// or the repository has no Mercurial store here.
pub(crate) type Changeset = (
  slates_store::owner::StoreHandle,
  slates_store::log::Header,
  Vec<slates_store::owner::Part>,
  Vec<u8>,
);

/// `bytes` hashed into `hasher` a content window at a time under A-783 adaptive pacing (`S7b`):
/// yields at the shard's quantum when another task waits and runs to the shard's ceiling when alone.
async fn hashed_sliced(mut hasher: blake3::Hasher, bytes: &[u8]) -> blake3::Hasher {
  let Some((quantum, window)) = crate::state::with_state(|state| {
    let window = state.vcs_stores.content().map_or(1, ContentStore::window);
    (vcs_store::hg_import::quantum_of(state), window)
  }) else {
    hasher.update(bytes);
    return hasher;
  };
  let mut pieces = bytes.chunks(window.max(1));
  let mut costs = vcs_store::TurnCosts::ZERO;
  loop {
    let mut paced = vcs_store::paced_turn(quantum, slates_rt::futures::now_ns());
    let finished = loop {
      if !paced.more(vcs_store::ANSWER_STEP, &mut costs) {
        break false;
      }
      let Some(piece) = pieces.next() else {
        break true;
      };
      hasher.update(piece);
    };
    paced.close(slates_rt::futures::now_ns(), &mut costs);
    if finished {
      return hasher;
    }
    slates_rt::futures::yield_now().await;
  }
}

/// The [`Changeset`] of `forked`'s push to `repository`, its sequence taken now; or, given `made` (a green's key and
/// the version), of a changeset the server made of that green's version (A-767 C1, `vcs_store::hg_made`): its record
/// and reference name the made green and version, so a replay puts the made node back, and it lands as a push's does
/// otherwise.
pub(crate) fn changeset_landing(
  state: &mut ShardState,
  repository: RepositoryId,
  (forked, name): (&mut Forked, record::PayloadName),
  made: Option<(u64, u64)>,
) -> Option<Changeset> {
  let disk = state.vcs_disk.clone()?;
  let sequence = state.vcs_stores.next_changeset(repository)?;
  let (version, payload) = &mut forked.changegroup;
  let reference = match made {
    Some(made) => record::write_made_reference(forked.room, (*version, name), sequence, made),
    None => record::write_push_reference(forked.room, (*version, name), sequence),
  };
  let section_record = match made {
    Some(made) => record::write_made_record(forked.room, *version, made),
    None => record::write_push_record(forked.room, *version),
  };
  // Each kept revision's text, base and place, for the derived per-path reads (w-perf's Texts section, A-645 on
  // A-767; fa5fd0023): its place is in this changeset's payload, named by the same identity the reference names.
  let texts = super::hg_run::texts_section(&forked.intaken.texts, (name.identity, None));
  let header = slates_store::log::Header {
    tool: slates_store::log::Tool::Mercurial,
    repository: u128::from_be_bytes(repository.bytes),
    sequence,
    judged_over: sequence.saturating_sub(1),
    grant: 0,
    work: 0,
    time_ns: slates_rt::futures::now_ns(),
    sections: 0,
  };
  let parts = vec![
    (slates_store::log::SectionKind::Record, section_record),
    (
      slates_store::log::SectionKind::Payload,
      core::mem::take(payload),
    ),
    (slates_store::log::SectionKind::Texts, texts),
  ];
  Some((disk, header, parts, reference))
}

/// Notes `contents`, a turn's file revisions of a landed segment, in `run`, and unpins them.
///
/// Durable on the node's changeset store, which serves them from here: their texts leave the content store, their entries
/// kept, each brought back by the read that meets it (`hg_run`, "Let go"). They are unpinned just before that let-go,
/// never at their taking (their record is written over turns before it lands; w-perf's review), a window a later kept
/// revision names keeping that one's pin.
fn revisions_landed(
  state: &mut ShardState,
  (run, contents): (&mut super::hg_run::Run, &[slates_hg::filerev::FileContents]),
  counted: &mut slates_hg::push::pins::Counted,
) {
  run.revisions_landed(contents);
  vcs_store::within_budget(state, 0, |stores| {
    stores
      .content_mut()
      .map(|content| counted.count_out(content, contents))
  });
}

/// The bytes `contents`, a segment's file revisions, hold in the content store, looked up over as many turns as an
/// import's segment would take of the same length; none where the shard's state went away.
async fn resident_bytes(contents: &[slates_hg::filerev::FileContents]) -> Option<u64> {
  let mut resident = 0u64;
  for revisions in contents.chunks(settling_turn(contents.len())) {
    let held = crate::state::with_state(|state| super::hg_run::contents_bytes(state, revisions))?;
    resident = resident.saturating_add(held);
    slates_rt::futures::yield_now().await;
  }
  Some(resident)
}

/// Derived: the file revisions of a segment of `revisions` one settling turn takes: an import's segment's share of it
/// ([`SEGMENT_COARSENING`](super::hg_run::SEGMENT_COARSENING)), one at least.
fn settling_turn(revisions: usize) -> usize {
  revisions.div_ceil(super::hg_run::SEGMENT_COARSENING).max(1)
}

/// Settles a segment whose landing ended (`ok`, whether the store took it): `held` given back and counted, then its file
/// revisions noted, unpinned and let go a turn at a time, `resident` the bytes they held. The push's refusal where the
/// store refused it: its run, never named, is abandoned with it. None where the shard's state went away.
async fn segment_settled(
  (mut held, ok): (super::hg_run::HeldSegment, bool),
  (contents, resident): (Vec<slates_hg::filerev::FileContents>, u64),
  deferred: &mut DeferredFileBases,
  (taking, run): (&mut Taking, &mut super::hg_run::Run),
) -> Option<Result<(), PushOutcome>> {
  let noted = crate::state::with_state(|state| landed_noted(state, (&mut held, ok), run))?;
  if let Err(outcome) = noted {
    return Some(Err(outcome));
  }
  let turn = settling_turn(contents.len());
  let mut rest = contents.into_iter();
  let mut kept = resident;
  loop {
    let revisions: Vec<_> = rest.by_ref().take(turn).collect();
    crate::state::with_state(|state| {
      revisions_landed(state, (run, &revisions), &mut taking.counted);
    })?;
    // All the segment held just before its let-go is the push's high-water's sample: its first turn notes it.
    segment_let_go(run, revisions, core::mem::take(&mut kept), taking, deferred).await?;
    if rest.len() == 0 {
      return Some(Ok(()));
    }
  }
}

/// Counter: the most a push held at once, bytes (goal 93, the 410 MiB bar; main's ruling of 2026-11-23): its admission
/// held (its bookkeeping and the texts its open segment charged) and its file texts still in the content store, sampled
/// as each segment lands, before that segment's let-go. Bounded by the work, it is about one segment's whatever the
/// history. Format: a counter name in the status report.
pub(crate) const PUSH_HELD_HIGH_BYTES: &str = "vcs.hg.push_held_high_bytes";
/// Counter: the file texts' share of [`PUSH_HELD_HIGH_BYTES`] at its most, bytes: those still in the content store with
/// the landing segment's; the rest is the push's admission held. Format: a counter name in the status report.
pub(crate) const PUSH_TEXTS_HIGH_BYTES: &str = "vcs.hg.push_texts_high_bytes";
/// Counter: the most bytes a push's fork's index held once its intake ended (`HgIndex::held_bytes`): a row a revision of
/// every log, which grows with the history and becomes the repository's index. Format: a counter name in the status
/// report.
pub(crate) const PUSH_ROWS_BYTES: &str = "vcs.hg.push_rows_bytes";

/// Whether `forked` was made from an index another push has replaced since (A-720 part 2b).
fn is_stale(state: &ShardState, repository: RepositoryId, forked: &Forked) -> bool {
  state.vcs_stores.generation_of(repository) != Some(forked.generation)
}

/// Derived: the room each slice of a push's intake is lent from the arena's pool beyond what the shard could admit
/// already (`vcs_store::within_budget`): its bundle's length, the bytes its revisions arrived in.
fn lend_of(bundle: &[u8]) -> u64 {
  u64::try_from(bundle.len()).unwrap_or(u64::MAX)
}

/// The driver's first step (module docs, "The driver"): `heads` judged at the served view before the bundle is read
/// (7.2's `pusherr` for a race), then the bundle read; none when no view could be made.
fn front(
  state: &ShardState,
  repository: RepositoryId,
  (heads, bundle): (&HeadsArgument, &[u8]),
  room: &mut Admission,
) -> Option<Result<Unbundle, PushOutcome>> {
  hg_view::with_view(state, repository, room, |view, _, room| {
    heads_hold(heads, view, room)?;
    read_bundle(bundle, room)
  })
}

/// Derived paced quantum for Mercurial push loops (`Taking::slice`, `record_turn`, `chunk_turn`):
/// amortizes each `others_waiting()` `kevent` probe across `fanout`× its measured cost so probing
/// stays at most `1 / (fanout + 1)` of turn CPU while strictly honoring `step_ceiling_ns`
/// (preserving keepalive tests where `step_ceiling_ns == 0`) and staying well under the 50 µs R9
/// floor (R3).
pub(crate) fn hg_paced_quantum(state: &ShardState, costs: &vcs_store::TurnCosts) -> u64 {
  let base = vcs_store::hg_import::quantum_of(state);
  let ceiling = slates_rt::futures::step_ceiling_ns().unwrap_or(base);
  let fanout: slates_machine::Derived<u64> = slates_machine::derived!(
    8,
    "SplinterDB's target fanout, amortizing each others_waiting() probe across fanout× its measured cost",
    ["engine-structure.md §4"]
  );
  let floor = base.max(costs.probe.estimate_ns().saturating_mul(fanout.get()));
  floor.min(ceiling.max(base))
}

/// Derived remote-shard compute pacing quantum passed to `ComputeScatter::launch_remote` and
/// `VerifyPool::ensure_workers` so worker shards amortize `others_waiting()` `kevent` probes
/// across `fanout`× measured wake cost without exceeding `step_ceiling_ns` (R3).
fn hg_remote_quantum(state: &ShardState) -> u64 {
  let base = state.config.step_quantum_ns();
  let ceiling = slates_rt::futures::step_ceiling_ns().unwrap_or(base);
  let wake = slates_rt::futures::wake_cost_ns().unwrap_or(base);
  let fanout: slates_machine::Derived<u64> = slates_machine::derived!(
    8,
    "SplinterDB's target fanout, amortizing remote-shard others_waiting() probes across fanout× wake cost",
    ["engine-structure.md §4"]
  );
  base
    .max(wake.saturating_mul(fanout.get()))
    .min(ceiling.max(base))
}

/// Derived byte cap for retaining multi-revision tip file texts resident until the push commits
/// (eliminating redundant delta-chain readback from `slates-store` when building worktrees right
/// after intake, without growing peak RSS since `bring_back_named` pins tip files anyway; R3).
fn tip_retain_bytes(state: &ShardState) -> u64 {
  let fanout: slates_machine::Derived<u64> = slates_machine::derived!(
    8,
    "SplinterDB's target fanout, sizing retained multi-revision tip file texts as one fanout above a resident segment",
    ["engine-structure.md §4"]
  );
  super::hg_run::segment_resident_bytes(state).saturating_mul(fanout.get())
}

/// Counter: Mercurial push verification items executed on the origin shard (`0` on multi-shard
/// pushes without backpressure fallback; non-vacuity proof that verification stays off shard 0).
/// Format: a counter name in the status report.
pub(crate) const HG_PUSH_ORIGIN_VERIFY_ITEMS: &str = "vcs.hg.push_origin_verify_items";

/// Counter: Mercurial push verification items cooperatively stolen and executed on the origin
/// shard while blocked awaiting remote workers (bounded by `verify_worker_ceiling_ns` /
/// `STEP_QUANTUM_CEILING_NS`, the `quantum_slice_bytes` item weight cap, and `!others_waiting()`;
/// non-vacuity counter proving shard-0 cooperative work-stealing ran).
/// Format: a counter name in the status report.
pub(crate) const HG_PUSH_ORIGIN_STOLEN_ITEMS: &str = "vcs.hg.push_origin_stolen_items";

/// Counter: double-buffered remote Mercurial verification batches discarded without applying (`0`
/// on healthy deterministic multi-shard pushes; non-vacuity counter). Format: a counter name in
/// the status report.
pub(crate) const HG_PUSH_DISCARDED_BATCHES: &str = "vcs.hg.push_discarded_batches";

/// Counter: double-buffered remote Mercurial verification batches consumed directly via
/// deterministic cursor match (non-vacuity counter proving remote overlap actually ran). Format:
/// a counter name in the status report.
pub(crate) const HG_PUSH_PIPELINED_BATCHES: &str = "vcs.hg.push_pipelined_batches";

/// Counter: file texts `WorkBuild` had to read back from `slates-store` during post-intake
/// worktree construction (`0` on full multi-segment pushes whose tip files fit within the
/// derived tip-retention budget; non-vacuity counter). Format: a counter name in the status report.
pub(crate) const HG_PUSH_WORKBUILD_STORE_READS: &str = "vcs.hg.push_workbuild_store_reads";

/// Counter: tip file revisions retained resident across `segment_let_go` until `let_go_committed`
/// (non-vacuity counter proving bounded tip retention actually ran). Format: a counter name in the
/// status report.
pub(crate) const HG_PUSH_TIP_FILES_RETAINED: &str = "vcs.hg.push_tip_files_retained";

/// Counter: Mercurial push verification batches that dispatched at least one slice onto the
/// daemon's parked `BulkPool` helpers (non-vacuity counter, `W12-A1b`). Format: a counter name in
/// the status report.
pub(crate) const HG_PUSH_BULK_POOL_BATCHES: &str = "vcs.hg.push_bulk_pool_batches";

/// Counter: Mercurial push verification slices offloaded onto parked `BulkPool` helpers
/// (non-vacuity counter, `W12-A1b`). Format: a counter name in the status report.
pub(crate) const HG_PUSH_BULK_POOL_SLICES: &str = "vcs.hg.push_bulk_pool_slices";

/// Counter: Mercurial push zstd revlog chunk compression waves executed across parked `BulkPool`
/// helpers (non-vacuity counter, `W12-A1b`). Format: a counter name in the status report.
pub(crate) const HG_PUSH_BULK_POOL_ZSTD_WAVES: &str = "vcs.hg.push_bulk_pool_zstd_waves";

/// Counter: `HgIndex` rows streamed directly through `SortedRunBuilder` during bulk Mercurial push
/// intake instead of row-by-row `BTreeMap` inserts (non-vacuity counter, `W12-A1b`). Format: a
/// counter name in the status report.
pub(crate) const HG_PUSH_SORTED_RUN_ROWS: &str = "vcs.hg.push_sorted_run_rows";

/// Bounded tip-file retention state active during files intake: keeps pushed head tip file
/// revisions and their `ContentStore` windows resident across `segment_let_go` up to `budget`
/// bytes (and prevents non-tip revisions sharing any retained window from evicting them), until
/// `hg_run::let_go_committed` releases everything unconditionally at push commit.
struct TipRetain {
  /// File revision nodes referenced by pushed head manifests.
  nodes: HashSet<slates_hg::Node>,
  /// `ContentStore` window identities belonging to retained tip files (blocking shared-window
  /// eviction by non-tip revisions in the same or later segments).
  windows: HashSet<slates_vcs::ContentId>,
  /// Remaining retained-byte budget derived by [`tip_retain_bytes`].
  budget: u64,
}

/// Bounded deferral state keeping active intra-push `based_later` file delta bases resident in
/// `ContentStore` across `segment_let_go` until their final consumer (`last_on_base`) commits,
/// preventing `Stepped::Store` readbacks and permanent `slates-store` `TextCache` allocations.
///
/// On normal completion (`Stepped::Done`), `release_deferred_file_bases` drains every entry
/// cooperatively via [`let_go_entries_paced`]. On push abort/cancel, `DeferredFileBases` simply
/// drops its metadata without calling `let_go_landed`: `Taking::drop` (`abandon` / `fork.release`)
/// releases all fork holds cleanly without stalling Shard 0 or marking/evicting shared windows of
/// segments about to be `disk.forget()`-ed.
#[derive(Default)]
struct DeferredFileBases {
  /// Deferred active `based_later` entries whose windows are protected in `active_windows`.
  entries: Vec<slates_hg::filerev::FileContents>,
  /// Resolved `Form::Window` identities of `entries` excluded from `segment_let_go`.
  active_windows: HashSet<slates_vcs::ContentId>,
  /// Exact combined byte length of unique resolved windows in `active_windows` (`<= budget`).
  bytes: u64,
  /// Derived retention cap (`segment_resident_bytes / 2`, R3).
  budget: u64,
}

/// A push's intake while it is taken (A-720), given back by its drop if it is not finished: a push whose connection
/// ends mid-intake leaves the store as it was.
pub(crate) struct Taking {
  /// The intake, until it is finished or given back.
  intake: Option<Intake>,
  /// The changegroup's version and bytes, lent to each step and kept for the push's record (A-729 part 2).
  changegroup: Option<(Version, Vec<u8>)>,
  /// The room the intake began within.
  room: u64,
  /// The generation of the index it forked.
  generation: u64,
  /// An intake step's measured cost, across its slices (A-783's paced turn).
  costs: vcs_store::TurnCosts,
  /// A segment record turn's measured cost, kept warm across segments (A-783).
  record_costs: vcs_store::TurnCosts,
  /// A segment chunk turn's measured cost, kept warm across segments (A-783).
  chunk_costs: vcs_store::TurnCosts,
  /// A segment let-go turn's measured cost, kept warm across segments (A-783).
  let_go_costs: vcs_store::TurnCosts,
  /// Tip file retention state active during files intake so post-intake `WorkBuild` reads tip
  /// texts from RAM with zero store readbacks.
  tip_retain: Option<TipRetain>,
  /// What its kept-but-unlanded revisions pin unlanded in its shard's content store (`ContentStore::pin_unlanded`),
  /// pinned after each slice, a segment's unpinned just before its let-go, the rest given back however the push ends.
  counted: slates_hg::push::pins::Counted,
  /// Each kept revision of its segments landed so far, its chunk's length ([`Forked::sized`]).
  sized: Vec<slates_hg::push::sized::Landed>,
}

/// The intake's stages by name, as `slates_hg::push::intake::Intake::stage_kind` names them: the slots of a slice's
/// reading of what it freed ([`note_slice_held`]).
const INTAKE_STAGES: [&str; 6] = [
  "changelog",
  "manifests",
  "files",
  "manifests present",
  "files present",
  "done",
];

/// Counter: the most bytes one intake slice freed into the frees held for the committed image (`Taking::slice`;
/// main's 57k of 2026-11-27: 42.0 MB in one slice). Format: a counter name in the status report.
pub(crate) const INTAKE_SLICE_HELD_MOST: &str = "vcs.hg.intake_slice_held_most";

/// Notes what one intake slice freed into the frees held for the committed image, `freed` by stage
/// ([`INTAKE_STAGES`]), `fresh` of it bytes of slabs sealed since the latest cut began (no image names them; (ii)'s
/// reading of an uncapture's reach): the most any slice freed counted ([`INTAKE_SLICE_HELD_MOST`]), and at each
/// doubling of it past a copy slice a line naming each stage's share, so the kind of a slice that frees without bound
/// is named.
fn note_slice_held(state: &mut ShardState, (freed, fresh): (&[u64; INTAKE_STAGES.len()], u64)) {
  let total = freed
    .iter()
    .fold(0u64, |total, bytes| total.saturating_add(*bytes));
  if total == 0 {
    return;
  }
  let most = state
    .refusals
    .get(INTAKE_SLICE_HELD_MOST)
    .copied()
    .unwrap_or(0);
  if total > most.saturating_mul(2) && total > state.config.copy_slice_bytes() {
    let shares: Vec<(&str, u64)> = INTAKE_STAGES
      .iter()
      .copied()
      .zip(freed.iter().copied())
      .filter(|(_, bytes)| *bytes > 0)
      .collect();
    slates_machine::log_line!(
      "slates-server: partition {}: one intake slice freed {total} bytes into the frees held for the committed image \
       (the most one slice freed before, {most}), by stage {shares:?}; {fresh} bytes held of slabs sealed since the \
       latest cut began",
      state.partition
    );
  }
  state.count_max(INTAKE_SLICE_HELD_MOST, total);
}

impl Taking {
  /// Derived `(max_bytes, max_items, parallel_workers)` batch budget from `segment_resident_bytes`,
  /// `in_flight_bytes`, and `room.left()`, scaled by `divisor` (`2` when parallel workers — remote
  /// shards or parked `BulkPool` helpers — are active so two double-buffered batches fit strictly
  /// within one resident segment, `1` when zero parallel workers exist; R3, R8).
  fn batch_limits(
    state: &ShardState,
    room: &Admission,
    in_flight_bytes: u64,
    divisor: u64,
  ) -> (u64, usize, usize) {
    let split = divisor.max(1);
    let held_cap = super::hg_run::segment_bytes(state);
    let resident_share = super::hg_run::segment_resident_bytes(state)
      .saturating_sub(in_flight_bytes.min(held_cap))
      .checked_div(split)
      .unwrap_or(0);
    let room_share = room.left().checked_div(split).unwrap_or(0);
    let max_bytes = resident_share.min(room_share);
    let bulk_workers = crate::bulk_pool::worker_count();
    let workers = state
      .shards
      .len()
      .saturating_sub(1)
      .saturating_add(bulk_workers)
      .max(1);
    let item_overhead = u64::try_from(
      slates_hg::push::intake::batch_item_overhead()
        .max(state.config.cache_line)
        .max(1),
    )
    .unwrap_or(1);
    let max_items = usize::try_from(max_bytes.checked_div(item_overhead).unwrap_or(0))
      .unwrap_or(usize::MAX)
      .max(workers);
    (max_bytes, max_items, workers)
  }

  /// Prepares a read-only batch plan (`Ready` or parallel `Compose`) for self-contained
  /// changegroup revisions and a deterministic [`slates_hg::push::intake::NextBatchCursor`] (R3, R8).
  fn prepare_batch_plan(
    &self,
    state: &ShardState,
    room: &Admission,
    in_flight_bytes: u64,
  ) -> Option<slates_hg::push::intake::PreparedBatch> {
    let intake = self.intake.as_ref()?;
    let (_, payload) = self.changegroup.as_ref()?;
    let content = state.vcs_stores.content()?;
    let divisor = if state.shards.len() > 1 || crate::bulk_pool::worker_count() > 0 {
      2
    } else {
      1
    };
    let limits = Self::batch_limits(state, room, in_flight_bytes, divisor);
    intake.prepare_batch_plan(payload.as_slice(), content, room, limits)
  }

  /// Prepares batch plan `k + 1` deterministically from `cursor` sized to half of one resident
  /// segment so two overlapping remote batches stay strictly within the resident segment bound.
  fn prepare_batch_plan_from_cursor(
    &self,
    state: &ShardState,
    room: &Admission,
    in_flight_bytes: u64,
    cursor: &slates_hg::push::intake::NextBatchCursor,
  ) -> Option<slates_hg::push::intake::PreparedBatch> {
    let intake = self.intake.as_ref()?;
    let (_, payload) = self.changegroup.as_ref()?;
    let content = state.vcs_stores.content()?;
    let limits = Self::batch_limits(state, room, in_flight_bytes, 2);
    intake.prepare_batch_plan_from_cursor(payload.as_slice(), content, room, cursor, limits)
  }

  /// Whether the intake reached the exact clean state expected by `cursor`.
  fn matches_cursor(&self, cursor: &slates_hg::push::intake::NextBatchCursor) -> bool {
    self
      .intake
      .as_ref()
      .is_some_and(|intake| intake.matches_cursor(cursor))
  }

  /// Whether the intake's stage and open-file state match `cursor` (ignoring cut segments or
  /// active LSM compaction) so batch `k + 2` can pre-launch before `segments_pipelined`.
  fn matches_cursor_stage(&self, cursor: &slates_hg::push::intake::NextBatchCursor) -> bool {
    self
      .intake
      .as_ref()
      .is_some_and(|intake| intake.matches_cursor_stage(cursor))
  }

  /// Whether the intake's fork has an active size-tiered LSM compaction in progress.
  fn is_merging(&self) -> bool {
    self.intake.as_ref().is_some_and(Intake::merging)
  }

  /// Advances pending size-tiered LSM compaction steps on the intake's fork for one paced turn
  /// without advancing `stage`, returning `Ok(true)` if more merge steps remain.
  fn drain_merge_slice(
    &mut self,
    state: &mut ShardState,
    lend: u64,
  ) -> Option<Result<bool, IntakeRefused>> {
    let intake = self.intake.as_mut()?;
    let quantum = hg_paced_quantum(state, &self.costs);
    let mut paced = vcs_store::paced_turn(quantum, slates_rt::futures::now_ns());
    let costs = &mut self.costs;
    let outcome = vcs_store::within_budget(state, lend, |stores| {
      let content = stores.content_mut()?;
      let stepped = loop {
        if !intake.merging() {
          break Ok(false);
        }
        if !paced.more(vcs_store::ANSWER_STEP, costs) {
          break Ok(true);
        }
        match intake.step_merge(content) {
          Ok(true) => {}
          Ok(false) => break Ok(false),
          Err(refused) => break Err(refused),
        }
      };
      Some(stepped)
    });
    paced.close(slates_rt::futures::now_ns(), costs);
    outcome
  }

  /// Populates `self.tip_retain` once when intake enters `Stage::Files`, decoding pushed head
  /// manifests inside `vcs_store::lent_state` so all tip file nodes (single- and multi-revision)
  /// stay resident under the derived byte budget through post-intake `WorkBuild`. Returns `true`
  /// on the single transition that initializes `self.tip_retain`.
  fn maybe_init_tip_retain(&mut self, state: &mut ShardState, room: &Admission) -> bool {
    if self.tip_retain.is_some() {
      return false;
    }
    let Some(intake) = self.intake.as_ref() else {
      return false;
    };
    if !intake.in_files_stage() {
      return false;
    }
    let max_heads: slates_machine::Derived<usize> = slates_machine::derived!(
      64,
      "two levels of SplinterDB's target fanout (8^2), bounding distinct pushed head manifests scanned for tip-file retention",
      ["engine-structure.md §4"]
    );
    let nodes = vcs_store::lent_state(state, |state| {
      state
        .vcs_stores
        .content()
        .map(|content| intake.tip_file_nodes(content, max_heads.get()))
    })
    .unwrap_or_default();
    let budget = tip_retain_bytes(state).min(room.left().checked_div(2).unwrap_or(0));
    self.tip_retain = Some(TipRetain {
      nodes,
      windows: HashSet::new(),
      budget,
    });
    true
  }

  /// Bounds the intake's batched base-cache once segment sizing and admission are settled.
  fn set_cache_bound(&mut self, bound: u64) {
    if let Some(intake) = self.intake.as_mut() {
      intake.set_cache_bound(bound);
    }
  }

  /// Commits a worker-verified batch in exact changegroup order on the owner shard, pinning the
  /// windows its kept revisions name until their segment lands (matching [`Self::slice`]).
  fn apply_batch(
    &mut self,
    state: &mut ShardState,
    lend: u64,
    room: &mut Admission,
    done: Vec<slates_hg::push::intake::BatchDone>,
  ) -> Option<Result<(), IntakeRefused>> {
    let intake = self.intake.as_mut()?;
    let counted = &mut self.counted;
    let mut most = slates_hg::push::pins::PinLook::default();
    let applied = vcs_store::within_budget(state, lend, |stores| {
      let content = stores.content_mut()?;
      let step = intake.apply_batch(content, room, done);
      let should_count = step.is_ok()
        || step
          .as_ref()
          .err()
          .is_some_and(|refused| refused.past_admission().is_some());
      if should_count {
        match counted.count_kept(content, intake) {
          Ok(look) => {
            most.revisions = most.revisions.max(look.revisions);
            most.windows = most.windows.max(look.windows);
          }
          Err(refused) => {
            return Some(Err(IntakeRefused::Unindexed(
              slates_hg::push::commit::Unindexed::from(refused),
            )));
          }
        }
      }
      Some(step)
    });
    state.count(INTAKE_SLICES, 1);
    state.count_max(PIN_REVISIONS_STEP_MOST, most.revisions);
    state.count_max(PIN_WINDOWS_STEP_MOST, most.windows);
    applied
  }

  /// One slice: units taken until the intake is done or the shard's quantum is spent, within the room `lend` gives the
  /// stores; none when the content store is gone.
  fn slice(
    &mut self,
    state: &mut ShardState,
    lend: u64,
    room: &mut Admission,
  ) -> Option<Result<Stepped, IntakeRefused>> {
    let intake = self.intake.as_mut()?;
    let (_, payload) = self.changegroup.as_ref()?;
    let quantum = hg_paced_quantum(state, &self.costs);
    // A-783: steps to the quantum while someone waits on the shard, on to its ceiling while no one does; a slice that
    // yielded at its first quantum (2.2 us on an M4 Max) was one step, a turn a revision for hg-src's ~230,000.
    let mut paced = vcs_store::paced_turn(quantum, slates_rt::futures::now_ns());
    let costs = &mut self.costs;
    let counted = &mut self.counted;
    let mut most = slates_hg::push::pins::PinLook::default();
    // What the slice's steps freed into the frees held for the committed image, by the stage each took (main's 57k of
    // 2026-11-27 19:00: one slice freed 42.0 MB, its kind unknown): a reading, no bound.
    let mut freed = [0u64; INTAKE_STAGES.len()];
    let mut fresh = 0u64;
    let sliced = vcs_store::within_budget(state, lend, |stores| {
      let content = stores.content_mut()?;
      let fresh_before = crate::content_holder::fresh_held_lent(content);
      let mut saw_serial = intake.in_serial_work();
      let entered_stage = intake.stage_tag();
      let stepped = loop {
        if !paced.more(vcs_store::ANSWER_STEP, costs) {
          break Ok(Stepped::More);
        }
        let kind = intake.stage_kind();
        let held_before = crate::content_holder::held_lent(content);
        let step = intake.step(payload.as_slice(), content, room);
        let grown = crate::content_holder::held_lent(content).saturating_sub(held_before);
        if let Some(slot) = INTAKE_STAGES
          .iter()
          .position(|stage| *stage == kind)
          .and_then(|at| freed.get_mut(at))
        {
          *slot = slot.saturating_add(grown);
        }
        // What the step kept pins the windows it names until its own segment lands (goal 93, main's ruling of
        // 2026-11-24): a pin past the bound refused typed, never grown. Pinned within the step, so the pace measures it
        // as the step's own (main's A/B at 608930048: one slice's pins, after its steps, took 3,646 revisions at once).
        match counted.count_kept(content, intake) {
          Ok(look) => {
            most.revisions = most.revisions.max(look.revisions);
            most.windows = most.windows.max(look.windows);
          }
          Err(refused) => {
            break Err(IntakeRefused::Unindexed(
              slates_hg::push::commit::Unindexed::from(refused),
            ));
          }
        }
        let in_serial = intake.in_serial_work();
        saw_serial |= in_serial;
        // Return immediately to `try_batch_step` once an LSM merge/streaming revision finishes or a
        // log/file-group boundary is crossed so batchable work is never drained serially on shard 0.
        let ready_for_batch =
          (saw_serial && !in_serial) || (!in_serial && intake.stage_tag() != entered_stage);
        match step {
          Ok(Stepped::More) if intake.has_segment() || ready_for_batch => {
            break Ok(Stepped::More);
          }
          Ok(Stepped::More) => {}
          // A push's changegroup arrived whole: a want names bytes past its end, a truncation.
          Ok(Stepped::Wanted(range)) => break Err(whole_wanted(payload, range)),
          other => break other,
        }
      };
      fresh = crate::content_holder::fresh_held_lent(content).saturating_sub(fresh_before);
      Some(stepped)
    });
    paced.close(slates_rt::futures::now_ns(), costs);
    note_slice_held(state, (&freed, fresh));
    state.count(INTAKE_SLICES, 1);
    state.count_max(PIN_REVISIONS_STEP_MOST, most.revisions);
    state.count_max(PIN_WINDOWS_STEP_MOST, most.windows);
    sliced
  }

  /// The fork once every unit is taken.
  fn finish(mut self) -> Option<Forked> {
    let intake = self.intake.take()?;
    match intake.finish() {
      Ok((fork, intaken)) => Some(Forked {
        fork,
        intaken,
        generation: self.generation,
        record: None,
        changegroup: self.changegroup.take()?,
        room: self.room,
        segments: Vec::new(),
        sized: core::mem::take(&mut self.sized),
      }),
      Err(intake) => {
        self.intake = Some(*intake);
        None
      }
    }
  }

  /// Its kept texts cut into segments of at least `slice_bound` bytes of its changegroup or `resident_bound` bytes of
  /// resident content-store texts from here on ([`hg_run`](super::hg_run)).
  fn cut_at(&mut self, slice_bound: u64, resident_bound: u64) {
    self.intake = self
      .intake
      .take()
      .map(|intake| intake.cutting_with_resident(slice_bound, resident_bound));
  }

  /// The next segment cut, oldest first.
  fn take_segment(&mut self) -> Option<PushSegment> {
    self.intake.as_mut()?.take_segment()
  }

  /// Cuts the segment being cut, its last, once every unit is taken.
  fn cut_rest(&mut self) {
    if let Some(intake) = self.intake.as_mut() {
      intake.cut_rest();
    }
  }

  /// Gives the fork back over `state`, counted where its release is refused.
  fn abandon_in(mut self, state: &mut ShardState) {
    self.unpinned_in(state);
    if let Some(intake) = self.intake.take() {
      abandon(state, intake);
    }
  }

  /// Gives back what its kept revisions pin (`ContentStore::unpin_unlanded`) over `state`, which a caller holding the
  /// shard's state passes before the taking drops: there its drop cannot borrow the state again, and the pins would stay.
  fn unpinned_in(&mut self, state: &mut ShardState) {
    let counted = &mut self.counted;
    vcs_store::within_budget(state, 0, |stores| {
      stores.content_mut().map(|content| counted.release(content))
    })
    .unwrap_or_default();
  }
}

impl Drop for Taking {
  fn drop(&mut self) {
    // However the push ended: its pins given back on the shard that holds its store (none left where its caller gave
    // them back over the state it held, `unpinned_in`).
    if !self.counted.is_empty() {
      crate::state::with_state(|state| self.unpinned_in(state)).unwrap_or_default();
    }
    if let Some(intake) = self.intake.take() {
      // Dropped mid-intake (its connection ended): given back on the shard that holds its store.
      crate::state::with_state(|state| abandon(state, intake)).unwrap_or_default();
    }
  }
}

/// Gives `intake`'s fork back, settling the shard's charge; a refused release counted.
fn abandon(state: &mut ShardState, intake: Intake) {
  let released = vcs_store::name_holds::freeing(state, |content| {
    content.map_or(Ok(()), |content| intake.abandon(content))
  });
  if released.is_err() {
    state.count(vcs_store::RELEASE_REFUSED, 1);
  }
}

/// Starts taking `changegroup` into a fork of `repository`'s index (A-720); none when its store is not held here.
fn begin_intake(
  state: &mut ShardState,
  repository: RepositoryId,
  changegroup: (Version, Vec<u8>),
  lend: u64,
  room: &mut Admission,
) -> Option<Result<Taking, IntakeRefused>> {
  vcs_store::within_budget(state, lend, |stores| {
    if stores.rebuilding(repository) {
      return None;
    }
    let generation = stores.generation_of(repository)?;
    let (content, store) = stores.mercurial(repository)?;
    let (version, payload) = &changegroup;
    let before = room.left();
    Some(
      match Intake::begin((*version, payload), &mut store.index, content, room) {
        Ok(intake) => Ok(Taking {
          intake: Some(intake),
          changegroup: Some(changegroup),
          room: before,
          generation,
          costs: vcs_store::TurnCosts::ZERO,
          record_costs: vcs_store::TurnCosts::ZERO,
          chunk_costs: vcs_store::TurnCosts::ZERO,
          let_go_costs: vcs_store::TurnCosts::ZERO,
          tip_retain: None,
          counted: slates_hg::push::pins::Counted::default(),
          sized: Vec::new(),
        }),
        Err(refused) => Err(refused),
      },
    )
  })
}

/// `changegroup` taken into its fork a slice at a time, a yield between slices (A-720), its kept texts cut into segments
/// and each landed as it is cut, apart from its repository's landing turn ([`hg_run`](super::hg_run); main's rulings
/// (b1) and of 2026-11-22 07:32): the fork, and the run its landing settles. A begin or a step past the push's admission
/// waits for room (main 01a20182's ruling of 2026-11-22 03:03, the wait shared with git's, `vcs_share::wait`) and is
/// taken again in the room the wait gives, what the push already holds charged to it first: a stock client's push of a
/// long history is taken whole, never refused for its own earlier revisions' bookkeeping. A step past the most the
/// repository could ever be lent, or a wait past its patience, is refused as before; its run, dropped, forgets its
/// segments. None when the store went away.
async fn take_sliced(
  repository: RepositoryId,
  changegroup: (Version, Vec<u8>),
  lend: u64,
  room: &mut Admission,
) -> Option<Result<(Forked, super::hg_run::Run), PushOutcome>> {
  // A-740: a shard stuck in this step names it.
  let _doing = slates_rt::futures::doing("hg_push::take");
  let mut run = super::hg_run::Run::new(repository);
  let mut admitted = room.left();
  let begun = taking_begun(repository, changegroup, lend, (room, &mut admitted)).await?;
  let (mut taking, bounds) = match begun {
    Ok(begun) => begun,
    Err(outcome) => return Some(Err(outcome)),
  };
  if let Err(outcome) = stepped_to_end(
    repository,
    &mut taking,
    (lend, bounds),
    (room, &mut admitted),
    &mut run,
  )
  .await?
  {
    return Some(Err(outcome));
  }
  let mut forked = settled(taking)?;
  // Every segment's payload is already chunked, homed, and landed into `slates-store` when
  // `intaken.texts` is empty (`size_fork` reads `changegroup.1` only for unsegmented `texts`), so
  // free the raw changegroup buffer before `WorkBuild`, `HeldAhead`, and `land` allocate.
  if forked.intaken.texts.is_empty() {
    forked.changegroup.1 = Vec::new();
  }
  // The fork's rows as its intake ended: they grow with the history (`PUSH_ROWS_BYTES`).
  let _ = crate::state::with_state(|state| {
    let rows = vcs_store::lent_state(state, |state| {
      state
        .vcs_stores
        .content()
        .map_or(0, |content| forked.fork.held_bytes(content))
    });
    state.count_max(PUSH_ROWS_BYTES, rows);
  });
  Some(Ok((forked, run)))
}

/// `take_sliced`'s begin: the intake begun after any waits, cutting its kept texts into segments
/// ([`hg_run`](super::hg_run)), then admitted its known need (`admitted_its_need`), its first room the step's working
/// set. The taking and where its segments are cut, or the push's refusal; none where the store went away.
async fn taking_begun(
  repository: RepositoryId,
  changegroup: (Version, Vec<u8>),
  lend: u64,
  (room, admitted): (&mut Admission, &mut u64),
) -> Option<Result<(Taking, super::hg_run::SegmentBounds), PushOutcome>> {
  #[cfg(test)]
  {
    let first = TEST_FIRST_INTAKE_ROOM.with(|first| first.replace(0));
    if first > 0 {
      *room = Admission::new(first);
      *admitted = first;
    }
  }
  let step = *admitted;
  let mut taking = match begun_after_waits(repository, changegroup, lend, (room, admitted)).await? {
    Ok(taking) => taking,
    Err(outcome) => return Some(Err(outcome)),
  };
  let (bounds, slice_bound, resident_bound) = crate::state::with_state(|state| {
    (
      super::hg_run::push_segment_bounds(state, room.left()),
      super::hg_run::segment_bytes(state),
      super::hg_run::segment_resident_bytes(state),
    )
  })?;
  taking.cut_at(bounds.slice, bounds.resident);
  #[cfg(test)]
  {
    let left = TEST_STEP_ROOM.with(|left| left.replace(0));
    if left > 0 {
      let held = admitted.saturating_sub(room.left());
      *admitted = held.saturating_add(left);
      // What it holds is charged already: an admission of `held + left` with `held` charged leaves `left`.
      *room = Admission::new(left);
    }
  }
  let sized = crate::state::with_state(|state| {
    admitted_its_need(state, (&mut taking, step), (room, admitted))
  })?;
  if sized.is_ok() {
    // Derived: half of one import's resident segment (`segment_resident_bytes / 2`, matching one
    // pipelined batch's share, floored at `slice_bound`) clamped by remaining admission so overlapping
    // multi-window branch-back `based_later` bases (e.g. `i18n/ja.po` rev 98 + rev 100 = 2.86 MiB)
    // stay hot until `last_on_base` without evicting each other or inflating peak RSS (R3).
    let cache_bound = resident_bound
      .checked_div(2)
      .unwrap_or(slice_bound)
      .max(slice_bound);
    taking.set_cache_bound(room.left().min(cache_bound));
  }
  Some(sized.map(|()| (taking, bounds)))
}

/// Whether `error` is the pending-buffered landing queue's memory-bound refusal
/// (`Error::LimitExceeded { what: BUFFERED_LANDINGS, .. }`), signaling that a synchronous landing
/// (`HeldSegment::landed`) can flush pending buffered segments and complete this segment.
fn is_buffered_queue_limit(error: &slates_store::owner::OwnerError) -> bool {
  matches!(
    error,
    slates_store::owner::OwnerError::Store(store) if store.is_buffered_queue_limit()
  )
}

/// Builds the `slates-store` [`Header`] for one 3-section (`Record`, `Payload`, `Texts`) Mercurial
/// push segment.
fn segment_store_header(repository: RepositoryId, sequence: u64) -> slates_store::log::Header {
  /// Format: a segment's sections: its record, its payload and its texts.
  const SEGMENT_SECTIONS: u16 = 3;
  slates_store::log::Header {
    tool: slates_store::log::Tool::Mercurial,
    repository: u128::from_be_bytes(repository.bytes),
    sequence,
    judged_over: sequence.saturating_sub(1),
    grant: 0,
    work: 0,
    time_ns: slates_rt::futures::now_ns(),
    sections: SEGMENT_SECTIONS,
  }
}

/// Lands `held` buffered onto `disk`, so per-segment `F_FULLFSYNC` barriers collapse into the push's final list
/// landing's (`Store::land`, A-957 / W7-HG-PUSH), from its sections' own bytes (`parts`) or from the content store
/// where there are none ([`super::hg_run::HeldSegment::landed_buffered`]). If `PendingBuffered` reached
/// `Sizing::memory` (`LimitExceeded(BUFFERED_LANDINGS)`), commits via [`super::hg_run::HeldSegment::landed`]
/// (`SyncPolicy::Sync`), flushing all prior buffered segments and `held` under one barrier.
async fn land_held_buffered_with_parts(
  disk: &slates_store::owner::StoreHandle,
  repository: RepositoryId,
  held: &super::hg_run::HeldSegment,
  parts: Option<Vec<slates_store::owner::Part>>,
) -> Result<slates_store::log::Located, slates_store::owner::OwnerError> {
  let header = segment_store_header(repository, held.entry().sequence);
  match held.landed_buffered(disk, header, parts).await {
    Err(error) if is_buffered_queue_limit(&error) => held.landed().await,
    landed => landed,
  }
}

/// Lands `held` buffered onto `disk` by streaming its pinned `ContentStore` sections.
async fn land_held_buffered(
  disk: &slates_store::owner::StoreHandle,
  repository: RepositoryId,
  held: &super::hg_run::HeldSegment,
) -> Result<slates_store::log::Located, slates_store::owner::OwnerError> {
  land_held_buffered_with_parts(disk, repository, held, None).await
}

/// Syncs buffered segments once when `intake` wants a delta base whose rows are not yet published
/// in `store.rows` (because an earlier buffered segment of this push was evicted from RAM). Leaves
/// already-synced bases untouched with zero extra flush barriers.
async fn sync_if_buffered_want_missing(
  intake: &Intake,
  repository: RepositoryId,
  unsynced_buffered: &mut bool,
) -> Option<()> {
  use slates_hg::render::{StoreWants, Want};
  if !*unsynced_buffered {
    return Some(());
  }
  let Some(disk) = crate::state::with_state(|state| state.vcs_disk.clone()).flatten() else {
    return Some(());
  };
  let missing = match intake.wants() {
    Some(Want::Rows { logs }) => {
      let asked: Vec<(Vec<u8>, Vec<Vec<u8>>)> = logs
        .iter()
        .map(|(log, nodes)| {
          (
            log.clone(),
            nodes.iter().map(|node| node.to_vec()).collect(),
          )
        })
        .collect();
      let found = disk
        .texts_by_tool(u128::from_be_bytes(repository.bytes), asked)
        .await
        .ok()?;
      found.iter().any(|log| log.iter().any(Option::is_none))
    }
    Some(Want::Texts { .. } | Want::Chunks { .. }) => true,
    None => false,
  };
  if missing {
    disk.sync().await.ok()?;
    *unsynced_buffered = false;
  }
  Some(())
}

/// A slice's wants of the node's changeset store answered (a file delta's base landed before the
/// push or in an earlier buffered segment of this push, A-767 C1); `None` where the intake or the
/// store went away.
async fn store_wants_answered(
  taking: &mut Taking,
  repository: RepositoryId,
  unsynced_buffered: &mut bool,
) -> Option<()> {
  let intake = taking.intake.as_mut()?;
  sync_if_buffered_want_missing(intake, repository, unsynced_buffered).await?;
  vcs_store::hg_view::answer_store_wants(intake, repository)
    .await
    .then_some(())
}

/// Async segment-landing pipeline depth, overlapping segments in strict FIFO order with `slates-store`. Their file texts
/// stay resident meanwhile, so one segment's bound of them is the most in flight at once
/// ([`LandingPipe::past_resident_bound`]): segments their deltas cut reach the depth, never ones their texts did.
/// Derived: half the SplinterDB target fanout `8` (R3).
const SEGMENT_PIPELINE_DEPTH: usize = 4;

/// One prepared segment queued into the ordered detached landing worker, optionally carrying its
/// three owned section buffers for single-message `StoreHandle::land_buffered`.
struct QueuedSegment {
  held: super::hg_run::HeldSegment,
  parts: Option<Vec<slates_store::owner::Part>>,
}

/// Metadata for one homed segment currently queued or landing in FIFO order on [`SegmentPipeline`].
struct InFlightSegment {
  /// File revisions to unpin and let go from `ContentStore` once buffered landing settles.
  contents: Vec<slates_hg::filerev::FileContents>,
  /// Admission room charged for this segment's kept texts (refunded once settled).
  charged: u64,
  /// Admission room charged for this segment's in-flight `HeldSegment` sections (`Record`,
  /// `Payload`, `Texts`) and optional inline `parts`, refunded once settled.
  section_charged: u64,
  /// Bytes `contents` hold in `ContentStore` until then.
  resident: u64,
}

/// Paired submission sender and cancellation sentinel owned by [`SegmentPipeline::in_tx`].
struct PipelineTx {
  /// Bounded FIFO queue into the detached segment-landing worker.
  segments: slates_rt::sync::Sender<QueuedSegment>,
  /// Dropped with [`SegmentPipeline`] so the worker skips starting landings for abandoned segments.
  _cancel: slates_rt::sync::Sender<()>,
}

/// Ordered FIFO async segment-landing pipeline overlapping up to [`SEGMENT_PIPELINE_DEPTH`]
/// buffered `slates-store` segment landings with multi-shard verification and segment preparation
/// (R2: zero `Arc`/locks, R3: bounded by fanout + `Admission`, cancel-safe on drop).
#[derive(Default)]
struct SegmentPipeline {
  /// Ordered submission channel and cancel sentinel into the single detached landing worker.
  in_tx: Option<PipelineTx>,
  /// Ordered completion channel delivering `(held, ok)` in exact FIFO submission order.
  out_rx: Option<slates_rt::sync::ChannelReceiver<(super::hg_run::HeldSegment, bool)>>,
  /// Metadata queue matching in-flight segments 1:1 in exact FIFO order.
  pending: VecDeque<InFlightSegment>,
  /// Total `section_charged` bytes across all currently in-flight segments.
  in_flight_bytes: u64,
}

/// Active push segment pipeline paired with its bounded active `based_later` file-base deferral
/// buffer (`DeferredFileBases`).
#[derive(Default)]
struct LandingPipe {
  /// Ordered FIFO async segment landing pipeline.
  queue: SegmentPipeline,
  /// Active `based_later` file bases deferred past `segment_let_go` until `last_on_base` commits.
  deferred: DeferredFileBases,
  /// Where the push's segments are cut.
  bounds: Option<super::hg_run::SegmentBounds>,
}

impl LandingPipe {
  /// Whether another segment of `resident` file-text bytes would keep more than one segment's bound of them in flight.
  fn past_resident_bound(&self, resident: u64) -> bool {
    let in_flight = self.queue.pending.iter().fold(resident, |sum, segment| {
      sum.saturating_add(segment.resident)
    });
    self
      .bounds
      .is_some_and(|bounds| in_flight > bounds.resident)
  }
}

impl SegmentPipeline {
  /// Whether no segments are currently in flight.
  fn is_empty(&self) -> bool {
    self.pending.is_empty()
  }

  /// Whether the FIFO pipeline reached [`SEGMENT_PIPELINE_DEPTH`].
  fn is_full(&self) -> bool {
    self.pending.len() >= SEGMENT_PIPELINE_DEPTH
  }

  /// Total held section bytes currently queued in flight.
  fn in_flight_bytes(&self) -> u64 {
    self.in_flight_bytes
  }

  /// Lazily spawns the single ordered detached segment-landing worker for `(disk, repository)`.
  fn ensure_worker(
    &mut self,
    disk: slates_store::owner::StoreHandle,
    repository: RepositoryId,
  ) -> Result<(), PushOutcome> {
    if self.in_tx.is_some() {
      return Ok(());
    }
    let Ok((in_tx, mut in_rx)) = slates_rt::sync::channel::<QueuedSegment>(SEGMENT_PIPELINE_DEPTH)
    else {
      return Err(PushOutcome::refused(&abort(UNLANDED.to_vec())));
    };
    let Ok((out_tx, out_rx)) = slates_rt::sync::channel(SEGMENT_PIPELINE_DEPTH) else {
      return Err(PushOutcome::refused(&abort(UNLANDED.to_vec())));
    };
    let Ok((cancel_tx, mut cancel_rx)) = slates_rt::sync::channel::<()>(1) else {
      return Err(PushOutcome::refused(&abort(UNLANDED.to_vec())));
    };
    let spawned = slates_rt::futures::spawn_detached(async move {
      run_segment_pipeline_worker(disk, repository, (&mut in_rx, &mut cancel_rx), out_tx).await;
    });
    if spawned.is_err() {
      return Err(PushOutcome::refused(&abort(UNLANDED.to_vec())));
    }
    self.in_tx = Some(PipelineTx {
      segments: in_tx,
      _cancel: cancel_tx,
    });
    self.out_rx = Some(out_rx);
    Ok(())
  }

  /// Enqueues one prepared, homed segment onto the ordered detached worker.
  fn push(
    &mut self,
    disk: slates_store::owner::StoreHandle,
    repository: RepositoryId,
    mut queued: QueuedSegment,
    meta: InFlightSegment,
  ) -> Result<(), PushOutcome> {
    if let Err(outcome) = self.ensure_worker(disk, repository) {
      release_orphan_held(&mut queued.held, true);
      return Err(outcome);
    }
    let Some(in_tx) = self.in_tx.as_ref() else {
      release_orphan_held(&mut queued.held, true);
      return Err(PushOutcome::refused(&abort(UNLANDED.to_vec())));
    };
    if let Err(err) = in_tx.segments.try_send(queued) {
      let mut queued = unpack_send_error(err);
      release_orphan_held(&mut queued.held, true);
      return Err(PushOutcome::refused(&abort(UNLANDED.to_vec())));
    }
    self.in_flight_bytes = self.in_flight_bytes.saturating_add(meta.section_charged);
    self.pending.push_back(meta);
    Ok(())
  }

  /// Pops the oldest pending metadata entry and subtracts its `section_charged` bytes.
  fn pop_front(&mut self) -> Option<InFlightSegment> {
    let meta = self.pending.pop_front()?;
    self.in_flight_bytes = self.in_flight_bytes.saturating_sub(meta.section_charged);
    Some(meta)
  }
}

impl Drop for SegmentPipeline {
  fn drop(&mut self) {
    // Drop `in_tx` (both segment sender and cancel sentinel) first so the detached worker skips
    // unstarted landings and accepts no further segments, then drain any already-delivered
    // `(held, ok)` completion from `out_rx` before closing it so an unread `(held, true)` never
    // orphans `C`/`P`/`T` rows in `slates-store`.
    drop(self.in_tx.take());
    if let Some(mut out_rx) = self.out_rx.take() {
      while let Ok(Some((mut held, ok))) = out_rx.try_recv() {
        release_orphan_held(&mut held, !ok);
        if ok
          && slates_rt::futures::spawn_detached(async move {
            held.forget().await;
          })
          .is_err()
        {
          let _ = crate::state::with_state(|state| {
            state.count(super::hg_run::RUN_ROWS_UNFORGOTTEN, 1);
          });
        }
      }
    }
  }
}

/// Extracts the returned payload from any `slates_rt::sync::SyncError`.
fn unpack_send_error<T>(err: slates_rt::sync::SyncError<T>) -> T {
  match err {
    slates_rt::sync::SyncError::Closed(value)
    | slates_rt::sync::SyncError::Full(value)
    | slates_rt::sync::SyncError::NotOnShardThread(value) => value,
  }
}

/// Cleans up a failed `out_tx.try_send` and any remaining queued segments when `SegmentPipeline` drops.
async fn drain_cancelled_pipeline_worker(
  err: slates_rt::sync::SyncError<(super::hg_run::HeldSegment, bool)>,
  in_rx: &mut slates_rt::sync::ChannelReceiver<QueuedSegment>,
) {
  let (mut held, ok) = unpack_send_error(err);
  release_orphan_held(&mut held, !ok);
  if ok {
    held.forget().await;
  }
  while let Ok(mut leftover) = in_rx.recv().await {
    release_orphan_held(&mut leftover.held, false);
  }
}

/// Detached FIFO worker executing [`land_held_buffered_with_parts`] in strict sequence order. If
/// the push drops before draining completions, skips landing unstarted segments, releases held
/// memory, and forgets only segments that actually landed (`ok == true`).
async fn run_segment_pipeline_worker(
  disk: slates_store::owner::StoreHandle,
  repository: RepositoryId,
  (in_rx, cancel_rx): (
    &mut slates_rt::sync::ChannelReceiver<QueuedSegment>,
    &mut slates_rt::sync::ChannelReceiver<()>,
  ),
  out_tx: slates_rt::sync::Sender<(super::hg_run::HeldSegment, bool)>,
) {
  while let Ok(QueuedSegment { mut held, parts }) = in_rx.recv().await {
    if !matches!(cancel_rx.try_recv(), Ok(None)) {
      release_orphan_held(&mut held, false);
      continue;
    }
    let ok = land_held_buffered_with_parts(&disk, repository, &held, parts)
      .await
      .is_ok();
    if let Err(err) = out_tx.try_send((held, ok)) {
      drain_cancelled_pipeline_worker(err, in_rx).await;
      return;
    }
  }
}

/// Settles one completed `(held, ok)` segment landing, unpinning and letting go of its file texts
/// in slices and returning both its `section_charged` and `charged` admission room.
async fn settle_flight_result(
  pending: InFlightSegment,
  landed: (super::hg_run::HeldSegment, bool),
  deferred: &mut DeferredFileBases,
  taking: &mut Taking,
  room: &mut Admission,
  run: &mut super::hg_run::Run,
) -> Option<Result<(), PushOutcome>> {
  room.give_back(pending.section_charged);
  let texts = (pending.contents, pending.resident);
  if let Err(outcome) = segment_settled(landed, texts, deferred, (taking, run)).await? {
    return Some(Err(outcome));
  }
  room.give_back(pending.charged);
  #[cfg(test)]
  super::hg_run::parked_for_a_crash(run).await;
  Some(Ok(()))
}

/// Awaits and settles the oldest in-flight segment in `pipeline`, keeping remote verify workers
/// fed and cooperatively stealing verify tail items while `slates-store` writes to disk.
async fn flush_oldest_segment(
  (pipeline, verify_pool): (&mut LandingPipe, &mut VerifyPool),
  taking: &mut Taking,
  room: &mut Admission,
  run: &mut super::hg_run::Run,
) -> Option<Result<(), PushOutcome>> {
  let Some(pending) = pipeline.queue.pop_front() else {
    return Some(Ok(()));
  };
  let Some(out_rx) = pipeline.queue.out_rx.as_mut() else {
    room.give_back(pending.section_charged);
    return Some(Err(PushOutcome::refused(&abort(UNLANDED.to_vec()))));
  };
  let recv_fut = core::pin::pin!(out_rx.recv());
  let Ok(result) = verify_pool
    .await_while_pumping_and_stealing(recv_fut, true)
    .await
  else {
    room.give_back(pending.section_charged);
    return Some(Err(PushOutcome::refused(&abort(UNLANDED.to_vec()))));
  };
  settle_flight_result(pending, result, &mut pipeline.deferred, taking, room, run).await
}

/// Awaits and settles every in-flight segment in `pipeline` in strict FIFO order.
async fn flush_all_segments(
  (pipeline, verify_pool): (&mut LandingPipe, &mut VerifyPool),
  taking: &mut Taking,
  room: &mut Admission,
  run: &mut super::hg_run::Run,
) -> Option<Result<(), PushOutcome>> {
  while !pipeline.queue.is_empty() {
    if let Err(outcome) = flush_oldest_segment((pipeline, verify_pool), taking, room, run).await? {
      return Some(Err(outcome));
    }
  }
  Some(Ok(()))
}

/// Awaits and settles every in-flight manifest/non-deferred segment directly on `SegmentPipeline`.
async fn flush_all_segments_queue(
  (queue, verify_pool): (&mut SegmentPipeline, &mut VerifyPool),
  taking: &mut Taking,
  room: &mut Admission,
  run: &mut super::hg_run::Run,
) -> Option<Result<(), PushOutcome>> {
  let mut empty_deferred = DeferredFileBases::default();
  while let Some(pending) = queue.pop_front() {
    let Some(out_rx) = queue.out_rx.as_mut() else {
      room.give_back(pending.section_charged);
      return Some(Err(PushOutcome::refused(&abort(UNLANDED.to_vec()))));
    };
    let recv_fut = core::pin::pin!(out_rx.recv());
    let Ok(result) = verify_pool
      .await_while_pumping_and_stealing(recv_fut, true)
      .await
    else {
      room.give_back(pending.section_charged);
      return Some(Err(PushOutcome::refused(&abort(UNLANDED.to_vec()))));
    };
    if let Err(outcome) =
      settle_flight_result(pending, result, &mut empty_deferred, taking, room, run).await?
    {
      return Some(Err(outcome));
    }
  }
  Some(Ok(()))
}

/// Non-blockingly settles every completed segment at the head of `pipeline` (`try_recv`), releasing
/// `ContentStore` texts, `HeldSegment` sections, and admission room without parking shard 0.
async fn flush_ready_segments(
  pipeline: &mut LandingPipe,
  taking: &mut Taking,
  room: &mut Admission,
  run: &mut super::hg_run::Run,
) -> Option<Result<(), PushOutcome>> {
  while !pipeline.queue.is_empty() {
    let ready = {
      let Some(out_rx) = pipeline.queue.out_rx.as_mut() else {
        return Some(Ok(()));
      };
      match out_rx.try_recv() {
        Ok(Some(result)) => Ok(result),
        Ok(None) => return Some(Ok(())),
        Err(_) => Err(()),
      }
    };
    let Some(pending) = pipeline.queue.pop_front() else {
      return Some(Ok(()));
    };
    let Ok(result) = ready else {
      room.give_back(pending.section_charged);
      return Some(Err(PushOutcome::refused(&abort(UNLANDED.to_vec()))));
    };
    if let Err(outcome) =
      settle_flight_result(pending, result, &mut pipeline.deferred, taking, room, run).await?
    {
      return Some(Err(outcome));
    }
  }
  Some(Ok(()))
}

/// Handles an intake step refusal: if in-flight segments hold admission room and the refusal is
/// `PastAdmission`, flushes in-flight segments first so their room returns; otherwise falls
/// through to [`retaken`].
async fn handle_step_refusal(
  repository: RepositoryId,
  (taking, refused): (&mut Taking, IntakeRefused),
  (room, admitted): (&mut Admission, &mut u64),
  (run, pipeline, verify_pool): (&mut super::hg_run::Run, &mut LandingPipe, &mut VerifyPool),
) -> Option<Result<(), PushOutcome>> {
  if !pipeline.queue.is_empty() && refused.past_admission().is_some() {
    return flush_all_segments((pipeline, verify_pool), taking, room, run).await;
  }
  retaken(repository, (taking, refused), (room, admitted)).await
}

/// Derived: interactive in-flight verification slice credits per remote worker shard while shard 0
/// is actively pumping and stealing (`2`: one executing plus one prefetched so workers never park
/// between slices while keeping dynamic rebalancing and shard-0 stealing responsive; R3).
const VERIFY_WORKER_CREDITS: usize = 2;

/// Derived: burst in-flight slice credits per remote worker shard (`8`, SplinterDB's target fanout
/// `engine-structure.md §4`), pre-loaded into each worker's bounded channel immediately before
/// synchronous owner-shard `apply_batch` and `segments_pipelined` phases so workers never drain
/// dry while shard 0 is applying rows or landing segments (R3).
const VERIFY_WORKER_BURST_CREDITS: usize = 8;

/// Derived: maximum batches queued concurrently inside [`VerifyPool`] (`2`: the active front batch
/// plus one deterministic speculative successor, matching `batch_limits`' `divisor = 2` so total
/// queued batch bytes fit strictly within one resident segment; R3).
const VERIFY_MAX_QUEUED_BATCHES: usize = 2;

/// Derived: interactive in-flight verification slices per parked `BulkPool` helper (`1`: saturates
/// every parked helper immediately while leaving inbox slots open for dynamic rebalancing,
/// concurrent zstd waves, and cooperative shard-0 stealing; R3).
const VERIFY_BULK_INTERACTIVE_CREDITS: usize = 1;

/// Derived: burst in-flight verification slices per parked `BulkPool` helper (matches
/// [`crate::bulk_pool::INBOX_SLOTS`], pre-loading every helper's inbox immediately before
/// synchronous owner-shard `apply_batch` / `segments_pipelined` phases; R3).
const VERIFY_BULK_BURST_CREDITS: usize = crate::bulk_pool::INBOX_SLOTS;

/// Shape: sentinel `worker_idx` in [`VerifySliceDone`] for completions returned from parked
/// `BulkPool` helper OS threads (outside `0..VerifyPool::workers.len()`).
const VERIFY_BULK_WORKER_IDX: usize = usize::MAX;

/// Pure derivation of the target byte weight for one dynamically-dispatched verification slice:
/// bounded by the machine's measured BLAKE3 throughput over `STEP_QUANTUM_CEILING_NS` so every
/// slice finishes inside one cooperative turn, and further capped to
/// `total_weight / (workers * VERIFY_WORKER_CREDITS)` so even smaller batches split into at least
/// `VERIFY_WORKER_CREDITS` balanced slices per remote worker without tail stragglers (R3).
fn compute_verify_slice_weight(quantum_slice: u64, total_weight: u64, workers: usize) -> u64 {
  let slots = u64::try_from(workers.max(1).saturating_mul(VERIFY_WORKER_CREDITS)).unwrap_or(1);
  let balanced = total_weight.checked_div(slots).unwrap_or(0).max(1);
  quantum_slice.max(1).min(balanced).max(1)
}

/// One byte-weighted verification slice dispatched to a persistent remote worker shard or parked
/// `BulkPool` helper.
struct VerifySlice {
  /// Monotonic batch identifier matching [`QueuedBatch::seq`]; slices from discarded speculative
  /// batches drain and drop cleanly without contaminating later batches.
  batch_seq: u64,
  /// Sum of [`BatchWork::weight`] across `items`, used for byte-weighted credit scheduling.
  weight: u64,
  /// Original changegroup-order item indices paired with their verification work units.
  items: Vec<(usize, slates_hg::push::intake::BatchWork)>,
}

/// Completed [`VerifySlice`] returned from a remote worker shard or parked `BulkPool` helper over
/// the shared completion ring.
struct VerifySliceDone {
  /// Index of the completing worker inside [`VerifyPool::workers`], or [`VERIFY_BULK_WORKER_IDX`]
  /// when completed by a parked `BulkPool` helper.
  worker_idx: usize,
  /// Monotonic batch identifier matching [`QueuedBatch::seq`].
  batch_seq: u64,
  /// Weight of the completed slice (subtracted from `worker.in_flight_weight`).
  weight: u64,
  /// Verified outputs paired with their original changegroup-order item indices.
  results: Vec<(usize, slates_hg::push::intake::BatchDone)>,
  /// Unrun items returned by [`BulkSliceGuard::drop`] if a parked helper stopped before executing
  /// the slice, allowing [`VerifyPool`] to re-queue them without losing work or hanging.
  aborted_items: Option<Vec<(usize, slates_hg::push::intake::BatchWork)>>,
}

/// Bounded channel handle and live credit accounting for one persistent remote worker shard.
struct VerifyWorkerSlot {
  /// Bounded FIFO work channel (`capacity = VERIFY_WORKER_BURST_CREDITS`).
  in_tx: slates_rt::sync::Sender<VerifySlice>,
  /// Number of slices currently sent to this worker whose completion has not yet been received
  /// (includes slices from discarded speculative batches so channel bounds never overflow).
  in_flight: usize,
  /// Sum of `weight` across currently in-flight slices on this worker.
  in_flight_weight: u64,
}

/// Reassembly buffer for one queued verification batch in exact changegroup item order.
struct QueuedBatch {
  /// Monotonic batch sequence id.
  seq: u64,
  /// Expected intake cursor for speculative batches (`None` for the opening batch).
  expected: Option<slates_hg::push::intake::NextBatchCursor>,
  /// Deterministic cursor for launching batch `k + 1` once `self` is queued or applied.
  next_cursor: Option<slates_hg::push::intake::NextBatchCursor>,
  /// Verified item slots in exact original item order `0..slots.len()`.
  slots: Vec<Option<slates_hg::push::intake::BatchDone>>,
  /// Remaining unverified item count (`0` when ready to pop and pass to `apply_batch`).
  remaining: usize,
  /// Whether this batch has already been counted in [`HG_PUSH_BULK_POOL_BATCHES`].
  counted_bulk_batch: bool,
}

impl QueuedBatch {
  /// Allocates an empty reassembly buffer for `len` items.
  fn new(
    seq: u64,
    len: usize,
    expected: Option<slates_hg::push::intake::NextBatchCursor>,
    next_cursor: Option<slates_hg::push::intake::NextBatchCursor>,
  ) -> Self {
    let mut slots = Vec::with_capacity(len);
    slots.resize_with(len, || None);
    Self {
      seq,
      expected,
      next_cursor,
      slots,
      remaining: len,
      counted_bulk_batch: false,
    }
  }

  /// Stores one verified output at its original changegroup index.
  fn place(&mut self, index: usize, done: slates_hg::push::intake::BatchDone) {
    if let Some(slot) = self.slots.get_mut(index)
      && slot.is_none()
    {
      *slot = Some(done);
      self.remaining = self.remaining.saturating_sub(1);
    }
  }

  /// Extracts all outputs in exact original changegroup order once `remaining == 0`.
  fn into_done(self) -> Option<Vec<slates_hg::push::intake::BatchDone>> {
    self.slots.into_iter().collect()
  }
}

/// Partitions `items` into byte-weighted LPT-ordered [`VerifySlice`]s: heaviest items are packed
/// at the front so remote workers launch expensive revisions first (eliminating tail stragglers),
/// while lighter items land at the back for fine-grained dynamic tail completion and cooperative
/// origin-shard work-stealing (R3).
fn slice_batch_lpt(
  batch_seq: u64,
  items: Vec<slates_hg::push::intake::BatchWork>,
  quantum_slice_bytes: u64,
  workers: usize,
) -> Vec<VerifySlice> {
  let mut weighted: Vec<(u64, usize, slates_hg::push::intake::BatchWork)> = items
    .into_iter()
    .enumerate()
    .map(|(index, item)| (item.weight(), index, item))
    .collect();
  let total_weight = weighted
    .iter()
    .fold(0u64, |acc, (weight, _, _)| acc.saturating_add(*weight));
  let target = compute_verify_slice_weight(quantum_slice_bytes, total_weight, workers);
  weighted.sort_unstable_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
  pack_weighted_slices(batch_seq, weighted, target)
}

/// Packs LPT-sorted `(weight, index, item)` entries into contiguous slices capped by `target`
/// (with at least one item per slice).
fn pack_weighted_slices(
  batch_seq: u64,
  weighted: Vec<(u64, usize, slates_hg::push::intake::BatchWork)>,
  target: u64,
) -> Vec<VerifySlice> {
  let mut slices = Vec::new();
  let mut current = Vec::new();
  let mut current_weight = 0u64;
  for (weight, index, item) in weighted {
    if !current.is_empty() && current_weight.saturating_add(weight) > target {
      slices.push(VerifySlice {
        batch_seq,
        weight: current_weight,
        items: core::mem::take(&mut current),
      });
      current_weight = 0;
    }
    current_weight = current_weight.saturating_add(weight);
    current.push((index, item));
  }
  if !current.is_empty() {
    slices.push(VerifySlice {
      batch_seq,
      weight: current_weight,
      items: current,
    });
  }
  slices
}

/// Derived cooperative step ceiling for persistent verify workers and origin-shard stealing:
/// bounded by both the runtime's `step_ceiling_ns()` and `STEP_QUANTUM_CEILING_NS` (half
/// `LOADED_LATENCY_BAR`, A-928) so back-to-back burst slices never hold a shard past a single
/// cooperative turn (R3, R9).
fn verify_worker_ceiling_ns(step_ceiling: Option<u64>, quantum_ns: u64) -> u64 {
  let cap = crate::config::STEP_QUANTUM_CEILING_NS;
  match step_ceiling {
    Some(0) | None => quantum_ns.min(cap),
    Some(step) => step.min(cap),
  }
}

/// Persistent cooperative pacing clock carried across consecutive ready slices in
/// [`run_verify_worker`] so back-to-back burst slices yield within [`verify_worker_ceiling_ns`].
struct VerifyWorkerPace {
  ceiling_ns: u64,
  ask_ns: u64,
  turn_began: u64,
  next_ask: u64,
}

impl VerifyWorkerPace {
  /// Initializes pacing state for the current shard thread.
  fn new(quantum_ns: u64) -> Self {
    let ceiling_ns = verify_worker_ceiling_ns(slates_rt::futures::step_ceiling_ns(), quantum_ns);
    let ask_ns = slates_rt::futures::wake_cost_ns()
      .unwrap_or(quantum_ns)
      .max(quantum_ns)
      .min(ceiling_ns);
    let now = slates_rt::futures::now_ns();
    Self {
      ceiling_ns,
      ask_ns,
      turn_began: now,
      next_ask: now.saturating_add(ask_ns),
    }
  }

  /// Resets the turn clock after yielding or waking from a parked `recv`.
  fn reset(&mut self) {
    let now = slates_rt::futures::now_ns();
    self.turn_began = now;
    self.next_ask = now.saturating_add(self.ask_ns);
  }

  /// Yields cooperatively if `ceiling_ns` elapsed or another task/client waits past `ask_ns`.
  async fn maybe_yield(&mut self) {
    let now = slates_rt::futures::now_ns();
    if should_yield_verify_worker(
      now,
      self.turn_began,
      self.ceiling_ns,
      &mut self.next_ask,
      self.ask_ns,
    ) {
      slates_rt::futures::yield_now().await;
      self.reset();
    }
  }
}

/// Executes one slice's items cooperatively under `pace`, yielding between items at `ceiling_ns`
/// or whenever another task/client waits past the derived pacing quantum (R9).
async fn run_verify_items_with_pace(
  items: Vec<(usize, slates_hg::push::intake::BatchWork)>,
  pace: &mut VerifyWorkerPace,
) -> Vec<(usize, slates_hg::push::intake::BatchDone)> {
  let mut out = Vec::with_capacity(items.len());
  let mut iter = items.into_iter().peekable();
  while let Some((index, item)) = iter.next() {
    out.push((index, slates_hg::push::intake::verify_batch_item(item)));
    if iter.peek().is_some() {
      pace.maybe_yield().await;
    }
  }
  out
}

/// Executes one slice's items cooperatively on the origin shard (1-shard R8 fallback).
async fn run_verify_items_paced(
  items: Vec<(usize, slates_hg::push::intake::BatchWork)>,
  quantum_ns: u64,
) -> Vec<(usize, slates_hg::push::intake::BatchDone)> {
  let mut pace = VerifyWorkerPace::new(quantum_ns);
  run_verify_items_with_pace(items, &mut pace).await
}

/// Evaluates cooperative yield condition for [`VerifyWorkerPace::maybe_yield`].
fn should_yield_verify_worker(
  now: u64,
  turn_began: u64,
  ceiling_ns: u64,
  next_ask: &mut u64,
  ask_ns: u64,
) -> bool {
  if now.saturating_sub(turn_began) >= ceiling_ns {
    return true;
  }
  if now < *next_ask {
    return false;
  }
  let waiting = slates_rt::futures::others_waiting();
  let after_ask = slates_rt::futures::now_ns();
  let ask_cost = after_ask.saturating_sub(now);
  *next_ask = after_ask.saturating_add(ask_ns.max(ask_cost));
  waiting
}

/// Persistent cooperative worker task running on one remote shard for the lifetime of a
/// [`VerifyPool`], draining slices strictly in FIFO order (eliminating inter-batch round-robin
/// yields and per-batch task spawns) while capping continuous un-yielded burst work to
/// [`verify_worker_ceiling_ns`] and exiting cleanly the instant either channel drops.
async fn run_verify_worker(
  worker_idx: usize,
  mut in_rx: slates_rt::sync::ChannelReceiver<VerifySlice>,
  out_tx: slates_rt::sync::Sender<VerifySliceDone>,
  quantum_ns: u64,
) {
  let mut pace = VerifyWorkerPace::new(quantum_ns);
  let mut processed_any = false;
  loop {
    let slice = match in_rx.try_recv() {
      Ok(Some(slice)) => {
        if processed_any {
          pace.maybe_yield().await;
        }
        slice
      }
      Ok(None) => {
        let Ok(slice) = in_rx.recv().await else {
          return;
        };
        pace.reset();
        slice
      }
      Err(_) => return,
    };
    let results = run_verify_items_with_pace(slice.items, &mut pace).await;
    processed_any = true;
    let done = VerifySliceDone {
      worker_idx,
      batch_seq: slice.batch_seq,
      weight: slice.weight,
      results,
      aborted_items: None,
    };
    if out_tx.try_send(done).is_err() {
      return;
    }
  }
}

/// Polls `fut` once without parking; returns `Some(output)` if already ready or `None` if pending.
async fn poll_once<F: core::future::Future + ?Sized>(
  mut fut: core::pin::Pin<&mut F>,
) -> Option<F::Output> {
  core::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
    core::task::Poll::Ready(out) => core::task::Poll::Ready(Some(out)),
    core::task::Poll::Pending => core::task::Poll::Ready(None),
  })
  .await
}

/// Outcome of polling both an awaited target future (segment landing or zstd wave) and the
/// shared remote-verify completion channel in one event-driven wait.
enum TargetOrWorker<T> {
  Target(T),
  Worker(Result<VerifySliceDone, slates_rt::sync::SyncError<()>>),
}

/// Polls `target` and `worker_rx.recv()` together in one task registration so shard 0 wakes
/// immediately on whichever finishes first with zero busy-spinning and zero lost wakeups.
async fn poll_target_or_worker<F: core::future::Future>(
  mut target: core::pin::Pin<&mut F>,
  worker_rx: &mut slates_rt::sync::ChannelReceiver<VerifySliceDone>,
) -> TargetOrWorker<F::Output> {
  core::future::poll_fn(|cx| {
    if let core::task::Poll::Ready(out) = target.as_mut().poll(cx) {
      return core::task::Poll::Ready(TargetOrWorker::Target(out));
    }
    let mut recv = worker_rx.recv();
    match core::pin::Pin::new(&mut recv).poll(cx) {
      core::task::Poll::Ready(msg) => core::task::Poll::Ready(TargetOrWorker::Worker(msg)),
      core::task::Poll::Pending => core::task::Poll::Pending,
    }
  })
  .await
}

/// Deduplicated remote worker shards (`!= origin`) in deterministic order.
fn remote_verify_shards(origin: u16, shards: &[u16]) -> Vec<u16> {
  let mut remote = Vec::with_capacity(shards.len());
  for &shard in shards {
    if shard != origin && !remote.contains(&shard) {
      remote.push(shard);
    }
  }
  remote
}

/// Spawns one persistent [`run_verify_worker`] task on remote `shard`, returning its bounded
/// credit slot on success or `None` on backpressure/channel capacity refusal.
fn spawn_verify_worker_slot(
  shard: u16,
  worker_idx: usize,
  out_tx: slates_rt::sync::Sender<VerifySliceDone>,
  quantum_ns: u64,
) -> Option<VerifyWorkerSlot> {
  let (in_tx, in_rx) = slates_rt::sync::channel::<VerifySlice>(VERIFY_WORKER_BURST_CREDITS).ok()?;
  let task = slates_rt::task::SpawnRequest::new(
    Box::pin(async move {
      run_verify_worker(worker_idx, in_rx, out_tx, quantum_ns).await;
    }),
    None,
  );
  if slates_rt::registry::send_control(shard, slates_rt::control::Control::Spawn(Box::new(task)))
    .is_err()
  {
    return None;
  }
  Some(VerifyWorkerSlot {
    in_tx,
    in_flight: 0,
    in_flight_weight: 0,
  })
}

/// RAII guard inside one parked `BulkPool` verification closure guaranteeing exact-once credit
/// accounting on `out_tx`: sends verified `results` on completion, returns the untouched
/// [`VerifySlice`] when `spawn_job` falls back inline on a shard thread, or reports
/// `aborted_items` if a helper drops the job unrun during shutdown (R2, cancellation-safe).
struct BulkSliceGuard {
  slice: Option<VerifySlice>,
  batch_seq: u64,
  weight: u64,
  out_tx: slates_rt::sync::Sender<VerifySliceDone>,
  armed: bool,
}

impl BulkSliceGuard {
  /// Wraps `slice` with its owning completion sender.
  fn new(slice: VerifySlice, out_tx: slates_rt::sync::Sender<VerifySliceDone>) -> Self {
    let batch_seq = slice.batch_seq;
    let weight = slice.weight;
    Self {
      slice: Some(slice),
      batch_seq,
      weight,
      out_tx,
      armed: true,
    }
  }

  /// Disarms the guard when `spawn_job` fell back inline on a shard thread, returning `slice`
  /// untouched for [`VerifyPool`] to keep queued without blocking shard 0.
  fn disarm_inline(mut self) -> Option<VerifySlice> {
    self.armed = false;
    self.slice.take()
  }

  /// Sends verified `results` to [`VerifyPool::out_rx`] and disarms the drop fallback.
  fn complete(mut self, results: Vec<(usize, slates_hg::push::intake::BatchDone)>) {
    self.armed = false;
    let _ = self.out_tx.try_send(VerifySliceDone {
      worker_idx: VERIFY_BULK_WORKER_IDX,
      batch_seq: self.batch_seq,
      weight: self.weight,
      results,
      aborted_items: None,
    });
  }
}

impl Drop for BulkSliceGuard {
  fn drop(&mut self) {
    if !self.armed {
      return;
    }
    self.armed = false;
    let aborted_items = self.slice.take().map(|slice| slice.items);
    let _ = self.out_tx.try_send(VerifySliceDone {
      worker_idx: VERIFY_BULK_WORKER_IDX,
      batch_seq: self.batch_seq,
      weight: self.weight,
      results: Vec::new(),
      aborted_items,
    });
  }
}

/// Executes one [`VerifySlice`] on a parked `BulkPool` helper OS thread, returning `Some(slice)`
/// untouched if `spawn_job` transiently fell back inline onto a shard thread.
fn run_bulk_verify_slice(mut guard: BulkSliceGuard) -> Option<VerifySlice> {
  if slates_rt::registry::current_shard().is_some() {
    return guard.disarm_inline();
  }
  let slice = guard.slice.take()?;
  let mut results = Vec::with_capacity(slice.items.len());
  for (index, item) in slice.items {
    results.push((index, slates_hg::push::intake::verify_batch_item(item)));
  }
  guard.complete(results);
  None
}

/// Non-blockingly submits one [`VerifySlice`] onto `BulkPool`. Returns `Ok(())` when offloaded to
/// a parked helper OS thread (dropping `JobHandle` so unrun shutdown triggers [`BulkSliceGuard`]
/// immediately and wakes `out_rx`), or `Err(slice)` untouched if every helper inbox is full.
fn dispatch_one_bulk_slice(
  slice: VerifySlice,
  out_tx: slates_rt::sync::Sender<VerifySliceDone>,
) -> Result<(), VerifySlice> {
  let guard = BulkSliceGuard::new(slice, out_tx);
  let mut handle = crate::bulk_pool::spawn_job(move || run_bulk_verify_slice(guard));
  if handle.is_offloaded() {
    return Ok(());
  }
  match handle.try_recv() {
    Ok(Some(Some(returned))) => Err(returned),
    _ => Ok(()),
  }
}

/// Persistent per-push multi-worker verification pool spanning parked `BulkPool` helpers and
/// remote worker shards with byte-weighted multi-credit dispatch and cooperative origin-shard
/// work-stealing (§4.17.3, `W12-A1b`, R2, R3, R8, R9).
///
/// Dispatches verification slices onto available parked `BulkPool` helpers first and remote shards
/// next over bounded channels so every compute core stays saturated without extra spinning
/// threads. While shard 0 waits for completions (or an in-flight `SegmentPipeline` / zstd chunk
/// wave), it pumps completions, refills idle workers, and cooperatively steals tail items (capped
/// at `quantum_slice_bytes` per item) strictly within `verify_worker_ceiling_ns` while
/// `!others_waiting()`. Dropping `VerifyPool` drops all channels cleanly with zero leaks or hung
/// tasks.
#[derive(Default)]
struct VerifyPool {
  /// Persistent remote worker slots (empty on 1-shard daemons, R8).
  workers: Vec<VerifyWorkerSlot>,
  /// Available parked `BulkPool` helper count (`0` when `BulkPool` is disabled or off-shard).
  bulk_slots: usize,
  /// Slices currently in flight across parked `BulkPool` helpers.
  bulk_in_flight: usize,
  /// Shared completion sender cloned into `BulkPool` jobs (`None` when zero workers exist).
  out_tx: Option<slates_rt::sync::Sender<VerifySliceDone>>,
  /// Shared bounded completion channel (`capacity = remote_cap + bulk_cap`).
  out_rx: Option<slates_rt::sync::ChannelReceiver<VerifySliceDone>>,
  /// Whether `workers` / `bulk_slots` have already been initialized for this push.
  initialized: bool,
  /// Active batches in exact changegroup order (front = next batch to apply; at most 2 queued).
  batches: VecDeque<QueuedBatch>,
  /// Pending un-dispatched slices ordered front-to-back: older batch before newer batch, and
  /// within each batch LPT-heaviest slices at the front with lightest items at the back.
  pending_slices: VecDeque<VerifySlice>,
  /// Next monotonic batch sequence number.
  next_seq: u64,
  /// Derived cooperative pacing quantum snapshot for workers and local fallback.
  quantum_ns: u64,
  /// Derived target slice weight from `archive_slice_bytes_within(STEP_QUANTUM_CEILING_NS)`.
  quantum_slice_bytes: u64,
}

impl VerifyPool {
  /// Allocates the shared bounded completion channel and spawns persistent remote shard tasks.
  fn init_worker_channels(&mut self, remote: Vec<u16>, bulk_slots: usize, quantum_ns: u64) {
    let out_cap = remote
      .len()
      .saturating_mul(VERIFY_WORKER_BURST_CREDITS)
      .saturating_add(bulk_slots.saturating_mul(VERIFY_BULK_BURST_CREDITS))
      .max(1);
    let out_waiters = remote.len().saturating_add(bulk_slots).max(1);
    let Ok((out_tx, out_rx)) =
      slates_rt::sync::channel_with::<VerifySliceDone>(out_cap, out_waiters)
    else {
      return;
    };
    for shard in remote {
      let worker_idx = self.workers.len();
      if let Some(slot) = spawn_verify_worker_slot(shard, worker_idx, out_tx.clone(), quantum_ns) {
        self.workers.push(slot);
      }
    }
    self.bulk_slots = bulk_slots;
    if self.has_remote_workers() {
      self.out_tx = (bulk_slots > 0).then_some(out_tx);
      self.out_rx = Some(out_rx);
    }
  }

  /// Lazily spawns one persistent worker per remote shard and binds parked `BulkPool` capacity
  /// using the current shard's topology. Degenerates cleanly to local inline execution only when
  /// both remote shards and parked `BulkPool` helpers are absent (R8).
  fn ensure_workers(&mut self) {
    if self.initialized {
      return;
    }
    self.initialized = true;
    let Some((origin, shards, quantum_ns, quantum_slice_bytes)) =
      crate::state::with_state(|state| {
        (
          state.shard,
          state.shards.clone(),
          hg_remote_quantum(state),
          state
            .config
            .archive_slice_bytes_within(crate::config::STEP_QUANTUM_CEILING_NS)
            .max(1),
        )
      })
    else {
      return;
    };
    self.quantum_ns = quantum_ns;
    self.quantum_slice_bytes = quantum_slice_bytes;
    let remote = remote_verify_shards(origin, &shards);
    let bulk_slots = if slates_rt::registry::current_shard().is_some() {
      crate::bulk_pool::worker_count()
    } else {
      0
    };
    if remote.is_empty() && bulk_slots == 0 {
      return;
    }
    self.init_worker_channels(remote, bulk_slots, quantum_ns);
  }

  /// Total parallel verification workers across remote shards and parked `BulkPool` helpers.
  fn total_workers(&self) -> usize {
    self.workers.len().saturating_add(self.bulk_slots)
  }

  /// Whether this pool has active parallel workers (remote shards or parked `BulkPool` helpers).
  fn has_remote_workers(&self) -> bool {
    self.total_workers() > 0
  }

  /// Total slices currently in flight across all remote shards and parked `BulkPool` helpers.
  fn total_in_flight(&self) -> usize {
    self
      .workers
      .iter()
      .fold(self.bulk_in_flight, |acc, worker| {
        acc.saturating_add(worker.in_flight)
      })
  }

  /// Whether the front queued batch has received every item's verified output.
  fn front_is_ready(&self) -> bool {
    self
      .batches
      .front()
      .is_some_and(|batch| batch.remaining == 0)
  }

  /// Expected cursor of the front queued batch (if speculative).
  fn front_expected(&self) -> Option<&slates_hg::push::intake::NextBatchCursor> {
    self
      .batches
      .front()
      .and_then(|batch| batch.expected.as_ref())
  }

  /// Takes the continuation cursor of the front queued batch so batch `k + 1` launches once.
  fn take_front_next_cursor(&mut self) -> Option<slates_hg::push::intake::NextBatchCursor> {
    self
      .batches
      .front_mut()
      .and_then(|batch| batch.next_cursor.take())
  }

  /// Enqueues `batch` in exact changegroup order, slicing it LPT-first and pumping workers.
  fn enqueue_batch(
    &mut self,
    items: Vec<slates_hg::push::intake::BatchWork>,
    expected: Option<slates_hg::push::intake::NextBatchCursor>,
    next_cursor: Option<slates_hg::push::intake::NextBatchCursor>,
  ) {
    self.ensure_workers();
    let seq = self.next_seq;
    self.next_seq = self.next_seq.saturating_add(1);
    let batch = QueuedBatch::new(seq, items.len(), expected, next_cursor);
    self.batches.push_back(batch);
    if !self.has_remote_workers() {
      let indexed = items.into_iter().enumerate().collect();
      self.pending_slices.push_back(VerifySlice {
        batch_seq: seq,
        weight: 0,
        items: indexed,
      });
      return;
    }
    let slices = slice_batch_lpt(seq, items, self.quantum_slice_bytes, self.total_workers());
    self.pending_slices.extend(slices);
    let _ = self.pump();
  }

  /// Updates worker credit tracking for `done` and re-queues any aborted `BulkPool` items,
  /// returning `true` when `done` carried aborted items with no verified results.
  fn release_worker_credit(&mut self, done: &mut VerifySliceDone) -> bool {
    if done.worker_idx == VERIFY_BULK_WORKER_IDX {
      self.bulk_in_flight = self.bulk_in_flight.saturating_sub(1);
      if let Some(items) = done.aborted_items.take() {
        if self.batches.iter().any(|batch| batch.seq == done.batch_seq) {
          let pos = self
            .pending_slices
            .partition_point(|slice| slice.batch_seq < done.batch_seq);
          self.pending_slices.insert(
            pos,
            VerifySlice {
              batch_seq: done.batch_seq,
              weight: done.weight,
              items,
            },
          );
        }
        return true;
      }
      return false;
    }
    if let Some(worker) = self.workers.get_mut(done.worker_idx) {
      worker.in_flight = worker.in_flight.saturating_sub(1);
      worker.in_flight_weight = worker.in_flight_weight.saturating_sub(done.weight);
    }
    false
  }

  /// Records one completed or aborted slice, decrementing worker credits even if the batch was
  /// discarded so bounded channel invariants stay exact across speculative discards.
  fn apply_worker_done(&mut self, mut done: VerifySliceDone) {
    if self.release_worker_credit(&mut done) {
      return;
    }
    if let Some(batch) = self
      .batches
      .iter_mut()
      .find(|batch| batch.seq == done.batch_seq)
    {
      for (index, item) in done.results {
        batch.place(index, item);
      }
    }
  }

  /// Returns the index of the byte-lightest remote worker with free credit below `credit_cap`.
  fn lightest_free_worker(&self, credit_cap: usize) -> Option<usize> {
    self
      .workers
      .iter()
      .enumerate()
      .filter(|(_, worker)| worker.in_flight < credit_cap)
      .min_by_key(|(idx, worker)| (worker.in_flight_weight, worker.in_flight, *idx))
      .map(|(idx, _)| idx)
  }

  /// Non-blockingly drains all completed slices and refills every idle worker up to interactive
  /// credits. Returns `false` only if the completion channel closed.
  fn pump(&mut self) -> bool {
    self.pump_with_cap(VERIFY_WORKER_CREDITS, VERIFY_BULK_INTERACTIVE_CREDITS)
  }

  /// Non-blockingly drains completions and burst-feeds parked `BulkPool` helpers and remote shards
  /// immediately before synchronous owner-shard `apply_batch` / `segments_pipelined` phases so
  /// workers never run dry while shard 0 is applying rows.
  fn pump_burst(&mut self) -> bool {
    self.pump_with_cap(VERIFY_WORKER_BURST_CREDITS, VERIFY_BULK_BURST_CREDITS)
  }

  /// Drains completed slices and dispatches pending slices up to `(remote_cap, bulk_cap)`.
  fn pump_with_cap(&mut self, remote_cap: usize, bulk_cap: usize) -> bool {
    if !self.drain_ready_completions() {
      return false;
    }
    self.dispatch_ready_slices(remote_cap, bulk_cap)
  }

  /// Drains all currently queued completions from `self.out_rx` without parking. Returns `false`
  /// when `out_rx` has closed while parallel workers exist so `pump()` fails fast instead of
  /// wasting a shard-0 steal turn.
  fn drain_ready_completions(&mut self) -> bool {
    loop {
      let Some(out_rx) = self.out_rx.as_mut() else {
        return !self.has_remote_workers();
      };
      match out_rx.try_recv() {
        Ok(Some(done)) => self.apply_worker_done(done),
        Ok(None) => return true,
        Err(_) => {
          self.out_rx = None;
          return false;
        }
      }
    }
  }

  /// Marks `batch_seq` as having dispatched work onto `BulkPool`, returning `true` once per batch.
  fn mark_bulk_batch(&mut self, batch_seq: u64) -> bool {
    let Some(batch) = self.batches.iter_mut().find(|batch| batch.seq == batch_seq) else {
      return false;
    };
    if batch.counted_bulk_batch {
      return false;
    }
    batch.counted_bulk_batch = true;
    true
  }

  /// Non-blockingly offloads pending slices onto parked `BulkPool` helpers up to
  /// `bulk_slots * bulk_cap`, returning `(offloaded_slices, newly_counted_batches)`.
  fn dispatch_bulk_slices(&mut self, bulk_cap: usize) -> (u64, u64) {
    let max_bulk = self.bulk_slots.saturating_mul(bulk_cap);
    let Some(out_tx) = self.out_tx.clone() else {
      return (0, 0);
    };
    let mut slices: u64 = 0;
    let mut batches: u64 = 0;
    while self.bulk_in_flight < max_bulk {
      let Some(slice) = self.pending_slices.pop_front() else {
        break;
      };
      let batch_seq = slice.batch_seq;
      match dispatch_one_bulk_slice(slice, out_tx.clone()) {
        Ok(()) => {
          self.bulk_in_flight = self.bulk_in_flight.saturating_add(1);
          slices = slices.saturating_add(1);
          if self.mark_bulk_batch(batch_seq) {
            batches = batches.saturating_add(1);
          }
        }
        Err(returned) => {
          self.pending_slices.push_front(returned);
          break;
        }
      }
    }
    (slices, batches)
  }

  /// Sends pending slices to byte-lightest remote shards with available credit below `remote_cap`.
  fn dispatch_remote_slices(&mut self, remote_cap: usize) -> Result<u64, ()> {
    let mut dispatched: u64 = 0;
    while let Some(worker_idx) = self.lightest_free_worker(remote_cap) {
      let Some(slice) = self.pending_slices.pop_front() else {
        break;
      };
      let weight = slice.weight;
      let Some(worker) = self.workers.get_mut(worker_idx) else {
        self.pending_slices.push_front(slice);
        break;
      };
      match worker.in_tx.try_send(slice) {
        Ok(()) => {
          worker.in_flight = worker.in_flight.saturating_add(1);
          worker.in_flight_weight = worker.in_flight_weight.saturating_add(weight);
          dispatched = dispatched.saturating_add(1);
        }
        Err(err) => {
          let closed = matches!(err, slates_rt::sync::SyncError::Closed(_));
          self.pending_slices.push_front(unpack_send_error(err));
          if closed {
            return Err(());
          }
          break;
        }
      }
    }
    Ok(dispatched)
  }

  /// Sends pending slices first to parked `BulkPool` helpers and then to remote shards with
  /// available credit, recording non-vacuity telemetry counters.
  fn dispatch_ready_slices(&mut self, remote_cap: usize, bulk_cap: usize) -> bool {
    let (bulk_slices, bulk_batches) = self.dispatch_bulk_slices(bulk_cap);
    let Ok(remote_slices) = self.dispatch_remote_slices(remote_cap) else {
      return false;
    };
    if bulk_slices > 0 || remote_slices > 0 {
      let _ = crate::state::with_state(|state| {
        if bulk_slices > 0 {
          state.count(HG_PUSH_BULK_POOL_SLICES, bulk_slices);
        }
        if bulk_batches > 0 {
          state.count(HG_PUSH_BULK_POOL_BATCHES, bulk_batches);
        }
        if remote_slices > 0 {
          state.count(crate::xshard::COMPUTE_SCATTER_REMOTE_CHUNKS, remote_slices);
        }
      });
    }
    true
  }

  /// Drops all queued batches and un-dispatched slices (counting speculative discards in
  /// [`HG_PUSH_DISCARDED_BATCHES`]), keeping remote worker credit tracking intact for any
  /// already-in-flight slices that will still arrive on `out_rx`.
  fn discard_all_and_count(&mut self) {
    let discarded = self
      .batches
      .drain(..)
      .filter(|batch| batch.expected.is_some())
      .count();
    self.pending_slices.clear();
    if discarded > 0 {
      let count = u64::try_from(discarded).unwrap_or(u64::MAX);
      let _ = crate::state::with_state(|state| state.count(HG_PUSH_DISCARDED_BATCHES, count));
    }
  }
}

/// Why one cooperative shard-0 stealing turn ended in [`VerifyPool::steal_front_turn`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StealStop {
  /// No stealable items remained (or the front batch became ready).
  Exhausted,
  /// Hit the shard's cooperative step ceiling after stealing at least one item.
  HitCeiling,
  /// Another task or client is waiting on this shard; park on remote completions instead of spinning.
  OthersWaiting,
}

impl VerifyPool {
  /// Whether `slice`'s tail item fits within `self.quantum_slice_bytes` so shard 0 can steal it
  /// without stalling past `STEP_QUANTUM_CEILING_NS` / `LOADED_LATENCY_BAR` (R9).
  fn slice_tail_stealable(&self, slice: &VerifySlice) -> bool {
    slice
      .items
      .last()
      .is_some_and(|(_, work)| work.weight() <= self.quantum_slice_bytes)
  }

  /// Index of the stealable slice inside `self.pending_slices`, preferring the tail of the front
  /// batch first and otherwise stealing from the back of the next batch only while strictly more
  /// than `workers.len() * VERIFY_WORKER_CREDITS` slices remain pending so remote workers stay
  /// fully fed across the upcoming `apply_batch` / `segments_pipelined` phase. Skips items heavier
  /// than `self.quantum_slice_bytes` so multi-quantum revisions run only on remote worker shards.
  fn stealable_slice_pos(&self) -> Option<usize> {
    let front_seq = self.batches.front()?.seq;
    if let Some(front_pos) = self
      .pending_slices
      .iter()
      .rposition(|slice| slice.batch_seq == front_seq && self.slice_tail_stealable(slice))
    {
      return Some(front_pos);
    }
    let reserve = self
      .workers
      .len()
      .saturating_mul(VERIFY_WORKER_CREDITS)
      .saturating_add(
        self
          .bulk_slots
          .saturating_mul(VERIFY_BULK_INTERACTIVE_CREDITS),
      );
    if self.pending_slices.len() > reserve {
      return self.pending_slices.len().checked_sub(1).filter(|&pos| {
        self
          .pending_slices
          .get(pos)
          .is_some_and(|slice| self.slice_tail_stealable(slice))
      });
    }
    None
  }

  /// Pops one single item fitting within `self.quantum_slice_bytes` from the back of the chosen
  /// stealable slice.
  fn pop_stealable_item(&mut self) -> Option<(u64, usize, slates_hg::push::intake::BatchWork)> {
    let pos = self.stealable_slice_pos()?;
    let cap = self.quantum_slice_bytes;
    let slice = self.pending_slices.get_mut(pos)?;
    if !slice
      .items
      .last()
      .is_some_and(|(_, work)| work.weight() <= cap)
    {
      return None;
    }
    let (index, work) = slice.items.pop()?;
    let batch_seq = slice.batch_seq;
    slice.weight = slice.weight.saturating_sub(work.weight());
    if slice.items.is_empty() {
      self.pending_slices.remove(pos);
    }
    Some((batch_seq, index, work))
  }

  /// Cooperatively steals and verifies one single item on shard 0, placing its result directly
  /// into its owning [`QueuedBatch`].
  fn steal_one_item(&mut self) -> bool {
    let Some((batch_seq, index, work)) = self.pop_stealable_item() else {
      return false;
    };
    let done = slates_hg::push::intake::verify_batch_item(work);
    if let Some(batch) = self.batches.iter_mut().find(|batch| batch.seq == batch_seq) {
      batch.place(index, done);
    }
    true
  }

  /// Runs one cooperative shard-0 stealing turn bounded by `ceiling_ns` and `!waiting()`, pumping
  /// remote workers after every single stolen item and stopping immediately once `front_is_ready`.
  /// Returns `Some((stolen_items, stop_reason))`, or `None` if remote workers closed.
  fn steal_front_turn(
    &mut self,
    ceiling_ns: u64,
    now: impl Fn() -> u64,
    waiting: impl Fn() -> bool,
  ) -> Option<(u64, StealStop)> {
    let began = now();
    let mut stolen = 0u64;
    while self.stealable_slice_pos().is_some() {
      if waiting() {
        return Some((stolen, StealStop::OthersWaiting));
      }
      if !self.steal_one_item() {
        break;
      }
      stolen = stolen.saturating_add(1);
      if !self.pump() {
        return None;
      }
      if self.front_is_ready() {
        return Some((stolen, StealStop::Exhausted));
      }
      if now().saturating_sub(began) >= ceiling_ns {
        return Some((stolen, StealStop::HitCeiling));
      }
    }
    Some((stolen, StealStop::Exhausted))
  }

  /// Runs one shard-0 stealing turn and records non-vacuity [`HG_PUSH_ORIGIN_STOLEN_ITEMS`].
  fn try_steal_front(&mut self, ceiling_ns: u64) -> Option<StealStop> {
    let (stolen, stop) = self.steal_front_turn(
      ceiling_ns,
      slates_rt::futures::now_ns,
      slates_rt::futures::others_waiting,
    )?;
    Self::record_stolen(stolen);
    Some(stop)
  }

  /// Records non-vacuity [`HG_PUSH_ORIGIN_STOLEN_ITEMS`] when `stolen > 0`.
  fn record_stolen(stolen: u64) {
    if stolen > 0 {
      let _ = crate::state::with_state(|state| state.count(HG_PUSH_ORIGIN_STOLEN_ITEMS, stolen));
    }
  }

  /// Pops the completed front batch and returns its verified items in exact original order.
  fn pop_front_done(&mut self) -> Option<Vec<slates_hg::push::intake::BatchDone>> {
    self.batches.pop_front()?.into_done()
  }

  /// Awaits one remote worker completion event on `self.out_rx` (guarded against deadlocks when
  /// zero slices are in flight).
  async fn await_one_completion(&mut self) -> bool {
    if self.total_in_flight() == 0 {
      return false;
    }
    let Some(out_rx) = self.out_rx.as_mut() else {
      return false;
    };
    let Ok(done) = out_rx.recv().await else {
      self.out_rx = None;
      return false;
    };
    self.apply_worker_done(done);
    true
  }

  /// Executes the front batch cooperatively on shard 0 (1-shard R8 mode or backpressure fallback)
  /// and records [`HG_PUSH_ORIGIN_VERIFY_ITEMS`].
  async fn finish_front_local(&mut self) -> Option<Vec<slates_hg::push::intake::BatchDone>> {
    let front_seq = self.batches.front()?.seq;
    let mut local_items = Vec::new();
    let mut remaining = VecDeque::with_capacity(self.pending_slices.len());
    while let Some(slice) = self.pending_slices.pop_front() {
      if slice.batch_seq == front_seq {
        local_items.extend(slice.items);
      } else {
        remaining.push_back(slice);
      }
    }
    self.pending_slices = remaining;
    let count = u64::try_from(local_items.len()).unwrap_or(u64::MAX);
    if count > 0 {
      let _ = crate::state::with_state(|state| state.count(HG_PUSH_ORIGIN_VERIFY_ITEMS, count));
    }
    let results = run_verify_items_paced(local_items, self.quantum_ns).await;
    if let Some(batch) = self.batches.front_mut() {
      for (index, done) in results {
        batch.place(index, done);
      }
    }
    self.pop_front_done()
  }

  /// Runs one cooperative steal step for [`Self::await_front_batch`], returning `Some(true)` if
  /// the caller should immediately re-pump (front became ready or yielded after hitting ceiling),
  /// `Some(false)` to park on completions, or `None` if remote channels closed.
  async fn steal_turn_for_front(&mut self, ceiling_ns: u64) -> Option<bool> {
    if self.stealable_slice_pos().is_none() {
      return Some(false);
    }
    let stop = self.try_steal_front(ceiling_ns)?;
    if self.front_is_ready() {
      return Some(true);
    }
    if matches!(stop, StealStop::HitCeiling) {
      slates_rt::futures::yield_now().await;
      return Some(true);
    }
    Some(false)
  }

  /// Awaits the front batch in exact changegroup order while keeping remote workers continuously
  /// fed and cooperatively stealing small tail items on shard 0 strictly within
  /// [`verify_worker_ceiling_ns`] whenever `!others_waiting()`. Parks event-driven on
  /// `await_one_completion()` whenever another task waits (`StealStop::OthersWaiting`) or no
  /// stealable items remain (`StealStop::Exhausted`).
  async fn await_front_batch(
    &mut self,
    allow_steal: bool,
  ) -> Option<Vec<slates_hg::push::intake::BatchDone>> {
    if !self.has_remote_workers() {
      return self.finish_front_local().await;
    }
    let ceiling_ns =
      verify_worker_ceiling_ns(slates_rt::futures::step_ceiling_ns(), self.quantum_ns);
    loop {
      if !self.pump() {
        return None;
      }
      if self.front_is_ready() {
        return self.pop_front_done();
      }
      if allow_steal && self.steal_turn_for_front(ceiling_ns).await? {
        continue;
      }
      if self.total_in_flight() == 0 {
        return self.finish_front_local().await;
      }
      if !self.await_one_completion().await {
        return None;
      }
    }
  }

  /// Records `stolen` items and, when `stolen > 0`, yields once before re-polling `target`.
  /// When `stolen == 0`, skips `yield_now()` and returns `None` directly so the caller parks in
  /// `poll_target_or_worker().await` instead of spinning.
  async fn yield_after_steal<F: core::future::Future>(
    target: core::pin::Pin<&mut F>,
    stolen: u64,
  ) -> Option<F::Output> {
    if stolen == 0 {
      return None;
    }
    Self::record_stolen(stolen);
    slates_rt::futures::yield_now().await;
    poll_once(target).await
  }

  /// Runs one cooperative stealing pass while `target` remains pending, returning `Some(output)`
  /// the instant `target` resolves, or `None` once no stealable work remains or `ceiling_ns` /
  /// `others_waiting()` stops stealing.
  async fn steal_while_target_pending<F: core::future::Future>(
    &mut self,
    mut target: core::pin::Pin<&mut F>,
    ceiling_ns: u64,
  ) -> Option<F::Output> {
    let began = slates_rt::futures::now_ns();
    let mut stolen = 0u64;
    while self.stealable_slice_pos().is_some() {
      if slates_rt::futures::others_waiting() {
        return Self::yield_after_steal(target.as_mut(), stolen).await;
      }
      if !self.steal_one_item() {
        break;
      }
      stolen = stolen.saturating_add(1);
      let _ = self.pump();
      if let Some(out) = poll_once(target.as_mut()).await {
        Self::record_stolen(stolen);
        return Some(out);
      }
      if slates_rt::futures::now_ns().saturating_sub(began) >= ceiling_ns {
        return Self::yield_after_steal(target.as_mut(), stolen).await;
      }
    }
    Self::record_stolen(stolen);
    None
  }

  /// Awaits one event from either `target` or `self.out_rx`, returning `Some(output)` if `target`
  /// completes or no live worker completions remain in flight, or `None` after applying one worker
  /// completion so the caller loops to pump and refill workers.
  async fn await_target_or_worker_step<F: core::future::Future>(
    &mut self,
    mut target: core::pin::Pin<&mut F>,
  ) -> Option<F::Output> {
    if self.total_in_flight() == 0 {
      return Some(target.await);
    }
    let Some(out_rx) = self.out_rx.as_mut() else {
      return Some(target.await);
    };
    match poll_target_or_worker(target.as_mut(), out_rx).await {
      TargetOrWorker::Target(out) => Some(out),
      TargetOrWorker::Worker(Ok(done)) => {
        self.apply_worker_done(done);
        None
      }
      TargetOrWorker::Worker(Err(_)) => {
        self.out_rx = None;
        Some(target.await)
      }
    }
  }

  /// Awaits `target` (e.g. `SegmentPipeline` store landing or remote zstd chunk wave) while
  /// keeping remote verify workers fed via dual event-driven polling and cooperatively stealing
  /// tail verify items on shard 0 strictly within [`verify_worker_ceiling_ns`].
  async fn await_while_pumping_and_stealing<F: core::future::Future>(
    &mut self,
    mut target: core::pin::Pin<&mut F>,
    allow_steal: bool,
  ) -> F::Output {
    if !self.has_remote_workers() {
      return target.await;
    }
    let ceiling_ns =
      verify_worker_ceiling_ns(slates_rt::futures::step_ceiling_ns(), self.quantum_ns);
    loop {
      if !self.pump() {
        return target.await;
      }
      if let Some(out) = poll_once(target.as_mut()).await {
        return out;
      }
      if allow_steal
        && self.stealable_slice_pos().is_some()
        && let Some(out) = self
          .steal_while_target_pending(target.as_mut(), ceiling_ns)
          .await
      {
        return out;
      }
      if let Some(out) = self.await_target_or_worker_step(target.as_mut()).await {
        return out;
      }
    }
  }
}

/// Resolves a [`slates_hg::push::intake::PreparedBatch`] into ready [`BatchWork`] items, executing
/// multi-subchain mpatch delta composition in parallel across `BulkPool` workers (while keeping
/// `verify_pool` pumped/stolen) and falling back inline when `BulkPool` has zero workers (R8).
async fn resolve_prepared_batch(
  prepared: slates_hg::push::intake::PreparedBatch,
  verify_pool: &mut VerifyPool,
) -> Option<
  Option<(
    Vec<slates_hg::push::intake::BatchWork>,
    Option<slates_hg::push::intake::NextBatchCursor>,
  )>,
> {
  match prepared {
    slates_hg::push::intake::PreparedBatch::Ready(batch, cursor) => Some(Some((batch, cursor))),
    slates_hg::push::intake::PreparedBatch::Compose(plan) => {
      let tasks = plan.take_compose_tasks();
      if tasks.is_empty() {
        return Some(plan.finish(Vec::new()));
      }
      let bulk_workers = crate::bulk_pool::worker_count();
      if bulk_workers > 0 {
        let compose_fut = core::pin::pin!(crate::bulk_pool::run_batch(
          tasks,
          slates_hg::push::intake::run_compose_task,
        ));
        let done = verify_pool
          .await_while_pumping_and_stealing(compose_fut, true)
          .await;
        return Some(plan.finish(done));
      }
      let mut done = Vec::with_capacity(tasks.len());
      for task in tasks {
        done.push(slates_hg::push::intake::run_compose_task(task));
        slates_rt::futures::yield_now().await;
      }
      Some(plan.finish(done))
    }
  }
}

/// Deterministically prepares and enqueues batch `k + 1` onto `verify_pool` (composing sub-chain
/// deltas in parallel on `BulkPool` when needed) so remote worker shards stay continuously
/// saturated across owner-shard `apply_batch`, LSM merges, and `segments_pipelined` (R8: skipped
/// on single-shard daemons).
async fn enqueue_pipelined_next(
  verify_pool: &mut VerifyPool,
  taking: &Taking,
  room: &Admission,
  in_flight_bytes: u64,
  cursor: slates_hg::push::intake::NextBatchCursor,
) {
  if !verify_pool.has_remote_workers() || verify_pool.batches.len() >= VERIFY_MAX_QUEUED_BATCHES {
    return;
  }
  let Some(prepared) = crate::state::with_state(|state| {
    taking.prepare_batch_plan_from_cursor(state, room, in_flight_bytes, &cursor)
  })
  .flatten() else {
    return;
  };
  let Some(Some((batch, next_cursor))) = resolve_prepared_batch(prepared, verify_pool).await else {
    return;
  };
  verify_pool.enqueue_batch(batch, Some(cursor), next_cursor);
}

/// Cooperatively drains any active size-tiered LSM compaction steps on `taking`'s fork without
/// touching `stage` or discarding queued [`VerifyPool`] batches, pumping workers between yields.
async fn drain_pending_merges(
  taking: &mut Taking,
  lend: u64,
  verify_pool: &mut VerifyPool,
) -> Option<Result<(), IntakeRefused>> {
  while taking.is_merging() {
    let _ = verify_pool.pump();
    let more = crate::state::with_state(|state| taking.drain_merge_slice(state, lend)).flatten()?;
    match more {
      Ok(true) => slates_rt::futures::yield_now().await,
      Ok(false) => break,
      Err(refused) => return Some(Err(refused)),
    }
  }
  Some(Ok(()))
}

/// Launches the pipelined successor cursor (if any) and awaits the front batch from `verify_pool`.
async fn await_front_with_prefetch(
  taking: &Taking,
  room: &Admission,
  in_flight_bytes: u64,
  verify_pool: &mut VerifyPool,
) -> Option<Option<Vec<slates_hg::push::intake::BatchDone>>> {
  if let Some(cursor) = verify_pool.take_front_next_cursor() {
    enqueue_pipelined_next(verify_pool, taking, room, in_flight_bytes, cursor).await;
  }
  let done = verify_pool.await_front_batch(true).await?;
  Some(Some(done))
}

/// Acquires verified results for the next batch via [`VerifyPool`], launching batch `k + 1`
/// BEFORE awaiting batch `k` so worker shards stay continuously fed while shard 0 steals tail
/// items cooperatively when blocked.
async fn next_verified_batch(
  taking: &Taking,
  room: &Admission,
  in_flight_bytes: u64,
  verify_pool: &mut VerifyPool,
) -> Option<Option<Vec<slates_hg::push::intake::BatchDone>>> {
  if let Some(expected) = verify_pool.front_expected() {
    if taking.matches_cursor(expected) {
      crate::state::with_state(|state| state.count(HG_PUSH_PIPELINED_BATCHES, 1))?;
      return await_front_with_prefetch(taking, room, in_flight_bytes, verify_pool).await;
    }
    verify_pool.discard_all_and_count();
  }
  let prepared =
    crate::state::with_state(|state| taking.prepare_batch_plan(state, room, in_flight_bytes))?;
  let Some(prepared) = prepared else {
    return Some(None);
  };
  let Some((batch, next_cursor)) = resolve_prepared_batch(prepared, verify_pool).await? else {
    return Some(None);
  };
  verify_pool.enqueue_batch(batch, None, next_cursor);
  await_front_with_prefetch(taking, room, in_flight_bytes, verify_pool).await
}

/// Pre-launches batch `k + 2` onto `verify_pool` right after `apply_batch(k)` succeeds (before
/// `segments_pipelined` runs) so remote worker shards stay continuously saturated across segment
/// chunking, homing, and buffered store landing; discards stale speculative work if batch `k`
/// stopped early mid-group.
async fn prelaunch_after_apply(
  taking: &Taking,
  room: &Admission,
  in_flight_bytes: u64,
  verify_pool: &mut VerifyPool,
) {
  let Some(expected) = verify_pool.front_expected() else {
    return;
  };
  if !taking.matches_cursor_stage(expected) {
    verify_pool.discard_all_and_count();
    return;
  }
  if let Some(cursor) = verify_pool.take_front_next_cursor() {
    enqueue_pipelined_next(verify_pool, taking, room, in_flight_bytes, cursor).await;
  }
}

/// Updates `verify_pool` right after `taking.apply_batch`: discards speculative batches
/// immediately on refusal (before `segments_pipelined` can steal doomed batch `k + 1` items), or
/// pre-launches and burst-feeds batch `k + 2` when `applied_ok && !entered_files`.
async fn sync_verify_pool_after_apply(
  applied_ok: bool,
  entered_files: bool,
  taking: &Taking,
  (room, in_flight_bytes): (&Admission, u64),
  verify_pool: &mut VerifyPool,
) {
  if !applied_ok {
    verify_pool.discard_all_and_count();
  } else if !entered_files {
    prelaunch_after_apply(taking, room, in_flight_bytes, verify_pool).await;
    let _ = verify_pool.pump_burst();
  }
}

/// Pipelines any newly cut segments and releases older non-tail manifests once files intake begins; refused, what
/// `verify_pool` still verifies is discarded.
async fn pipeline_post_apply_segments(
  repository: RepositoryId,
  entered_files: bool,
  taking: &mut Taking,
  (room, admitted): (&mut Admission, u64),
  (run, pipeline, verify_pool, unsynced): (
    &mut super::hg_run::Run,
    &mut LandingPipe,
    &mut VerifyPool,
    &mut bool,
  ),
) -> Option<Result<(), PushOutcome>> {
  if let Err(outcome) = segments_pipelined(
    repository,
    taking,
    (room, admitted),
    (run, pipeline, verify_pool, unsynced),
  )
  .await?
  {
    verify_pool.discard_all_and_count();
    return Some(Err(outcome));
  }
  if entered_files
    && let Err(outcome) =
      release_older_manifests_with_pool((&mut pipeline.queue, verify_pool), taking, room, run)
        .await?
  {
    verify_pool.discard_all_and_count();
    return Some(Err(outcome));
  }
  Some(Ok(()))
}

/// Commits `done` on the owner shard, pre-launches the next speculative batch before segment
/// landing, pipelines any cut segments, and handles any intake refusal.
async fn apply_and_pipeline_batch(
  repository: RepositoryId,
  taking: &mut Taking,
  (lend, done): (u64, Vec<slates_hg::push::intake::BatchDone>),
  (room, admitted): (&mut Admission, &mut u64),
  (run, pipeline, verify_pool, unsynced): (
    &mut super::hg_run::Run,
    &mut LandingPipe,
    &mut VerifyPool,
    &mut bool,
  ),
) -> Option<Result<(), PushOutcome>> {
  if let Err(outcome) = flush_ready_segments(pipeline, taking, room, run).await? {
    verify_pool.discard_all_and_count();
    return Some(Err(outcome));
  }
  // Burst-feed queued batch `k + 1` into remote workers before synchronous `apply_batch(k)` so
  // remote shards stay 100% saturated while shard 0 inserts rows and runs LSM merges.
  let _ = verify_pool.pump_burst();
  let (applied, entered_files) = crate::state::with_state(|state| {
    let res = taking.apply_batch(state, lend, room, done);
    let entered = taking.maybe_init_tip_retain(state, room);
    res.map(|res| (res, entered))
  })
  .flatten()?;
  sync_verify_pool_after_apply(
    applied.is_ok(),
    entered_files,
    taking,
    (room, pipeline.queue.in_flight_bytes()),
    verify_pool,
  )
  .await;
  if applied
    .as_ref()
    .err()
    .is_some_and(|refused| refused.past_admission().is_none())
    && let Err(refused) = applied
  {
    return handle_step_refusal(
      repository,
      (taking, refused),
      (room, admitted),
      (run, pipeline, verify_pool),
    )
    .await;
  }
  if let Err(outcome) = pipeline_post_apply_segments(
    repository,
    entered_files,
    taking,
    (room, *admitted),
    (run, pipeline, verify_pool, unsynced),
  )
  .await?
  {
    return Some(Err(outcome));
  }
  if let Err(refused) = applied {
    return handle_step_refusal(
      repository,
      (taking, refused),
      (room, admitted),
      (run, pipeline, verify_pool),
    )
    .await;
  }
  let _ = verify_pool.pump();
  Some(Ok(()))
}

/// Runs one multi-shard parallel verification batch if `taking` is at a batchable stage,
/// draining any pending LSM merge first without discarding `verify_pool`, overlapping remote batch
/// verification with owner-shard `apply_batch` and `segments_pipelined`.
async fn try_batch_step(
  repository: RepositoryId,
  taking: &mut Taking,
  lend: u64,
  (room, admitted): (&mut Admission, &mut u64),
  (run, pipeline, verify_pool, unsynced): (
    &mut super::hg_run::Run,
    &mut LandingPipe,
    &mut VerifyPool,
    &mut bool,
  ),
) -> Option<Result<bool, PushOutcome>> {
  if let Err(refused) = drain_pending_merges(taking, lend, verify_pool).await? {
    verify_pool.discard_all_and_count();
    return Some(
      handle_step_refusal(
        repository,
        (taking, refused),
        (room, admitted),
        (run, pipeline, verify_pool),
      )
      .await?
      .map(|()| true),
    );
  }
  let in_flight_bytes = pipeline.queue.in_flight_bytes();
  let Some(done) = next_verified_batch(taking, room, in_flight_bytes, verify_pool).await? else {
    return Some(Ok(false));
  };
  if let Err(outcome) = apply_and_pipeline_batch(
    repository,
    taking,
    (lend, done),
    (room, admitted),
    (run, pipeline, verify_pool, unsynced),
  )
  .await?
  {
    return Some(Err(outcome));
  }
  slates_rt::futures::yield_now().await;
  Some(Ok(true))
}

/// Runs one serial intake slice (when no multi-shard batch applies) and pipelines any cut segments.
/// Returns `Some(Ok(true))` when intake is done, `Some(Ok(false))` to continue looping.
async fn step_serial_slice(
  repository: RepositoryId,
  taking: &mut Taking,
  lend: u64,
  (room, admitted): (&mut Admission, &mut u64),
  (run, pipeline, verify_pool, unsynced): (
    &mut super::hg_run::Run,
    &mut LandingPipe,
    &mut VerifyPool,
    &mut bool,
  ),
) -> Option<Result<bool, PushOutcome>> {
  let (stepped, entered_files) = crate::state::with_state(|state| {
    let res = taking.slice(state, lend, room);
    let entered = taking.maybe_init_tip_retain(state, room);
    res.map(|res| (res, entered))
  })
  .flatten()?;
  if matches!(stepped, Ok(Stepped::Done)) {
    taking.cut_rest();
    let last = (&mut *run, &mut *pipeline, &mut *verify_pool, &mut *unsynced);
    // On the heap: the steps before the last would otherwise hold its state too.
    if let Err(outcome) = Box::pin(last_segment_kept(repository, taking, room, last)).await? {
      return Some(Err(outcome));
    }
  }
  if let Err(outcome) = pipeline_post_apply_segments(
    repository,
    entered_files,
    taking,
    (room, *admitted),
    (run, pipeline, verify_pool, unsynced),
  )
  .await?
  {
    return Some(Err(outcome));
  }
  settle_serial_outcome(
    repository,
    (taking, stepped),
    (room, admitted),
    (run, pipeline, verify_pool, unsynced),
  )
  .await
}

/// Keeps a small push's one segment back once its intake is done, to land with its list as one changeset (`hg_run`,
/// "One changeset for a small push"): prepared and held here, no landing worker spawned. Does nothing for a push past
/// one piece of the store, or one that has landed a segment; segments cut together at the end land in order, as any
/// others do.
async fn last_segment_kept(
  repository: RepositoryId,
  taking: &mut Taking,
  room: &mut Admission,
  (run, pipeline, verify_pool, unsynced): (
    &mut super::hg_run::Run,
    &mut LandingPipe,
    &mut VerifyPool,
    &mut bool,
  ),
) -> Option<Result<(), PushOutcome>> {
  let small = taking
    .changegroup
    .as_ref()
    .is_some_and(|(_, payload)| payload.len() <= slates_store::store::PIECE_BYTES);
  #[cfg(test)]
  let small = small && super::hg_run::TEST_PARK_AFTER_SEGMENTS.with(core::cell::Cell::get) == 0;
  if !small || !run.is_empty() || !pipeline.queue.is_empty() {
    return Some(Ok(()));
  }
  let Some(mut segment) = taking.take_segment() else {
    return Some(Ok(()));
  };
  if let Some(next) = taking.take_segment() {
    for segment in [segment, next] {
      let landing = (&mut *pipeline, &mut *verify_pool, &mut *unsynced);
      let started = start_segment_land(
        repository,
        taking,
        segment,
        (&mut *room, &mut *run),
        landing,
      )
      .await?;
      if let Err(outcome) = started {
        return Some(Err(outcome));
      }
    }
    return Some(Ok(()));
  }
  let prepared = prepare_held_segment(repository, taking, &mut segment, verify_pool).await?;
  let (held, sections) = match prepared {
    Ok(prepared) => prepared,
    Err(outcome) => return Some(Err(outcome)),
  };
  room.give_back(segment.charged);
  run.keep_sole(super::hg_run::SoleSegment {
    held,
    sections,
    contents: segment.contents,
  });
  Some(Ok(()))
}

/// Flushes remaining in-flight segments and releases deferred active file bases on `Stepped::Done`.
async fn finish_stepped_done(
  (pipeline, verify_pool): (&mut LandingPipe, &mut VerifyPool),
  taking: &mut Taking,
  room: &mut Admission,
  run: &mut super::hg_run::Run,
) -> Option<Result<bool, PushOutcome>> {
  if let Err(outcome) = flush_all_segments((pipeline, verify_pool), taking, room, run).await? {
    return Some(Err(outcome));
  }
  release_deferred_file_bases(
    run,
    &mut pipeline.deferred,
    taking.tip_retain.as_ref().map(|retain| &retain.windows),
    &mut taking.let_go_costs,
  )
  .await?;
  Some(Ok(true))
}

/// Completes the outcome of one serial slice after any cut segments have been pipelined.
async fn settle_serial_outcome(
  repository: RepositoryId,
  (taking, stepped): (&mut Taking, Result<Stepped, IntakeRefused>),
  (room, admitted): (&mut Admission, &mut u64),
  (run, pipeline, verify_pool, unsynced): (
    &mut super::hg_run::Run,
    &mut LandingPipe,
    &mut VerifyPool,
    &mut bool,
  ),
) -> Option<Result<bool, PushOutcome>> {
  match stepped {
    Ok(Stepped::More) => {
      slates_rt::futures::yield_now().await;
      Some(Ok(false))
    }
    Ok(Stepped::Done) => finish_stepped_done((pipeline, verify_pool), taking, room, run).await,
    Ok(Stepped::Store) => {
      if let Err(outcome) = flush_all_segments((pipeline, verify_pool), taking, room, run).await? {
        return Some(Err(outcome));
      }
      store_wants_answered(taking, repository, unsynced).await?;
      Some(Ok(false))
    }
    Ok(Stepped::Wanted(range)) => Some(Err(intake_outcome(&whole_wanted(&[], range)))),
    Err(refused) => Some(
      handle_step_refusal(
        repository,
        (taking, refused),
        (room, admitted),
        (run, pipeline, verify_pool),
      )
      .await?
      .map(|()| false),
    ),
  }
}

/// `take_sliced`'s steps: deterministic multi-credit remote verification with cooperative shard-0
/// work-stealing where eligible, falling back to a serial slice for single-unit/pending/store-wait
/// steps, homing and pipelining each cut segment buffered until the intake is done.
async fn stepped_to_end(
  repository: RepositoryId,
  taking: &mut Taking,
  (lend, bounds): (u64, super::hg_run::SegmentBounds),
  (room, admitted): (&mut Admission, &mut u64),
  run: &mut super::hg_run::Run,
) -> Option<Result<(), PushOutcome>> {
  let mut pipeline = LandingPipe {
    bounds: Some(bounds),
    ..LandingPipe::default()
  };
  pipeline.deferred.budget = active_base_defer_budget(room.left());
  let mut verify_pool = VerifyPool::default();
  let mut unsynced_buffered = false;
  loop {
    if let Err(outcome) = flush_ready_segments(&mut pipeline, taking, room, run).await? {
      verify_pool.discard_all_and_count();
      return Some(Err(outcome));
    }
    let _ = verify_pool.pump();
    match try_batch_step(
      repository,
      taking,
      lend,
      (room, admitted),
      (run, &mut pipeline, &mut verify_pool, &mut unsynced_buffered),
    )
    .await?
    {
      Ok(true) => continue,
      Ok(false) => {}
      Err(outcome) => {
        verify_pool.discard_all_and_count();
        return Some(Err(outcome));
      }
    }
    verify_pool.discard_all_and_count();
    match step_serial_slice(
      repository,
      taking,
      lend,
      (room, admitted),
      (run, &mut pipeline, &mut verify_pool, &mut unsynced_buffered),
    )
    .await?
    {
      Ok(true) => return Some(Ok(())),
      Ok(false) => {}
      Err(outcome) => return Some(Err(outcome)),
    }
  }
}

/// Pipelines each segment `taking` has cut onto the region and `slates-store` buffered via the
/// ordered FIFO [`SegmentPipeline`], draining completed segments non-blockingly and only waiting
/// when the pipeline reaches [`SEGMENT_PIPELINE_DEPTH`] or `room` requires reclaimed space.
async fn segments_pipelined(
  repository: RepositoryId,
  taking: &mut Taking,
  (room, admitted): (&mut Admission, u64),
  (run, pipeline, verify_pool, unsynced): (
    &mut super::hg_run::Run,
    &mut LandingPipe,
    &mut VerifyPool,
    &mut bool,
  ),
) -> Option<Result<(), PushOutcome>> {
  while let Some(segment) = taking.take_segment() {
    if let Err(outcome) = flush_ready_segments(pipeline, taking, room, run).await? {
      return Some(Err(outcome));
    }
    let _ = verify_pool.pump();
    run.admission_held(admitted.saturating_sub(room.left()));
    if let Err(outcome) = start_segment_land(
      repository,
      taking,
      segment,
      (room, run),
      (pipeline, verify_pool, unsynced),
    )
    .await?
    {
      return Some(Err(outcome));
    }
  }
  Some(Ok(()))
}

/// Gives back `held` on the origin shard after a launch or detached-landing refusal, counting
/// `SEGMENTS_UNLANDED` when `count_unlanded` is true and logging if the shard state is gone.
fn release_orphan_held(held: &mut super::hg_run::HeldSegment, count_unlanded: bool) {
  if crate::state::with_state(|state| {
    if count_unlanded {
      state.count(super::hg_run::SEGMENTS_UNLANDED, 1);
    }
    held.given_back(state, false);
  })
  .is_none()
  {
    slates_machine::log_line!(
      "slates-server: detached hg segment landing ended after shard state went away \
       (unlanded={count_unlanded})"
    );
  }
}

/// Settles `held` buffered on the current task (used when a test crash-park point is armed or
/// when remaining admission room cannot absorb an overlapping in-flight segment).
async fn settle_segment_sync(
  disk: &slates_store::owner::StoreHandle,
  repository: RepositoryId,
  QueuedSegment { held, parts }: QueuedSegment,
  (contents, charged, resident): (Vec<slates_hg::filerev::FileContents>, u64, u64),
  deferred: &mut DeferredFileBases,
  (room, run, taking): (&mut Admission, &mut super::hg_run::Run, &mut Taking),
) -> Option<Result<(), PushOutcome>> {
  let ok = land_held_buffered_with_parts(disk, repository, &held, parts)
    .await
    .is_ok();
  let texts = (contents, resident);
  if let Err(outcome) = segment_settled((held, ok), texts, deferred, (taking, run)).await? {
    return Some(Err(outcome));
  }
  room.give_back(charged);
  #[cfg(test)]
  super::hg_run::parked_for_a_crash(run).await;
  Some(Ok(()))
}

/// Ensures `pipeline` has a free FIFO slot, `room` can absorb `section_bytes` and `resident` more
/// file-text bytes stay within one segment's bound, by draining completed segments non-blockingly
/// and awaiting oldest in-flight segments only when needed.
async fn make_pipeline_room(
  (pipeline, verify_pool): (&mut LandingPipe, &mut VerifyPool),
  taking: &mut Taking,
  room: &mut Admission,
  run: &mut super::hg_run::Run,
  (section_bytes, resident): (u64, u64),
) -> Option<Result<(), PushOutcome>> {
  if let Err(outcome) = flush_ready_segments(pipeline, taking, room, run).await? {
    return Some(Err(outcome));
  }
  while !pipeline.queue.is_empty()
    && (pipeline.queue.is_full()
      || room.left() < section_bytes
      || pipeline.past_resident_bound(resident))
  {
    if let Err(outcome) = flush_oldest_segment((pipeline, verify_pool), taking, room, run).await? {
      return Some(Err(outcome));
    }
  }
  Some(Ok(()))
}

/// Outcome of attempting to enqueue a homed segment onto [`SegmentPipeline`].
enum SegmentDispatch {
  /// Queued onto the async FIFO pipeline.
  Queued,
  /// Caller should settle this segment synchronously (admission room tight or test park armed).
  Sync(Box<QueuedSegment>, Vec<slates_hg::filerev::FileContents>),
  /// Pipeline or store refused the segment.
  Refused(PushOutcome),
}

/// Charges held section bytes (doubled when inline `parts` stay live for single-message
/// `land_buffered`, else falling back to streaming `held`), returning `None` when `room` cannot
/// fit even `section_bytes` so the caller settles synchronously.
fn charge_segment_section_bytes(
  queued: &mut QueuedSegment,
  room: &mut Admission,
  section_bytes: u64,
  desired_charge: u64,
) -> Option<u64> {
  if queued.parts.is_some() && room.charge(desired_charge).is_ok() {
    return Some(desired_charge);
  }
  queued.parts = None;
  room.charge(section_bytes).ok().map(|()| section_bytes)
}

/// Attempts to enqueue `queued` onto `pipeline` when `must_sync` is false and `room` can charge its
/// held section bytes (keeping inline `parts` for single-message `land_buffered` when `room` covers
/// `2 * section_bytes` within `segment_bytes`, else dropping `parts` and streaming from `held`).
async fn dispatch_segment_land(
  (disk, repository, must_sync): (&slates_store::owner::StoreHandle, RepositoryId, bool),
  mut queued: QueuedSegment,
  (contents, charged, resident): (Vec<slates_hg::filerev::FileContents>, u64, u64),
  (taking, room, run): (&mut Taking, &mut Admission, &mut super::hg_run::Run),
  (pipeline, verify_pool): (&mut LandingPipe, &mut VerifyPool),
) -> Option<SegmentDispatch> {
  if must_sync {
    if let Err(outcome) = flush_all_segments((pipeline, verify_pool), taking, room, run).await? {
      release_orphan_held(&mut queued.held, false);
      return Some(SegmentDispatch::Refused(outcome));
    }
    return Some(SegmentDispatch::Sync(Box::new(queued), contents));
  }
  let section_bytes = queued
    .held
    .section_bytes()
    .into_iter()
    .fold(0u64, u64::saturating_add);
  if pipeline
    .bounds
    .is_some_and(|bounds| section_bytes > bounds.slice)
  {
    queued.parts = None;
  }
  let desired_charge = if queued.parts.is_some() {
    section_bytes.saturating_mul(2)
  } else {
    section_bytes
  };
  if let Err(outcome) = make_pipeline_room(
    (pipeline, verify_pool),
    taking,
    room,
    run,
    (desired_charge, resident),
  )
  .await?
  {
    release_orphan_held(&mut queued.held, false);
    return Some(SegmentDispatch::Refused(outcome));
  }
  let Some(section_charged) =
    charge_segment_section_bytes(&mut queued, room, section_bytes, desired_charge)
  else {
    return Some(SegmentDispatch::Sync(Box::new(queued), contents));
  };
  let meta = InFlightSegment {
    contents,
    charged,
    section_charged,
    resident,
  };
  match pipeline.queue.push(disk.clone(), repository, queued, meta) {
    Ok(()) => Some(SegmentDispatch::Queued),
    Err(outcome) => {
      room.give_back(section_charged);
      Some(SegmentDispatch::Refused(outcome))
    }
  }
}

/// Prepares and homes `segment`, drops its consumed `ranges`/`texts` buffers, and enqueues its
/// buffered landing asynchronously onto `pipeline` (charging its held section bytes to `room`;
/// settling synchronously if a test crash point is armed or `room` is tight).
async fn start_segment_land(
  repository: RepositoryId,
  taking: &mut Taking,
  mut segment: PushSegment,
  (room, run): (&mut Admission, &mut super::hg_run::Run),
  (pipeline, verify_pool, unsynced): (&mut LandingPipe, &mut VerifyPool, &mut bool),
) -> Option<Result<(), PushOutcome>> {
  let _doing = slates_rt::futures::doing("hg_push::segment");
  let prepared = prepare_held_segment(repository, taking, &mut segment, verify_pool).await?;
  let (mut held, sections) = match prepared {
    Ok(prepared) => prepared,
    Err(outcome) => return Some(Err(outcome)),
  };
  let PushSegment {
    contents, charged, ..
  } = segment;
  let _ = verify_pool.pump();
  let parts = match sections_homed(run, &mut held, sections).await? {
    Ok(parts) => parts,
    Err(refused) => return Some(Err(refused)),
  };
  let mut queued = QueuedSegment {
    held,
    parts: Some(parts),
  };
  let _ = verify_pool.pump();
  let resident = resident_bytes(&contents).await?;
  let Some(disk) = crate::state::with_state(|state| state.vcs_disk.clone()).flatten() else {
    release_orphan_held(&mut queued.held, true);
    return Some(Err(PushOutcome::refused(&abort(UNLANDED.to_vec()))));
  };
  #[cfg(test)]
  let must_sync = super::hg_run::TEST_PARK_AFTER_SEGMENTS.with(core::cell::Cell::get) > 0;
  #[cfg(not(test))]
  let must_sync = false;
  let (queued, contents) = match dispatch_segment_land(
    (&disk, repository, must_sync),
    queued,
    (contents, charged, resident),
    (taking, room, run),
    (pipeline, verify_pool),
  )
  .await?
  {
    SegmentDispatch::Queued => {
      *unsynced = true;
      return Some(Ok(()));
    }
    SegmentDispatch::Sync(queued, contents) => (*queued, contents),
    SegmentDispatch::Refused(outcome) => return Some(Err(outcome)),
  };
  let res = settle_segment_sync(
    &disk,
    repository,
    queued,
    (contents, charged, resident),
    &mut pipeline.deferred,
    (room, run, taking),
  )
  .await?;
  if res.is_ok() {
    *unsynced = true;
  }
  Some(res)
}

/// Encodes `segment`'s record bytes a paced turn at a time using `intake`.
async fn record_segment_bytes(
  intake: &Intake,
  segment: &PushSegment,
  room: u64,
  costs: &mut vcs_store::TurnCosts,
) -> Option<Result<Vec<u8>, PushOutcome>> {
  let unlanded = || Some(Err(PushOutcome::refused(&abort(UNLANDED.to_vec()))));
  let Ok(mut writer) = intake.record_writer(segment, room) else {
    return unlanded();
  };
  if !record_paced(intake, &mut writer, costs).await? {
    return unlanded();
  }
  match writer.finish() {
    Some(written) => Some(Ok(written)),
    None => unlanded(),
  }
}

/// Finishes chunking a segment either from a pre-launched remote wave or cooperatively on shard 0.
async fn finish_segment_chunks(
  prelaunched: Option<PrelaunchedChunkWave>,
  (texts, slice): (&[slates_hg::push::intake::KeptText], &[u8]),
  costs: &mut vcs_store::TurnCosts,
  verify_pool: &mut VerifyPool,
) -> Option<Option<super::hg_run::Chunks>> {
  match prelaunched {
    Some(first_wave) => {
      finish_chunked_scattered(first_wave, (texts, slice), costs, verify_pool).await
    }
    None => chunked_paced((texts, slice), costs).await,
  }
}

/// Parallel `BulkPool` task hashing a segment's `Record` or `(Payload + Texts)` sections so shard 0
/// performs zero serial BLAKE3 hashing inside `segment_held_prehashed`.
enum SectionHashTask {
  Record {
    written: Vec<u8>,
    window: usize,
  },
  PayloadAndTexts {
    chunks: Vec<u8>,
    places: Vec<core::ops::Range<u64>>,
    kept: Vec<slates_hg::push::intake::KeptText>,
    window: usize,
  },
}

/// Completed [`SectionHashTask`] output returned back to shard 0 without copying buffers.
enum SectionHashDone {
  Record(super::hg_run::PrehashedSection),
  PayloadAndTexts {
    payload: super::hg_run::PrehashedSection,
    texts: super::hg_run::PrehashedSection,
    places: Vec<core::ops::Range<u64>>,
    kept: Vec<slates_hg::push::intake::KeptText>,
  },
}

/// Pure stateless worker computing whole + per-window BLAKE3 hashes for one segment section task.
fn run_section_hash_task(task: SectionHashTask) -> Option<SectionHashDone> {
  match task {
    SectionHashTask::Record { written, window } => {
      let record = super::hg_run::PrehashedSection::hash_vec(written, window)?;
      Some(SectionHashDone::Record(record))
    }
    SectionHashTask::PayloadAndTexts {
      chunks,
      places,
      kept,
      window,
    } => {
      let payload = super::hg_run::PrehashedSection::hash_vec(chunks, window)?;
      let texts_bytes = super::hg_run::texts_section(&kept, (payload.identity().0, Some(&places)));
      let texts = super::hg_run::PrehashedSection::hash_vec(texts_bytes, window)?;
      Some(SectionHashDone::PayloadAndTexts {
        payload,
        texts,
        places,
        kept,
      })
    }
  }
}

/// Completed pre-hashed `(Record, Payload, Texts)` sections plus payload chunk places and kept texts.
type PrehashedSegmentParts = (
  super::hg_run::PrehashedSection,
  super::hg_run::PrehashedSection,
  super::hg_run::PrehashedSection,
  Vec<core::ops::Range<u64>>,
  Vec<slates_hg::push::intake::KeptText>,
);

/// Unpacks the two ordered `BulkPool` results produced by [`run_section_hash_task`].
fn unpack_section_hash_results(
  results: Vec<Option<SectionHashDone>>,
) -> Option<PrehashedSegmentParts> {
  let mut iter = results.into_iter();
  let Some(Some(SectionHashDone::Record(record))) = iter.next() else {
    return None;
  };
  let Some(Some(SectionHashDone::PayloadAndTexts {
    payload,
    texts,
    places,
    kept,
  })) = iter.next()
  else {
    return None;
  };
  Some((record, payload, texts, places, kept))
}

/// Cooperatively hashes `(Record, Payload, Texts)` on the origin shard when `bulk_workers == 0`,
/// yielding per window or copy slice so Shard 0 never stalls past R9.
async fn prehash_segment_sections_paced(
  written: Vec<u8>,
  (chunks, places): super::hg_run::Chunks,
  kept: Vec<slates_hg::push::intake::KeptText>,
  window: usize,
  slice_bytes: usize,
) -> Option<PrehashedSegmentParts> {
  let record =
    super::hg_run::PrehashedSection::hash_vec_paced(written, window, slice_bytes).await?;
  let payload =
    super::hg_run::PrehashedSection::hash_vec_paced(chunks, window, slice_bytes).await?;
  let texts_bytes = super::hg_run::texts_section(&kept, (payload.identity().0, Some(&places)));
  let texts =
    super::hg_run::PrehashedSection::hash_vec_paced(texts_bytes, window, slice_bytes).await?;
  Some((record, payload, texts, places, kept))
}

/// Computes pre-hashed `(Record, Payload, Texts)` sections in parallel across 2 `BulkPool` helpers
/// (or cooperatively paced on the origin shard when it may use no `helpers`, R8) while keeping
/// `verify_pool` fed.
///
/// Outer `None` indicates ONLY that shard state went away (`with_state` returned `None`); inner
/// `None` indicates hash/allocation/unpack refusal (including incomplete `BulkPool` results) on a
/// healthy shard so [`prepare_held_segment`] maps it to Mercurial `UNLANDED` rather than HTTP `503`.
async fn prehash_segment_sections(
  written: Vec<u8>,
  (chunks, places): super::hg_run::Chunks,
  kept: Vec<slates_hg::push::intake::KeptText>,
  (verify_pool, helpers): (&mut VerifyPool, usize),
) -> Option<Option<PrehashedSegmentParts>> {
  let (window, slice_bytes) = crate::state::with_state(|state| {
    let window = state
      .vcs_stores
      .content()
      .map_or(0, slates_vcs::ContentStore::window);
    let slice_bytes = usize::try_from(state.config.copy_slice_bytes())
      .unwrap_or(usize::MAX)
      .max(1);
    (window, slice_bytes)
  })?;
  #[cfg(test)]
  if TEST_PREHASH_REFUSED.with(|refused| refused.replace(false)) {
    return Some(None);
  }
  if helpers > 0 {
    let tasks = vec![
      SectionHashTask::Record { written, window },
      SectionHashTask::PayloadAndTexts {
        chunks,
        places,
        kept,
        window,
      },
    ];
    let fut = core::pin::pin!(crate::bulk_pool::run_batch(tasks, run_section_hash_task));
    let results = verify_pool
      .await_while_pumping_and_stealing(fut, true)
      .await;
    return Some(unpack_section_hash_results(results));
  }
  Some(prehash_segment_sections_paced(written, (chunks, places), kept, window, slice_bytes).await)
}

/// Builds `segment`'s record bytes and chunks its payload, `slice` — launching the first multi-shard
/// zstd chunking wave onto remote shards BEFORE encoding record bytes on shard 0 so compression and
/// record encoding overlap. On this shard `alone`, no wave is launched.
async fn record_and_chunks(
  (segment, slice, alone): (&PushSegment, &[u8], bool),
  (intake, room): (&Intake, u64),
  (record_costs, chunk_costs): (&mut vcs_store::TurnCosts, &mut vcs_store::TurnCosts),
  verify_pool: &mut VerifyPool,
) -> Option<Result<(Vec<u8>, super::hg_run::Chunks), PushOutcome>> {
  let texts = (segment.texts.as_slice(), slice);
  let prelaunched = if alone {
    None
  } else {
    launch_chunk_first_wave(texts.0, slice).await?
  };
  let _ = verify_pool.pump();
  let written = match record_segment_bytes(intake, segment, room, record_costs).await? {
    Ok(written) => written,
    Err(outcome) => return Some(Err(outcome)),
  };
  let _ = verify_pool.pump();
  let chunked = if alone {
    chunked_here(texts, chunk_costs).await?
  } else {
    finish_segment_chunks(prelaunched, texts, chunk_costs, verify_pool).await?
  };
  Some(
    chunked
      .map(|chunks| (written, chunks))
      .ok_or_else(|| PushOutcome::refused(&abort(UNLANDED.to_vec()))),
  )
}

/// Builds `segment`'s record and chunks ([`record_and_chunks`]), pre-hashes all 3 sections on
/// `BulkPool`, admits them into `ContentStore` via `hg_run::segment_held_prehashed`, and hands back
/// the sections' own bytes for their landing. A push of at most one piece wakes no helper for any of
/// it: its chunks and hashes cost this shard less than the wakes would.
async fn prepare_held_segment(
  repository: RepositoryId,
  taking: &mut Taking,
  segment: &mut PushSegment,
  verify_pool: &mut VerifyPool,
) -> Option<
  Result<
    (
      super::hg_run::HeldSegment,
      [super::hg_run::PrehashedSection; 3],
    ),
    PushOutcome,
  >,
> {
  let unlanded = || Some(Err(PushOutcome::refused(&abort(UNLANDED.to_vec()))));
  let Taking {
    intake,
    changegroup,
    room,
    sized,
    record_costs,
    chunk_costs,
    ..
  } = taking;
  let (intake, (_, payload)) = (intake.as_ref()?, changegroup.as_ref()?);
  let Some(slice) = segment_slice(segment, payload) else {
    return unlanded();
  };
  let alone = payload.len() <= slates_store::store::PIECE_BYTES;
  let costs = (record_costs, chunk_costs);
  let made = (&*segment, slice, alone);
  let (written, chunks) = match record_and_chunks(made, (intake, *room), costs, verify_pool).await?
  {
    Ok(made) => made,
    Err(outcome) => return Some(Err(outcome)),
  };
  let kept = core::mem::take(&mut segment.texts);
  let helpers = if alone {
    0
  } else {
    crate::bulk_pool::worker_count()
  };
  let Some((record_sec, payload_sec, texts_sec, places, kept)) =
    prehash_segment_sections(written, chunks, kept, (verify_pool, helpers)).await?
  else {
    return unlanded();
  };
  segment.texts = kept;
  let held = crate::state::with_state(|state| {
    super::hg_run::segment_held_prehashed(
      state,
      repository,
      segment.texts.len(),
      places.len(),
      (&record_sec, &payload_sec, &texts_sec),
    )
  })?;
  let Some(Ok(held)) = held else {
    return unlanded();
  };
  sized_noted(sized, segment, &places, held.payload.0.0)?;
  Some(Ok((held, [record_sec, payload_sec, texts_sec])))
}

/// Each kept revision's chunk length and stored locator as `segment` made it (`places`, each
/// revision's range in its chunks inside `payload_id`), noted in `sized` for the fork's sizing at
/// the push's landing (goal 93, cut 2; LR-1): never compressed again to size, and direct locator
/// lookup avoids `Want::Rows` during streaming. Lengths that cannot be read are counted
/// ([`vcs_store::hg_sized::SIZED_REFUSED`]) and note none; none where the shard's state went away.
fn sized_noted(
  sized: &mut Vec<slates_hg::push::sized::Landed>,
  segment: &PushSegment,
  places: &[core::ops::Range<u64>],
  payload_id: [u8; 32],
) -> Option<()> {
  match slates_hg::push::sized::chunked(&segment.texts, places, payload_id) {
    Ok(lengths) => sized.extend(lengths),
    Err(_) => {
      crate::state::with_state(|state| state.count(vcs_store::hg_sized::SIZED_REFUSED, 1))?;
    }
  }
  Some(())
}

/// `held` given back after its landing (`ok`, whether it landed): landed, its sections' bytes counted and the segment
/// noted in `run`; refused by the store, the push's refusal, `UNLANDED`.
fn landed_noted(
  state: &mut ShardState,
  (held, ok): (&mut super::hg_run::HeldSegment, bool),
  run: &mut super::hg_run::Run,
) -> Result<(), PushOutcome> {
  held.given_back(state, ok);
  if !ok {
    state.count(super::hg_run::SEGMENTS_UNLANDED, 1);
    return Err(PushOutcome::refused(&abort(UNLANDED.to_vec())));
  }
  super::hg_run::count_landed(state, held.section_bytes());
  state.count(super::hg_run::SEGMENTS_LANDED, 1);
  run.landed(held.entry(), &[]);
  Ok(())
}

/// `writer`'s record of a segment written a turn's steps at a time, a yield between turns (the slice rule: a whole
/// segment's record in one step ran 316 ms on the big Studio, r499). False where a step was refused; none where the
/// shard's state went away.
async fn record_paced(
  intake: &slates_hg::push::intake::Intake,
  writer: &mut slates_hg::import::record::Writer,
  costs: &mut vcs_store::TurnCosts,
) -> Option<bool> {
  loop {
    match crate::state::with_state(|state| record_turn(state, intake, writer, costs))?? {
      Ok(true) => slates_rt::futures::yield_now().await,
      Ok(false) => return Some(true),
      Err(_) => return Some(false),
    }
  }
}

/// `held`'s sections homed in the region at `f + 1` side by side for the push's attempt
/// ([`super::hg_run::HeldSegment::homed`]): the parts its landing hands the store. Where one falls short, `held` is
/// given back and the push refused with the homing's words; none where the shard's state went away.
async fn sections_homed(
  run: &mut super::hg_run::Run,
  held: &mut super::hg_run::HeldSegment,
  sections: [super::hg_run::PrehashedSection; 3],
) -> Option<Result<Vec<slates_store::owner::Part>, PushOutcome>> {
  match held.homed(run, sections).await? {
    Ok(parts) => Some(Ok(parts)),
    Err(refused) => {
      crate::state::with_state(|state| held.given_back(state, false))?;
      Some(Err(PushOutcome::refused(&abort(
        unhomed_words(&refused).to_vec(),
      ))))
    }
  }
}

/// Inserts every `ContentStore` window identity of `entry` into `windows`, avoiding allocation
/// for single-window objects (`Form::Window`).
fn record_entry_windows(
  content: &slates_vcs::ContentStore,
  entry: &slates_hg::filerev::FileContents,
  windows: &mut HashSet<slates_vcs::ContentId>,
) {
  for identity in entry.identities() {
    if content.form(identity) == Some(slates_vcs::Form::List) {
      for (window, _) in content.object_layout(identity) {
        windows.insert(window);
      }
    } else {
      windows.insert(*identity);
    }
  }
}

/// Whether any window of `entry` is currently protected in `windows`.
fn entry_shares_retained_window(
  content: &slates_vcs::ContentStore,
  entry: &slates_hg::filerev::FileContents,
  windows: &HashSet<slates_vcs::ContentId>,
) -> bool {
  if windows.is_empty() {
    return false;
  }
  for identity in entry.identities() {
    if content.form(identity) == Some(slates_vcs::Form::List) {
      if content
        .object_layout(identity)
        .iter()
        .any(|(window, _)| windows.contains(&content.root_of(window)))
      {
        return true;
      }
    } else if windows.contains(&content.root_of(identity)) {
      return true;
    }
  }
  false
}

/// Byte length of `entry`'s objects currently held in `content`, walking the full window tree
/// (`ContentStore::tree_bytes`) so multi-window `Form::List` manifests and tip files are weighed
/// by their window bytes rather than only their root list node's length.
fn entry_content_bytes(
  content: &slates_vcs::ContentStore,
  entry: &slates_hg::filerev::FileContents,
) -> u64 {
  entry
    .identities()
    .map(|identity| content.tree_bytes(identity))
    .fold(0, u64::saturating_add)
}

/// Filters `contents` in place against [`TipRetain`] in two passes (zero `FileContents` clones):
/// retains matching tip files (single- and multi-revision) up to `retain.budget`, records all of
/// their `ContentStore` windows in `retain.windows`, and drops any retained or shared-window entry
/// from the returned release list (all retained entries are released unconditionally at push commit
/// by `hg_run::let_go_committed`).
fn filter_tip_retained(
  state: &mut ShardState,
  mut contents: Vec<slates_hg::filerev::FileContents>,
  retain: &mut TipRetain,
) -> Vec<slates_hg::filerev::FileContents> {
  let (release, retained) = vcs_store::lent_state(state, |state| {
    let Some(content) = state.vcs_stores.content() else {
      return (contents, 0u64);
    };
    let mut kept = vec![false; contents.len()];
    let mut retained = 0u64;
    for (idx, entry) in contents.iter().enumerate() {
      if retain.nodes.contains(&entry.node) {
        let bytes = entry_content_bytes(content, entry);
        if bytes <= retain.budget {
          retain.budget = retain.budget.saturating_sub(bytes);
          record_entry_windows(content, entry, &mut retain.windows);
          if let Some(flag) = kept.get_mut(idx) {
            *flag = true;
          }
          retained = retained.saturating_add(1);
        }
      }
    }
    let mut idx = 0usize;
    contents.retain(|entry| {
      let current = idx;
      idx = idx.saturating_add(1);
      !kept.get(current).copied().unwrap_or(false)
        && !entry_shares_retained_window(content, entry, &retain.windows)
    });
    (contents, retained)
  });
  if retained > 0 {
    state.count(HG_PUSH_TIP_FILES_RETAINED, retained);
  }
  release
}

/// Collects unique resolved `Form::Window` identities of `entry` not already in `protected`,
/// along with their combined unique window byte length (`ContentStore::len_of`).
fn entry_unique_new_windows(
  content: &slates_vcs::ContentStore,
  entry: &slates_hg::filerev::FileContents,
  protected: &HashSet<slates_vcs::ContentId>,
) -> (Vec<slates_vcs::ContentId>, u64) {
  let mut added = Vec::new();
  let mut added_set = HashSet::new();
  let mut bytes = 0_u64;
  for identity in entry.identities() {
    let mut visit = |window: slates_vcs::ContentId| {
      let resolved = content.root_of(&window);
      if !protected.contains(&resolved) && added_set.insert(resolved) {
        bytes = bytes.saturating_add(content.len_of(&resolved).unwrap_or(0));
        added.push(resolved);
      }
    };
    if content.form(identity) == Some(slates_vcs::Form::List) {
      for (window, _) in content.object_layout(identity) {
        visit(window);
      }
    } else {
      visit(*identity);
    }
  }
  (added, bytes)
}

/// Selects trailing manifest windows from `contents` strictly within `keep_budget` when no active
/// `Intake` fork is attached (used by direct `release_older_manifests_with_pool` tests), using
/// unique-window byte accounting and stopping on overflow.
fn select_trailing_manifest_windows(
  content: &slates_vcs::ContentStore,
  contents: &[slates_hg::filerev::FileContents],
  keep_budget: u64,
) -> HashSet<slates_vcs::ContentId> {
  let mut protected = HashSet::new();
  let mut retained_bytes = 0_u64;
  for entry in contents
    .iter()
    .rev()
    .filter(|entry| entry.path == slates_hg::push::intake::MANIFEST_PATH)
  {
    let (new_windows, bytes) = entry_unique_new_windows(content, entry, &protected);
    if retained_bytes.saturating_add(bytes) > keep_budget {
      break;
    }
    retained_bytes = retained_bytes.saturating_add(bytes);
    protected.extend(new_windows);
  }
  protected
}

/// Selects landed older manifest entries from `run` to let go once `Stage::Manifests` ends by
/// walking `row.base` directly in `taking.intake`'s `HgIndex` fork from each active open head
/// manifest (newest first), protecting every chain window strictly within
/// `keep_budget = segment_resident_bytes` (never bypassing `keep_budget`) so multi-branch tip
/// manifests stay resident across `Stage::Files` and post-intake `WorkBuild` while historical
/// manifests leave RAM before `Stage::Files` allocates (`W12-A1a`, R3).
fn select_older_manifests(
  state: &mut ShardState,
  taking: &Taking,
  run: &super::hg_run::Run,
) -> Vec<slates_hg::filerev::FileContents> {
  let keep_budget = super::hg_run::segment_resident_bytes(state);
  let contents = run.contents();
  vcs_store::lent_state(state, |state| {
    let Some(content) = state.vcs_stores.content() else {
      return Vec::new();
    };
    let protected = match taking.intake.as_ref() {
      Some(intake) => intake.tip_manifest_windows(content, keep_budget),
      None => select_trailing_manifest_windows(content, contents, keep_budget),
    };
    contents
      .iter()
      .filter(|entry| {
        entry.path == slates_hg::push::intake::MANIFEST_PATH
          && !entry_shares_retained_window(content, entry, &protected)
      })
      .cloned()
      .collect()
  })
}

/// Flushes any in-flight manifest segments and lets go of older non-tail manifest texts in paced
/// slices once `Stage::Manifests` completes and head manifests have been decoded for `TipRetain`,
/// freeing historical manifest RAM before `Stage::Files` runs so shard 0 stays within 4 extents,
/// while keeping the active `verify_pool` pumped across flush and release yields.
async fn release_older_manifests_with_pool(
  (pipeline, verify_pool): (&mut SegmentPipeline, &mut VerifyPool),
  taking: &mut Taking,
  room: &mut Admission,
  run: &mut super::hg_run::Run,
) -> Option<Result<(), PushOutcome>> {
  if let Err(outcome) = flush_all_segments_queue((pipeline, verify_pool), taking, room, run).await?
  {
    return Some(Err(outcome));
  }
  let older = crate::state::with_state(|state| select_older_manifests(state, taking, run))?;
  if older.is_empty() {
    return Some(Ok(()));
  }
  let mut freed = 0u64;
  let mut at = 0usize;
  while let Some(rest) = older.get(at..).filter(|rest| !rest.is_empty()) {
    let _ = verify_pool.pump();
    crate::content_holder::image_resumed().await;
    let (more, taken) = crate::state::with_state(|state| {
      super::hg_run::let_go_manifest_slice_paced(state, rest, &mut taking.let_go_costs)
    })?;
    freed = freed.saturating_add(more);
    at = at.saturating_add(taken.max(1));
    slates_rt::futures::yield_now().await;
  }
  crate::state::with_state(|state| {
    let _ = run.texts_landed((0, freed));
    super::hg_run::settle_deferred_if_due(state);
    crate::vcs_store::release_excess_extents(state);
  })?;
  Some(Ok(()))
}

/// Splits existing `prev` deferred entries and incoming `contents` into `(next_deferred,
/// active_windows, next_bytes, ready_to_release)`: ONLY genuinely needed `based_later` entries
/// whose unique new resolved windows fit within `budget` enter `next_deferred` and
/// `active_windows` (`next_bytes` is the exact unique-window sum `<= budget`); all non-needed
/// entries (including multi-window bystanders sharing one window) enter `ready_to_release` so
/// `let_go_landed_slice_paced_excluding` frees their non-active windows immediately.
fn partition_active_base_entries(
  content: &slates_vcs::ContentStore,
  prev: Vec<slates_hg::filerev::FileContents>,
  contents: Vec<slates_hg::filerev::FileContents>,
  intake: Option<&Intake>,
  budget: u64,
) -> (
  Vec<slates_hg::filerev::FileContents>,
  HashSet<slates_vcs::ContentId>,
  u64,
  Vec<slates_hg::filerev::FileContents>,
) {
  let mut active_windows = HashSet::new();
  let mut retained_bytes = 0_u64;
  let mut next_deferred = Vec::new();
  let mut ready = Vec::new();
  for entry in prev.into_iter().chain(contents) {
    let needed =
      intake.is_some_and(|taking| taking.active_file_base_needed(&entry.path, &entry.node));
    if needed {
      let (new_windows, add_bytes) = entry_unique_new_windows(content, &entry, &active_windows);
      if retained_bytes.saturating_add(add_bytes) <= budget {
        retained_bytes = retained_bytes.saturating_add(add_bytes);
        active_windows.extend(new_windows);
        next_deferred.push(entry);
        continue;
      }
    }
    ready.push(entry);
  }
  (next_deferred, active_windows, retained_bytes, ready)
}

/// Partitions `deferred.entries` and incoming `contents` against currently needed `based_later`
/// file bases: releases every non-needed entry immediately (excluding individual windows in
/// `deferred.active_windows`) and retains only still-needed bases strictly within `deferred.budget`.
fn filter_active_file_bases(
  state: &mut ShardState,
  contents: Vec<slates_hg::filerev::FileContents>,
  intake: Option<&Intake>,
  deferred: &mut DeferredFileBases,
) -> Vec<slates_hg::filerev::FileContents> {
  if deferred.budget == 0 && deferred.entries.is_empty() {
    deferred.active_windows.clear();
    deferred.bytes = 0;
    return contents;
  }
  vcs_store::lent_state(state, |state| {
    let prev = core::mem::take(&mut deferred.entries);
    let Some(content) = state.vcs_stores.content() else {
      deferred.active_windows.clear();
      deferred.bytes = 0;
      let mut out = prev;
      out.extend(contents);
      return out;
    };
    let (next_deferred, active_windows, next_bytes, ready) =
      partition_active_base_entries(content, prev, contents, intake, deferred.budget);
    deferred.entries = next_deferred;
    deferred.active_windows = active_windows;
    deferred.bytes = next_bytes;
    ready
  })
}

/// Lets go of `to_release` from `ContentStore` in A-783 paced slices (excluding individual windows
/// in `excluded`, awaiting `image_resumed` whenever the shard image is paused so zero entries
/// leak), updates `run.texts_landed`, records `PUSH_HELD_HIGH_BYTES` / `PUSH_TEXTS_HIGH_BYTES`,
/// and settles deferred arena frees when due.
async fn let_go_entries_paced(
  run: &mut super::hg_run::Run,
  to_release: Vec<slates_hg::filerev::FileContents>,
  kept: u64,
  excluded: &[&HashSet<slates_vcs::ContentId>],
  costs: &mut vcs_store::TurnCosts,
) -> Option<()> {
  let mut freed = 0u64;
  let mut at = 0usize;
  while let Some(rest) = to_release.get(at..).filter(|rest| !rest.is_empty()) {
    crate::content_holder::image_resumed().await;
    let step = crate::state::with_state(|state| {
      if crate::content_holder::image_paused(state) {
        return None;
      }
      Some(super::hg_run::let_go_landed_slice_paced_excluding(
        state, rest, excluded, costs,
      ))
    })?;
    let Some((more, taken)) = step else {
      continue;
    };
    freed = freed.saturating_add(more);
    at = at.saturating_add(taken.max(1));
    slates_rt::futures::yield_now().await;
  }
  crate::state::with_state(|state| {
    run.texts_noted(state, (kept, freed));
    super::hg_run::settle_deferred_if_due(state);
  })
}

/// Derived retention budget for active `based_later` file bases across `segment_let_go`
/// (`segment_resident_bytes / 2`, floored at `segment_bytes`, clamped by remaining admission; R3).
fn active_base_defer_budget(room_left: u64) -> u64 {
  crate::state::with_state(|state| {
    let slice = super::hg_run::segment_bytes(state);
    let resident = super::hg_run::segment_resident_bytes(state);
    let bound = resident.checked_div(2).unwrap_or(slice).max(slice);
    room_left.min(bound)
  })
  .unwrap_or(0)
}

/// Drains any remaining deferred active-base file entries unconditionally once intake reaches
/// `Stepped::Done` so zero non-tip file windows survive past `take_sliced`, while preserving any
/// window retained by `TipRetain` (`tip_windows`).
async fn release_deferred_file_bases(
  run: &mut super::hg_run::Run,
  deferred: &mut DeferredFileBases,
  tip_windows: Option<&HashSet<slates_vcs::ContentId>>,
  costs: &mut vcs_store::TurnCosts,
) -> Option<()> {
  deferred.active_windows.clear();
  deferred.bytes = 0;
  if deferred.entries.is_empty() {
    return Some(());
  }
  let entries = core::mem::take(&mut deferred.entries);
  let excluded: &[&HashSet<slates_vcs::ContentId>] = match tip_windows.as_ref() {
    Some(tip) if !tip.is_empty() => core::slice::from_ref(tip),
    _ => &[],
  };
  let_go_entries_paced(run, entries, 0, excluded, costs).await
}

/// Lets go of a landed segment's file texts a slice a borrow, yielding between
/// (`hg_run::let_go_landed_slice_paced_excluding`: a copy slice of bytes, a revision at least,
/// under A-783 adaptive pacing), optionally retaining bounded tip files resident until
/// `let_go_committed` and deferring active `based_later` file bases until `last_on_base` commits,
/// and settling deferred arena frees via `hg_run::settle_deferred_if_due` whenever held frees
/// reach one disk segment.
async fn segment_let_go(
  run: &mut super::hg_run::Run,
  contents: Vec<slates_hg::filerev::FileContents>,
  kept: u64,
  taking: &mut Taking,
  deferred: &mut DeferredFileBases,
) -> Option<()> {
  let to_release = crate::state::with_state(|state| {
    let tip_filtered = match taking.tip_retain.as_mut().filter(|retain| {
      (!retain.nodes.is_empty() && retain.budget > 0) || !retain.windows.is_empty()
    }) {
      Some(retain) => filter_tip_retained(state, contents, retain),
      None => contents,
    };
    filter_active_file_bases(state, tip_filtered, taking.intake.as_ref(), deferred)
  })?;
  let active = &deferred.active_windows;
  let pair: [&HashSet<slates_vcs::ContentId>; 2];
  let excluded: &[&HashSet<slates_vcs::ContentId>] =
    match taking.tip_retain.as_ref().map(|retain| &retain.windows) {
      Some(tip) if !tip.is_empty() => {
        pair = [active, tip];
        &pair
      }
      _ if !active.is_empty() => core::slice::from_ref(&active),
      _ => &[],
    };
  let_go_entries_paced(run, to_release, kept, excluded, &mut taking.let_go_costs).await
}

/// Counter: the turns a push's or an import's segment payloads were made into stock's revlog chunks in ([`chunk_turn`];
/// goal 93, main's ruling (b)). Format: a counter name in the status report.
pub(crate) const SEGMENT_CHUNK_TURNS: &str = "vcs.hg.segment_chunk_turns";
/// Counter: the most plain bytes one step of that chunking compressed, kept as a maximum: held to the shard's copy slice
/// (main's ruling (b), its condition (1)). Format: a counter name in the status report.
pub(crate) const COMPRESS_BYTES_MOST: &str = "vcs.hg.segment_compress_bytes_most";
/// Counter: the most bytes one step of that chunking compressed past the copy slice it was given, kept as a maximum:
/// zero but where a step's first unit is a short text longer than its slice. Format: a counter name in the status report.
pub(crate) const COMPRESS_PAST_BUDGET_MOST: &str = "vcs.hg.segment_compress_past_budget_most";
/// Counter: the plain bytes of the deltas made into chunks. Format: a counter name in the status report.
pub(crate) const COMPRESS_PLAIN_BYTES: &str = "vcs.hg.segment_compress_plain_bytes";
/// Counter: the bytes their chunks took: against [`COMPRESS_PLAIN_BYTES`], what keeping them as chunks saves. Format: a
/// counter name in the status report.
pub(crate) const COMPRESS_STORED_BYTES: &str = "vcs.hg.segment_compress_stored_bytes";
/// Counter: the nanoseconds that chunking took, on the shard's clock. Format: a counter name in the status report.
pub(crate) const COMPRESS_NS: &str = "vcs.hg.segment_compress_ns";

/// One contiguous slice of a segment's deltas packed for multi-shard zstd compression via
/// [`crate::xshard::scatter_compute`]: total step cost (`sum(delta.len().max(1))`) is strictly
/// bounded by `budget` (`copy_slice_bytes`), so every worker shard completes one item in a single
/// copy-slice turn without exceeding the shard work bound.
struct ChunkSlice {
  /// Lightweight kept-text entries carrying rebased delta ranges inside `bytes`.
  texts: Vec<slates_hg::push::intake::KeptText>,
  /// Concatenated plain delta bytes referenced by `texts` (`<= budget` bytes).
  bytes: Vec<u8>,
  /// Per-step plain-byte budget (`copy_slice_bytes`), enforced inside `Chunked::step`.
  budget: u64,
}

/// Completed zstd chunks and telemetry for one [`ChunkSlice`].
struct ChunkSliceDone {
  /// Stored revlog chunks laid in revision order.
  payload: Vec<u8>,
  /// Per-revision chunk ranges relative to `payload`.
  places: Vec<core::ops::Range<u64>>,
  /// Plain delta bytes compressed in this slice.
  plain: u64,
  /// Maximum plain bytes compressed in any single `Chunked::step`.
  most_step: u64,
  /// Maximum plain bytes compressed past `budget` in any single step.
  most_past: u64,
  /// Steps executed by `Chunked::step`.
  steps: u64,
}

/// Aggregated chunking counters across scattered waves and any cooperatively stepped large deltas.
#[derive(Default)]
struct ChunkStats {
  /// Total plain delta bytes compressed.
  plain: u64,
  /// Total stored revlog chunk bytes produced.
  stored: u64,
  /// Maximum plain bytes compressed in any single step.
  most_step: u64,
  /// Maximum plain bytes compressed past the copy slice budget.
  most_past: u64,
  /// Total steps executed across slices.
  steps: u64,
}

impl ChunkStats {
  /// Folds one completed chunk slice or cooperatively compressed large delta into `self`.
  fn fold(&mut self, (plain, most_step, most_past, steps): (u64, u64, u64, u64)) {
    self.plain = self.plain.saturating_add(plain);
    self.most_step = self.most_step.max(most_step);
    self.most_past = self.most_past.max(most_past);
    self.steps = self.steps.saturating_add(steps);
  }
}

/// Plain delta length of one kept revision.
fn delta_plain_bytes(kept: &slates_hg::push::intake::KeptText) -> u64 {
  kept.place.end.saturating_sub(kept.place.start)
}

/// `Chunked::step` budget cost of one kept revision (matching `plain.len().max(1)` in `Chunked`).
fn delta_step_cost(kept: &slates_hg::push::intake::KeptText) -> u64 {
  delta_plain_bytes(kept).max(1)
}

/// Total plain delta bytes across `texts`.
fn total_plain_bytes(texts: &[slates_hg::push::intake::KeptText]) -> u64 {
  texts.iter().fold(0u64, |acc, kept| {
    acc.saturating_add(delta_plain_bytes(kept))
  })
}

/// Appends one kept delta's bytes from `slice` onto `part` with its rebased range. Returns `None`
/// when the range exceeds `slice` or `usize`.
fn push_chunk_entry(
  part: &mut ChunkSlice,
  kept: &slates_hg::push::intake::KeptText,
  slice: &[u8],
) -> Option<()> {
  let start = usize::try_from(kept.place.start).ok()?;
  let end = usize::try_from(kept.place.end).ok()?;
  let delta = slice.get(start..end)?;
  let from = u64::try_from(part.bytes.len()).unwrap_or(u64::MAX);
  part.bytes.extend_from_slice(delta);
  let to = u64::try_from(part.bytes.len()).unwrap_or(u64::MAX);
  part.texts.push(slates_hg::push::intake::KeptText {
    path: Vec::new(),
    node: [0; 20],
    identity: [0; 32],
    len: kept.len,
    base: None,
    place: from..to,
  });
  Some(())
}

/// Target per-slice step cost for the contiguous run of `<= budget` deltas starting at `at`:
/// balanced across `parts` shards while strictly capped at `budget` (one copy slice per worker
/// turn).
fn wave_slice_target(
  texts: &[slates_hg::push::intake::KeptText],
  at: usize,
  parts: usize,
  budget: u64,
) -> u64 {
  let run_cost = texts
    .get(at..)
    .unwrap_or(&[])
    .iter()
    .map(delta_step_cost)
    .take_while(|&cost| cost <= budget)
    .fold(0u64, u64::saturating_add);
  let part_count = u64::try_from(parts).unwrap_or(1).max(1);
  run_cost.div_ceil(part_count).min(budget).max(1)
}

/// Packs one bounded wave of at most `max_slices` copy-slice-bounded [`ChunkSlice`] items from
/// `texts[at..]`, stopping before any single delta whose step cost exceeds `budget` (which is
/// stepped cooperatively instead) and yielding on the origin shard every `budget` bytes copied.
async fn pack_chunk_wave(
  (texts, slice): (&[slates_hg::push::intake::KeptText], &[u8]),
  start: usize,
  max_slices: usize,
  budget: u64,
) -> Option<(Vec<ChunkSlice>, usize)> {
  let target = wave_slice_target(texts, start, max_slices, budget);
  let mut slices = Vec::with_capacity(max_slices);
  let mut current = ChunkSlice {
    texts: Vec::new(),
    bytes: Vec::new(),
    budget,
  };
  let mut current_cost = 0u64;
  let mut copied_turn = 0u64;
  let mut at = start;
  while let Some(kept) = texts.get(at) {
    let cost = delta_step_cost(kept);
    if cost > budget {
      break;
    }
    if !current.texts.is_empty() && current_cost.saturating_add(cost) > target {
      slices.push(current);
      if slices.len() >= max_slices {
        return Some((slices, at));
      }
      current = ChunkSlice {
        texts: Vec::new(),
        bytes: Vec::new(),
        budget,
      };
      current_cost = 0;
    }
    push_chunk_entry(&mut current, kept, slice)?;
    current_cost = current_cost.saturating_add(cost);
    copied_turn = copied_turn.saturating_add(delta_plain_bytes(kept));
    at = at.saturating_add(1);
    if copied_turn >= budget {
      copied_turn = 0;
      slates_rt::futures::yield_now().await;
    }
  }
  if !current.texts.is_empty() {
    slices.push(current);
  }
  Some((slices, at))
}

/// Pre-computes exact `(rev_range, plain_bytes, step_budget)` slices for [`pack_bulk_chunk_wave`]
/// so each [`ChunkSlice::bytes`] allocates exact capacity once with zero exponential `Vec` growth.
fn plan_bulk_chunk_slices(
  texts: &[slates_hg::push::intake::KeptText],
  start: usize,
  max_slices: usize,
  target: u64,
) -> Vec<(core::ops::Range<usize>, usize, u64)> {
  let mut plan = Vec::with_capacity(max_slices);
  let mut from = start;
  let mut cur_cost = 0u64;
  let mut cur_plain = 0usize;
  for (offset, kept) in texts.get(start..).unwrap_or(&[]).iter().enumerate() {
    let at = start.saturating_add(offset);
    let cost = delta_step_cost(kept);
    let plain = usize::try_from(delta_plain_bytes(kept)).unwrap_or(usize::MAX);
    if at > from
      && plan.len().saturating_add(1) < max_slices
      && cur_cost.saturating_add(cost) > target
    {
      plan.push((from..at, cur_plain, cur_cost.max(target)));
      from = at;
      cur_cost = 0;
      cur_plain = 0;
    }
    cur_cost = cur_cost.saturating_add(cost);
    cur_plain = cur_plain.saturating_add(plain);
  }
  if from < texts.len() {
    plan.push((from..texts.len(), cur_plain, cur_cost.max(target)));
  }
  plan
}

/// A copy on the origin shard under A-783's paced turn: one copy slice a unit, the shard given up only where another
/// task waits or the turn reached its ceiling.
struct PacedCopy {
  /// The shard's copy slice, bytes.
  slice: u64,
  /// Bytes copied since the turn was last asked.
  copied: u64,
  quantum_ns: u64,
  costs: vcs_store::TurnCosts,
  turn: slates_pace::Step,
}

impl PacedCopy {
  fn begin(slice: u64) -> Self {
    let quantum_ns = crate::state::with_state(|state| vcs_store::hg_import::quantum_of(state))
      .unwrap_or(crate::config::STEP_QUANTUM_CEILING_NS);
    Self {
      slice: slice.max(1),
      copied: 0,
      quantum_ns,
      costs: vcs_store::TurnCosts::ZERO,
      turn: vcs_store::paced_turn(quantum_ns, slates_rt::futures::now_ns()),
    }
  }

  /// Appends `bytes` onto `dest`, asking the turn for more after each copy slice.
  async fn append(&mut self, dest: &mut Vec<u8>, bytes: &[u8]) {
    let piece = usize::try_from(self.slice).unwrap_or(usize::MAX);
    for chunk in bytes.chunks(piece) {
      dest.extend_from_slice(chunk);
      self.copied = self
        .copied
        .saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
      if self.copied < self.slice {
        continue;
      }
      self.copied = 0;
      if !self.turn.more(vcs_store::ANSWER_STEP, &mut self.costs) {
        self
          .turn
          .close(slates_rt::futures::now_ns(), &mut self.costs);
        slates_rt::futures::yield_now().await;
        self.turn = vcs_store::paced_turn(self.quantum_ns, slates_rt::futures::now_ns());
      }
    }
  }
}

/// Paced variant of [`push_chunk_entry`] for coarse `BulkPool` slices that may contain multi-MiB
/// deltas.
async fn push_chunk_entry_paced(
  part: &mut ChunkSlice,
  kept: &slates_hg::push::intake::KeptText,
  slice: &[u8],
  copy: &mut PacedCopy,
) -> Option<()> {
  let start = usize::try_from(kept.place.start).ok()?;
  let end = usize::try_from(kept.place.end).ok()?;
  let delta = slice.get(start..end)?;
  let from = u64::try_from(part.bytes.len()).unwrap_or(u64::MAX);
  copy.append(&mut part.bytes, delta).await;
  let to = u64::try_from(part.bytes.len()).unwrap_or(u64::MAX);
  part.texts.push(slates_hg::push::intake::KeptText {
    path: Vec::new(),
    node: [0; 20],
    identity: [0; 32],
    len: kept.len,
    base: None,
    place: from..to,
  });
  Some(())
}

/// Packs an entire segment's deltas from `texts[start..]` into at most `bulk_workers` coarse
/// [`ChunkSlice`] items for one single `BulkPool` wave (R3: target per slice
/// `max(budget, total_cost / bulk_workers)`), using fallible exact preallocation and one paced copy
/// ([`PacedCopy`]) on the origin shard while helpers compress each slice deterministically via
/// `Chunked::step` (bit-identical to stepped shard compression at any budget).
async fn pack_bulk_chunk_wave(
  (texts, slice): (&[slates_hg::push::intake::KeptText], &[u8]),
  start: usize,
  bulk_workers: usize,
  budget: u64,
) -> Option<(Vec<ChunkSlice>, usize)> {
  let max_slices = bulk_workers.max(1);
  let total_cost = texts
    .get(start..)
    .unwrap_or(&[])
    .iter()
    .map(delta_step_cost)
    .fold(0u64, u64::saturating_add);
  let target = total_cost
    .div_ceil(u64::try_from(max_slices).unwrap_or(1))
    .max(budget)
    .max(1);
  let plan = plan_bulk_chunk_slices(texts, start, max_slices, target);
  let mut slices = Vec::new();
  slices.try_reserve_exact(plan.len()).ok()?;
  let mut copy = PacedCopy::begin(budget);
  let mut at = start;
  for (range, plain_cap, slice_budget) in plan {
    let mut part_texts = Vec::new();
    part_texts.try_reserve_exact(range.len()).ok()?;
    let mut part_bytes = Vec::new();
    part_bytes.try_reserve_exact(plain_cap).ok()?;
    let mut part = ChunkSlice {
      texts: part_texts,
      bytes: part_bytes,
      budget: slice_budget,
    };
    for kept in texts.get(range.clone())? {
      push_chunk_entry_paced(&mut part, kept, slice, &mut copy).await?;
      at = at.saturating_add(1);
    }
    slices.push(part);
  }
  Some((slices, at))
}

/// Compresses one [`ChunkSlice`] (copy-slice-bounded on daemon shards, or coarse whole-worker
/// slice on parked `BulkPool` helpers) using one `Chunked` zstd context, freeing the input plain
/// buffer before returning [`ChunkSliceDone`].
fn compress_chunk_slice(
  part: ChunkSlice,
) -> Result<ChunkSliceDone, slates_hg::revlog_chunk::ChunkRefused> {
  let mut chunked = slates_hg::push::chunked::Chunked::begin(part.texts.len())?;
  let mut steps = 0u64;
  loop {
    steps = steps.saturating_add(1);
    if !chunked.step((&part.texts, &part.bytes), part.budget)? {
      break;
    }
  }
  drop(part);
  let (plain, _) = chunked.bytes();
  let most_step = chunked.most_step();
  let most_past = chunked.most_past();
  let (payload, places) = chunked.finish();
  Ok(ChunkSliceDone {
    payload,
    places,
    plain,
    most_step,
    most_past,
    steps,
  })
}

/// Appends `bytes` onto `dest` in copy-slice-bounded pieces, yielding on the origin shard whenever
/// `copied_turn` reaches `budget`.
async fn append_bytes_paced(dest: &mut Vec<u8>, bytes: &[u8], budget: u64, copied_turn: &mut u64) {
  let piece_len = usize::try_from(budget).unwrap_or(usize::MAX).max(1);
  for chunk in bytes.chunks(piece_len) {
    dest.extend_from_slice(chunk);
    *copied_turn = copied_turn.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
    if *copied_turn >= budget {
      *copied_turn = 0;
      slates_rt::futures::yield_now().await;
    }
  }
}

/// Appends one wave's scattered [`ChunkSliceDone`] results onto `out` in original order, dropping
/// each slice's payload immediately as it is copied and yielding every `budget` bytes copied.
async fn merge_chunk_wave(
  done: Vec<Result<ChunkSliceDone, slates_hg::revlog_chunk::ChunkRefused>>,
  out: &mut super::hg_run::Chunks,
  stats: &mut ChunkStats,
  budget: u64,
) -> Option<()> {
  let (extra_bytes, extra_places) = done.iter().fold((0usize, 0usize), |(bytes, places), item| {
    if let Ok(part) = item {
      (
        bytes.saturating_add(part.payload.len()),
        places.saturating_add(part.places.len()),
      )
    } else {
      (bytes, places)
    }
  });
  out.0.try_reserve_exact(extra_bytes).ok()?;
  out.1.try_reserve_exact(extra_places).ok()?;
  let mut copied_turn = 0u64;
  for item in done {
    let part = item.ok()?;
    let offset = u64::try_from(out.0.len()).unwrap_or(u64::MAX);
    append_bytes_paced(&mut out.0, &part.payload, budget, &mut copied_turn).await;
    for range in part.places {
      out
        .1
        .push(range.start.saturating_add(offset)..range.end.saturating_add(offset));
    }
    stats.fold((part.plain, part.most_step, part.most_past, part.steps));
  }
  stats.stored = u64::try_from(out.0.len()).unwrap_or(u64::MAX);
  Some(())
}

/// Cooperatively compresses one large single delta (`> budget`) on the origin shard one copy slice
/// per turn, appending its chunk into `out` and folding its step bounds into `stats`.
async fn compress_large_delta_paced(
  kept: &slates_hg::push::intake::KeptText,
  slice: &[u8],
  out: &mut super::hg_run::Chunks,
  stats: &mut ChunkStats,
  (budget, costs): (u64, &mut vcs_store::TurnCosts),
) -> Option<bool> {
  let Ok(mut chunked) = slates_hg::push::chunked::Chunked::begin(1) else {
    return Some(false);
  };
  let one = core::slice::from_ref(kept);
  let mut steps = 0u64;
  loop {
    let stepped = crate::state::with_state(|state| {
      let quantum = vcs_store::hg_import::quantum_of(state);
      let mut paced = vcs_store::paced_turn(quantum, slates_rt::futures::now_ns());
      let res = loop {
        if !paced.more(vcs_store::ANSWER_STEP, costs) {
          break Ok(true);
        }
        steps = steps.saturating_add(1);
        match chunked.step((one, slice), budget) {
          Ok(true) => {}
          other => break other,
        }
      };
      paced.close(slates_rt::futures::now_ns(), costs);
      res
    })?;
    match stepped {
      Ok(true) => slates_rt::futures::yield_now().await,
      Ok(false) => break,
      Err(_) => return Some(false),
    }
  }
  let (plain, _) = chunked.bytes();
  let (most_step, most_past) = (chunked.most_step(), chunked.most_past());
  let (payload, places) = chunked.finish();
  let offset = u64::try_from(out.0.len()).unwrap_or(u64::MAX);
  let mut copied_turn = 0u64;
  append_bytes_paced(&mut out.0, &payload, budget, &mut copied_turn).await;
  for range in places {
    out
      .1
      .push(range.start.saturating_add(offset)..range.end.saturating_add(offset));
  }
  stats.fold((plain, most_step, most_past, steps));
  stats.stored = u64::try_from(out.0.len()).unwrap_or(u64::MAX);
  Some(true)
}

/// Shape: minimum deltas needed to parallelize zstd revlog chunk compression across workers
/// (a single delta cannot be split across workers).
const MIN_SCATTER_DELTAS: usize = 2;

/// Result of compressing one [`ChunkSlice`].
type ChunkSliceResult = Result<ChunkSliceDone, slates_hg::revlog_chunk::ChunkRefused>;

/// In-flight remote scatter handle compressing a wave of [`ChunkSlice`] items.
type ChunkScatter =
  crate::xshard::ComputeScatter<ChunkSlice, ChunkSliceResult, fn(ChunkSlice) -> ChunkSliceResult>;

/// Type-erased `Send` future executing one zstd chunk wave on parked `BulkPool` helpers.
type BulkChunkWaveFuture =
  core::pin::Pin<Box<dyn core::future::Future<Output = Vec<ChunkSliceResult>> + Send>>;

/// In-flight wave 0 zstd chunk compression backed by parked `BulkPool` helpers (`W12-A1b`) or
/// remote shards when `BulkPool` has zero workers (R8).
enum PrelaunchedWaveFlight {
  /// Wave 0 already completed during its opening non-blocking poll.
  Ready(Vec<ChunkSliceResult>),
  /// Wave 0 executing across parked `BulkPool` helpers.
  Bulk(BulkChunkWaveFuture),
  /// Wave 0 executing across remote worker shards.
  Remote(ChunkScatter),
}

/// Pre-launched first parallel zstd compression wave running concurrently with owner-shard
/// `record_segment_bytes` inside [`prepare_held_segment`].
struct PrelaunchedChunkWave {
  origin: u16,
  shards: Vec<u16>,
  quantum_ns: u64,
  budget: u64,
  began: u64,
  next_at: usize,
  flight: PrelaunchedWaveFlight,
}

/// Launches one zstd chunk wave onto parked `BulkPool` helpers (polling once so slices dispatch
/// before `record_segment_bytes` starts) or falls back to remote-shard [`ChunkScatter`] when
/// `bulk_workers == 0`.
async fn launch_wave_flight(
  parts: Vec<ChunkSlice>,
  bulk_workers: usize,
  (origin, shards, quantum_ns): (u16, &[u16], u64),
) -> PrelaunchedWaveFlight {
  if bulk_workers > 0 {
    let _ = crate::state::with_state(|state| state.count(HG_PUSH_BULK_POOL_ZSTD_WAVES, 1));
    let mut fut: BulkChunkWaveFuture =
      Box::pin(crate::bulk_pool::run_batch(parts, compress_chunk_slice));
    return match poll_once(fut.as_mut()).await {
      Some(done) => PrelaunchedWaveFlight::Ready(done),
      None => PrelaunchedWaveFlight::Bulk(fut),
    };
  }
  let work: fn(ChunkSlice) -> Result<ChunkSliceDone, slates_hg::revlog_chunk::ChunkRefused> =
    compress_chunk_slice;
  PrelaunchedWaveFlight::Remote(crate::xshard::ComputeScatter::launch_remote(
    origin,
    shards,
    parts,
    |part| u64::try_from(part.bytes.len()).unwrap_or(u64::MAX),
    work,
    quantum_ns,
  ))
}

/// Executes one follow-up zstd chunk wave across parked `BulkPool` helpers or remote shards.
async fn run_chunk_wave(
  parts: Vec<ChunkSlice>,
  bulk_workers: usize,
  (origin, shards, quantum_ns): (u16, &[u16], u64),
) -> Option<Vec<ChunkSliceResult>> {
  if bulk_workers > 0 {
    let _ = crate::state::with_state(|state| state.count(HG_PUSH_BULK_POOL_ZSTD_WAVES, 1));
    return Some(crate::bulk_pool::run_batch(parts, compress_chunk_slice).await);
  }
  crate::xshard::ComputeScatter::launch_remote(
    origin,
    shards,
    parts,
    |part| u64::try_from(part.bytes.len()).unwrap_or(u64::MAX),
    compress_chunk_slice,
    quantum_ns,
  )
  .finish()
  .await
}

/// Awaits `flight` while keeping `verify_pool` workers continuously fed and cooperatively stealing
/// small tail verify items on shard 0.
async fn await_prelaunched_wave(
  flight: PrelaunchedWaveFlight,
  verify_pool: &mut VerifyPool,
) -> Option<Vec<ChunkSliceResult>> {
  match flight {
    PrelaunchedWaveFlight::Ready(done) => Some(done),
    PrelaunchedWaveFlight::Bulk(fut) => {
      let bulk_fut = core::pin::pin!(fut);
      Some(
        verify_pool
          .await_while_pumping_and_stealing(bulk_fut, true)
          .await,
      )
    }
    PrelaunchedWaveFlight::Remote(scatter) => {
      let allow_steal = scatter.local_items() == 0;
      let scatter_fut = core::pin::pin!(scatter.finish());
      verify_pool
        .await_while_pumping_and_stealing(scatter_fut, allow_steal)
        .await
    }
  }
}

/// Packs and launches wave 0 of parallel zstd revlog chunk compression onto parked `BulkPool`
/// helpers (or remote shards) when the segment qualifies (`scatter_workers > 0`, at least
/// [`MIN_SCATTER_DELTAS`] deltas, total plain bytes > `budget`), returning `Some(None)` on
/// single-worker or tiny segments (R8).
async fn launch_chunk_first_wave(
  texts: &[slates_hg::push::intake::KeptText],
  slice: &[u8],
) -> Option<Option<PrelaunchedChunkWave>> {
  let (origin, shards, quantum_ns, budget) = crate::state::with_state(|state| {
    (
      state.shard,
      state.shards.clone(),
      hg_remote_quantum(state),
      state.config.copy_slice_bytes().max(1),
    )
  })?;
  let bulk_workers = crate::bulk_pool::worker_count();
  let scatter_workers = bulk_workers.max(shards.len().saturating_sub(1));
  let total_plain = total_plain_bytes(texts);
  if scatter_workers == 0 || texts.len() < MIN_SCATTER_DELTAS || total_plain <= budget {
    return Some(None);
  }
  let began = slates_rt::futures::now_ns();
  let packed = if bulk_workers > 0 {
    pack_bulk_chunk_wave((texts, slice), 0, bulk_workers, budget).await
  } else {
    // Pack a whole segment's copy-slice-bounded chunks into wave 0 (`segment_bytes / budget`, at
    // least one slice per parallel worker) so zstd compression overlaps `record_segment_bytes` (R3).
    let wave_slices = crate::state::with_state(|state| {
      let seg = super::hg_run::segment_bytes(state);
      usize::try_from(seg.div_ceil(budget))
        .unwrap_or(scatter_workers)
        .max(scatter_workers)
    })?;
    pack_chunk_wave((texts, slice), 0, wave_slices, budget).await
  };
  let Some((parts, next_at)) = packed else {
    return Some(None);
  };
  if parts.is_empty() {
    return Some(None);
  }
  let flight = launch_wave_flight(parts, bulk_workers, (origin, &shards, quantum_ns)).await;
  Some(Some(PrelaunchedChunkWave {
    origin,
    shards,
    quantum_ns,
    budget,
    began,
    next_at,
    flight,
  }))
}

/// Completes a pre-launched wave 0 and any remaining chunk waves for a segment, counting exact
/// compression telemetry identical to [`chunked_scattered`] while keeping `verify_pool` workers
/// fed and cooperatively stealing tail verify items on shard 0 while helpers compress.
async fn finish_chunked_scattered(
  first: PrelaunchedChunkWave,
  (texts, slice): (&[slates_hg::push::intake::KeptText], &[u8]),
  costs: &mut vcs_store::TurnCosts,
  verify_pool: &mut VerifyPool,
) -> Option<Option<super::hg_run::Chunks>> {
  let mut out: super::hg_run::Chunks = (Vec::new(), Vec::with_capacity(texts.len()));
  let mut stats = ChunkStats::default();
  let done0 = await_prelaunched_wave(first.flight, verify_pool).await?;
  if merge_chunk_wave(done0, &mut out, &mut stats, first.budget)
    .await
    .is_none()
  {
    return Some(None);
  }
  chunked_scattered_tail(
    (first.origin, &first.shards, first.quantum_ns, first.budget),
    (texts, slice, first.next_at, first.began),
    (&mut out, &mut stats, costs),
  )
  .await
}

/// Packs the next scattered chunk wave using coarse [`pack_bulk_chunk_wave`] when `bulk_workers`
/// are available, or slice-bounded [`pack_chunk_wave`] on daemon shards otherwise.
async fn pack_next_chunk_wave(
  (texts, slice): (&[slates_hg::push::intake::KeptText], &[u8]),
  start: usize,
  (bulk_workers, wave_workers): (usize, usize),
  budget: u64,
) -> Option<(Vec<ChunkSlice>, usize)> {
  if bulk_workers > 0 {
    pack_bulk_chunk_wave((texts, slice), start, bulk_workers, budget).await
  } else {
    pack_chunk_wave((texts, slice), start, wave_workers, budget).await
  }
}

/// Records chunk compression telemetry counters for a completed segment.
fn record_chunk_stats(stats: &ChunkStats, began: u64) -> Option<()> {
  let ended = slates_rt::futures::now_ns();
  crate::state::with_state(|state| {
    state.count(SEGMENT_CHUNK_TURNS, stats.steps.max(1));
    state.count_max(COMPRESS_BYTES_MOST, stats.most_step);
    state.count_max(COMPRESS_PAST_BUDGET_MOST, stats.most_past);
    state.count(COMPRESS_PLAIN_BYTES, stats.plain);
    state.count(COMPRESS_STORED_BYTES, stats.stored);
    state.count(COMPRESS_NS, ended.saturating_sub(began));
  })
}

/// Runs remaining parallel zstd chunk compression waves starting from `start_at` and records exact
/// chunk telemetry.
async fn chunked_scattered_tail(
  (origin, shards, quantum_ns, budget): (u16, &[u16], u64, u64),
  (texts, slice, start_at, began): (&[slates_hg::push::intake::KeptText], &[u8], usize, u64),
  (out, stats, costs): (
    &mut super::hg_run::Chunks,
    &mut ChunkStats,
    &mut vcs_store::TurnCosts,
  ),
) -> Option<Option<super::hg_run::Chunks>> {
  let mut at = start_at;
  let bulk_workers = crate::bulk_pool::worker_count();
  let wave_workers = bulk_workers.max(shards.len().saturating_sub(1)).max(1);
  while at < texts.len() {
    let Some((parts, next_at)) =
      pack_next_chunk_wave((texts, slice), at, (bulk_workers, wave_workers), budget).await
    else {
      return Some(None);
    };
    if !parts.is_empty() {
      let done = run_chunk_wave(parts, bulk_workers, (origin, shards, quantum_ns)).await?;
      if merge_chunk_wave(done, out, stats, budget).await.is_none() {
        return Some(None);
      }
      at = next_at;
      continue;
    }
    let Some(large) = texts.get(at) else {
      break;
    };
    if !compress_large_delta_paced(large, slice, out, stats, (budget, costs)).await? {
      return Some(None);
    }
    at = at.saturating_add(1);
  }
  record_chunk_stats(stats, began)?;
  Some(Some(core::mem::take(out)))
}

/// Scatters zstd revlog chunk compression across parked `BulkPool` helpers (coarse whole-segment
/// waves) or daemon shards (copy-slice-bounded waves, stepping `> budget` deltas cooperatively on
/// the origin shard), keeping output byte-identical to serial [`chunk_turn`] across all worker
/// counts and budgets (R8).
async fn chunked_scattered(
  (origin, shards, quantum_ns, budget): (u16, &[u16], u64, u64),
  (texts, slice): (&[slates_hg::push::intake::KeptText], &[u8]),
  costs: &mut vcs_store::TurnCosts,
) -> Option<Option<super::hg_run::Chunks>> {
  let began = slates_rt::futures::now_ns();
  let mut out: super::hg_run::Chunks = (Vec::new(), Vec::with_capacity(texts.len()));
  let mut stats = ChunkStats::default();
  chunked_scattered_tail(
    (origin, shards, quantum_ns, budget),
    (texts, slice, 0, began),
    (&mut out, &mut stats, costs),
  )
  .await
}

/// `texts`' deltas at their places in `slice` made into stock's revlog chunks a turn's steps at a time, a yield between
/// turns ([`chunk_turn`]), or scattered across parked `BulkPool` helpers / shards in copy-slice-bounded waves when the
/// segment spans multiple deltas above one copy slice: a push's segment as it lands, and an import's
/// (`vcs_store::hg_import`). The chunks; inner none where zstd refused; `None` when the shard's state is gone.
pub(crate) async fn chunked_paced(
  (texts, slice): (&[slates_hg::push::intake::KeptText], &[u8]),
  costs: &mut vcs_store::TurnCosts,
) -> Option<Option<super::hg_run::Chunks>> {
  let (origin, shards, quantum_ns, budget) = crate::state::with_state(|state| {
    (
      state.shard,
      state.shards.clone(),
      hg_remote_quantum(state),
      state.config.copy_slice_bytes().max(1),
    )
  })?;
  let bulk_workers = crate::bulk_pool::worker_count();
  let scatter_workers = bulk_workers.max(shards.len().saturating_sub(1));
  let total_plain = total_plain_bytes(texts);
  if scatter_workers > 0 && texts.len() >= MIN_SCATTER_DELTAS && total_plain > budget {
    return chunked_scattered((origin, &shards, quantum_ns, budget), (texts, slice), costs).await;
  }
  chunked_here((texts, slice), costs).await
}

/// [`chunked_paced`] on this shard alone, a turn's steps at a time.
async fn chunked_here(
  (texts, slice): (&[slates_hg::push::intake::KeptText], &[u8]),
  costs: &mut vcs_store::TurnCosts,
) -> Option<Option<super::hg_run::Chunks>> {
  let Ok(mut chunked) = slates_hg::push::chunked::Chunked::begin(texts.len()) else {
    return Some(None);
  };
  loop {
    match crate::state::with_state(|state| chunk_turn(state, &mut chunked, (texts, slice), costs))?
    {
      Ok(true) => slates_rt::futures::yield_now().await,
      Ok(false) => return Some(Some(chunked.finish())),
      Err(_) => return Some(None),
    }
  }
}

/// `texts`' deltas at their places in `slice` made into chunks whole, every step at once, counted as [`chunk_turn`]'s
/// are: a test's landing, whose caller holds the shard.
#[cfg(test)]
pub(crate) fn chunked_whole_counted(
  state: &mut ShardState,
  (texts, slice): (&[slates_hg::push::intake::KeptText], &[u8]),
) -> Option<super::hg_run::Chunks> {
  let mut chunked = slates_hg::push::chunked::Chunked::begin(texts.len()).ok()?;
  while chunked.step((texts, slice), u64::MAX).ok()? {}
  let (plain, stored) = chunked.bytes();
  state.count(COMPRESS_PLAIN_BYTES, plain);
  state.count(COMPRESS_STORED_BYTES, stored);
  Some(chunked.finish())
}

/// `segment`'s bytes of `payload`, the changegroup as received; none where its slice is not the payload's.
fn segment_slice<'p>(segment: &PushSegment, payload: &'p [u8]) -> Option<&'p [u8]> {
  let start = usize::try_from(segment.slice.start).ok()?;
  let end = usize::try_from(segment.slice.end).ok()?;
  payload.get(start..end)
}

/// One turn of `chunked`, a segment's payload made into chunks: its steps while the shard's paced turn has room, each
/// compressing at most the shard's copy slice (`copy_slice_bytes`); whether more follow, or zstd's refusal. Counted
/// ([`SEGMENT_CHUNK_TURNS`] and after it).
fn chunk_turn(
  state: &mut ShardState,
  chunked: &mut slates_hg::push::chunked::Chunked,
  (texts, slice): (&[slates_hg::push::intake::KeptText], &[u8]),
  costs: &mut vcs_store::TurnCosts,
) -> Result<bool, slates_hg::revlog_chunk::ChunkRefused> {
  let quantum = hg_paced_quantum(state, costs);
  let budget = state.config.copy_slice_bytes().max(1);
  let began = slates_rt::futures::now_ns();
  let mut paced = vcs_store::paced_turn(quantum, began);
  let (plain_before, stored_before) = chunked.bytes();
  let stepped = loop {
    if !paced.more(vcs_store::ANSWER_STEP, costs) {
      break Ok(true);
    }
    match chunked.step((texts, slice), budget) {
      Ok(true) => {}
      other => break other,
    }
  };
  let ended = slates_rt::futures::now_ns();
  paced.close(ended, costs);
  let (plain, stored) = chunked.bytes();
  state.count(SEGMENT_CHUNK_TURNS, 1);
  state.count_max(COMPRESS_BYTES_MOST, chunked.most_step());
  state.count_max(COMPRESS_PAST_BUDGET_MOST, chunked.most_past());
  state.count(COMPRESS_PLAIN_BYTES, plain.saturating_sub(plain_before));
  state.count(COMPRESS_STORED_BYTES, stored.saturating_sub(stored_before));
  state.count(COMPRESS_NS, ended.saturating_sub(began));
  stepped
}

/// Counter: the turns a push's segment records were written in, a turn's steps under the shard's paced turn each
/// ([`record_turn`]): at least one a segment landed, so a record written in one call is seen. Format: a counter name
/// in the status report.
pub(crate) const SEGMENT_RECORD_TURNS: &str = "vcs.hg.segment_record_turns";

/// One turn of `writer`, a segment's record, over `intake`'s fork: its steps while the shard's paced turn has room
/// (`vcs_store::paced_turn`, A-783, as an intake slice takes its units), the content store lent for the turn alone;
/// whether more steps follow, or the writer's refusal. None where the content store went away. Each turn counted
/// ([`SEGMENT_RECORD_TURNS`]).
fn record_turn(
  state: &mut ShardState,
  intake: &slates_hg::push::intake::Intake,
  writer: &mut slates_hg::import::record::Writer,
  costs: &mut vcs_store::TurnCosts,
) -> Option<Result<bool, slates_hg::import::record::WriteRefused>> {
  let quantum = hg_paced_quantum(state, costs);
  let mut paced = vcs_store::paced_turn(quantum, slates_rt::futures::now_ns());
  let stepped = vcs_store::lent_state(state, |state| {
    let content = state.vcs_stores.content()?;
    Some(loop {
      if !paced.more(vcs_store::ANSWER_STEP, costs) {
        break Ok(true);
      }
      match intake.record_step(writer, content) {
        Ok(true) => {}
        other => break other,
      }
    })
  });
  paced.close(slates_rt::futures::now_ns(), costs);
  state.count(SEGMENT_RECORD_TURNS, 1);
  stepped
}

/// `take_sliced`'s settle: the intake finished into its fork, its delta bases counted. None where the store went away.
fn settled(taking: Taking) -> Option<Forked> {
  let mut forked = taking.finish()?;
  let lookups = forked.fork.rows().counters();
  let sorted_rows = forked.intaken.sorted_run_hg_rows;
  let _ = crate::state::with_state(|state| {
    count_bases(state, &forked.intaken);
    if sorted_rows > 0 {
      state.count(HG_PUSH_SORTED_RUN_ROWS, sorted_rows);
    }
    state.count(INDEX_LOOKUPS, lookups.lookups);
    state.count(INDEX_RUNS_VISITED, lookups.runs_visited);
    state.count(INDEX_RESOLVES, lookups.resolves);
    state.count(INDEX_FILTER_REJECTIONS, lookups.filter_rejections);
  });
  Some(forked)
}

/// Counter: the lookups a push's fork made of its rows over the push, its intake's checks and keeps alike (goal 93:
/// arena-19 put the index seal's reland at 24-35% of push-all under a loaded lane, none on a quiet Studio, r517).
/// Format: a counter name in the status report.
pub(crate) const INDEX_LOOKUPS: &str = "vcs.hg.push_index_lookups";

/// Counter: the runs those lookups visited, a miss every run ([`INDEX_LOOKUPS`]): runs a lookup is the one over the
/// other. Format: a counter name in the status report.
pub(crate) const INDEX_RUNS_VISITED: &str = "vcs.hg.push_index_runs_visited";

/// Counter: the tables those lookups resolved through the store, a run each at most ([`INDEX_LOOKUPS`]; goal 93, r536:
/// under load the reland's cost was a resolve a sealed run). Format: a counter name in the status report.
pub(crate) const INDEX_RESOLVES: &str = "vcs.hg.push_index_resolves";

/// Counter: the runs those lookups passed over on their key filter's word, resolving nothing ([`INDEX_LOOKUPS`]):
/// the filter's non-vacuity counter. Format: a counter name in the status report.
pub(crate) const INDEX_FILTER_REJECTIONS: &str = "vcs.hg.push_index_filter_rejections";

/// Counter: a push admitted its known need up front at its begin, past the room it was first given (main 01a20182's
/// ruling (a) of 2026-11-22 04:23). Format: a counter name in the status report.
pub(crate) const PUSH_NEED_ADMITTED: &str = "vcs.hg.push_need_admitted";

/// Format: slates' words for a push whose known need is past the most its repository could ever be lent on its shard:
/// it could never be taken there, so it is refused at once, never waited for.
pub(crate) const PAST_CEILING: &[u8] =
  b"push refused: it needs more room than its repository could ever be lent on its shard";

/// `taking`'s push admitted its known need up front (main 01a20182's ruling (a) of 2026-11-22 04:23): what its begin holds
/// and what its steps will keep (`Intake::bookkeeping`), with `step`, its first room, for a step's working set. A known
/// need outranks the learned demand that predicts an unknown one, so the push takes it within what others do not hold
/// (the repository's ceiling, `vcs_share::wait::ceiling`): what it must keep past the ceiling is refused, typed; a step's
/// room past it is a step's to wait for, as before. Already admitted as much, nothing changes. Its record names the room
/// it was taken within.
fn admitted_its_need(
  state: &mut ShardState,
  (taking, step): (&mut Taking, u64),
  (room, admitted): (&mut Admission, &mut u64),
) -> Result<(), PushOutcome> {
  let Some(intake) = taking.intake.as_ref() else {
    return Ok(());
  };
  let held = admitted.saturating_sub(room.left());
  let need = need_of(
    state,
    (held, intake.bookkeeping(), intake.widest_full_text()),
    step,
  )?;
  if need <= *admitted {
    return Ok(());
  }
  *room = grown_to(need, held)?;
  *admitted = need;
  taking.room = need;
  state.count(PUSH_NEED_ADMITTED, 1);
  Ok(())
}

/// A push's known need: what it holds and what its steps will keep, with `step` for a step's working set, within the
/// repository's ceiling (`vcs_share::wait::ceiling`); refused, typed, where what it must keep and the least room one of
/// its steps takes (`least`, `Intake::widest_full_text`) are past the ceiling, since it could never be taken there
/// (main 01a20182's (ii) of 2026-11-22 05:01). A step's room past the ceiling beyond that least is the step's to wait for.
fn need_of(
  state: &ShardState,
  (held, bookkeeping, least): (u64, u64, u64),
  step: u64,
) -> Result<u64, PushOutcome> {
  let keeping = held.saturating_add(bookkeeping);
  let ceiling = crate::vcs_share::wait::ceiling(state);
  if keeping.saturating_add(least) > ceiling {
    return Err(past_ceiling());
  }
  Ok(keeping.saturating_add(step).min(ceiling))
}

/// An admission of `need` bytes, `held` of them charged first: what the push already holds.
fn grown_to(need: u64, held: u64) -> Result<Admission, PushOutcome> {
  let mut grown = Admission::new(need);
  grown.charge(held).map_err(|_| past_ceiling())?;
  Ok(grown)
}

/// The intake begun over `changegroup` within `room`, `admitted` the bytes it was last admitted: a begin past its
/// admission begins again in the room the wait gives, since nothing is held before it. The intake, or the push's
/// refusal; none where the store went away.
async fn begun_after_waits(
  repository: RepositoryId,
  changegroup: (Version, Vec<u8>),
  lend: u64,
  (room, admitted): (&mut Admission, &mut u64),
) -> Option<Result<Taking, PushOutcome>> {
  loop {
    let mut tried = *room;
    let begun = crate::state::with_state(|state| {
      begin_intake(state, repository, changegroup.clone(), lend, &mut tried)
    });
    let refused = match begun.flatten()? {
      Ok(taking) => {
        *room = tried;
        return Some(Ok(taking));
      }
      Err(refused) => refused,
    };
    let Some(past) = refused.past_admission() else {
      return Some(Err(PushOutcome::refused(&intake_refused(&refused))));
    };
    match room_after_wait(repository, *admitted, Some(past.asked)).await? {
      Ok(grown) => {
        *admitted = grown;
        *room = Admission::new(grown);
      }
      Err(WaitEnded::PastCeiling) => return Some(Err(past_ceiling())),
      Err(WaitEnded::Patience | WaitEnded::SleepRefused(_)) => {
        return Some(Err(PushOutcome::refused(&intake_refused(&refused))));
      }
    }
  }
}

/// A step of `taking` refused (`refused`): past its admission, it left the intake where it was
/// (`slates_hg::push::intake::Refused::past_admission`), so `room` grows to what the wait gives, what the push holds
/// charged to it first, and the step is taken again; else, or past the wait, the push's refusal. None where the shard's
/// state is gone.
async fn retaken(
  repository: RepositoryId,
  (taking, refused): (&mut Taking, IntakeRefused),
  (room, admitted): (&mut Admission, &mut u64),
) -> Option<Result<(), PushOutcome>> {
  let Some(past) = refused.past_admission() else {
    return Some(Err(intake_outcome(&refused)));
  };
  let held = admitted.saturating_sub(room.left());
  let needed = held.saturating_add(past.asked);
  let grown = match room_after_wait(repository, *admitted, Some(needed)).await? {
    Ok(grown) => grown,
    Err(WaitEnded::PastCeiling) => return Some(Err(past_ceiling())),
    Err(WaitEnded::Patience | WaitEnded::SleepRefused(_)) => {
      return Some(Err(intake_outcome(&refused)));
    }
  };
  let mut regrown = Admission::new(grown);
  if regrown.charge(held).is_err() {
    return Some(Err(intake_outcome(&refused)));
  }
  *admitted = grown;
  *room = regrown;
  // Its record names the room it was taken within, so a replay takes it in the same room.
  taking.room = grown;
  Some(Ok(()))
}

// The tests' hooks, kept on the shard that serves the push, so a test's daemon alone meets them.
#[cfg(test)]
thread_local! {
  /// A test's refusal of the next push's increments held ahead, once, as a content store full for now refuses them
  /// (`BudgetExceeded`), so the push's wait for room is met by use (w-interop's ubuntu find at revision 12,000).
  pub(crate) static TEST_HOLD_REFUSED: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
  /// A test's refusal of the next segment's `prehash_segment_sections`, once (R2 P1: verifies hash/alloc/unpack
  /// refusal on a healthy shard returns Mercurial `UNLANDED` rather than HTTP `503` / `None`).
  pub(crate) static TEST_PREHASH_REFUSED: core::cell::Cell<bool> =
    const { core::cell::Cell::new(false) };
  /// A test's room left to the next push's steps once its begin is taken (0: none), taken once: a learned room leaving
  /// its bookkeeping nothing, as on w-interop's runners.
  pub(crate) static TEST_STEP_ROOM: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Counter: a push whose increments the content store could not hold for now, waiting for room before holding them
/// again (main 01a20182's order of 2026-11-22 03:35). Format: a counter name in the status report.
pub(crate) const HELD_AHEAD_ROOM_WAITS: &str = "vcs.hg.push_held_ahead_room_waits";

#[cfg(test)]
thread_local! {
  /// A test's first room for the next push's intake, taken once (0: none): a stock push's admission made smaller than its
  /// own bookkeeping, as A-724's learned demand made one on w-interop's runner, so the wait is met by use.
  pub(crate) static TEST_FIRST_INTAKE_ROOM: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Counter: a push's intake past its admission that waited for room and was taken again (main 01a20182's ruling of
/// 2026-11-22 03:03). Format: a counter name in the status report.
pub(crate) const INTAKE_ROOM_WAITS: &str = "vcs.hg.push_intake_room_waits";

/// Counter: a push's wait for room ended by its sleep's refusal ([`WaitEnded::SleepRefused`]): zero in every correct
/// use. Format: a counter name in the status report.
pub(crate) const INTAKE_ROOM_WAIT_SLEEP_REFUSED: &str =
  "vcs.hg.push_intake_room_wait_sleep_refused";

/// How a push's wait for room ended without room (`vcs_share::wait`).
#[derive(Clone, Debug, PartialEq, Eq)]
enum WaitEnded {
  /// No room came within the wait's patience: the push's step is answered its own refusal.
  Patience,
  /// Its need is past the most the repository could ever be lent: the push is answered [`PAST_CEILING`].
  PastCeiling,
  /// The runtime refused the wait's sleep (polled off a shard, or by a waker that is no task's): ended at once, since a
  /// turn taken again at once would spin the shard through the wait's patience; the push's step is answered its own
  /// refusal, as past patience, and the end counted ([`INTAKE_ROOM_WAIT_SLEEP_REFUSED`]).
  SleepRefused(slates_rt::RtError),
}

/// The push's refusal past the most its repository could ever be lent ([`PAST_CEILING`]).
fn past_ceiling() -> PushOutcome {
  PushOutcome::refused(&abort(PAST_CEILING.to_vec()))
}

/// Waits for repository `id`'s room to grow past `admitted` and cover `needed` where it is known (`vcs_share::wait`):
/// a push's intake past its admission, or its increments past what the content store can hold now. The room the wait
/// gave; how it ended where it gave none ([`WaitEnded`]); none where the shard's state is gone.
async fn room_after_wait(
  id: RepositoryId,
  admitted: u64,
  needed: Option<u64>,
) -> Option<Result<u64, WaitEnded>> {
  let mut wait = crate::vcs_share::wait::RoomWait::new(admitted, slates_rt::futures::now_ns());
  let _ = crate::state::with_state(|state| state.count(INTAKE_ROOM_WAITS, 1));
  loop {
    let waited = crate::state::with_state(|state| {
      wait.turn(
        state,
        id,
        (
          needed,
          slates_rt::futures::now_ns(),
          crate::daemon::HEARTBEAT_NS,
        ),
      )
    })?;
    match waited {
      crate::vcs_share::wait::Waited::Again(room) => return Some(Ok(room)),
      crate::vcs_share::wait::Waited::Wait(ns) => {
        if let Err(refused) = slates_rt::futures::sleep(ns).await {
          crate::state::with_state(|state| state.count(INTAKE_ROOM_WAIT_SLEEP_REFUSED, 1));
          return Some(Err(WaitEnded::SleepRefused(refused)));
        }
      }
      crate::vcs_share::wait::Waited::GiveUp => {
        // Named in the daemon's log with its numbers, so a run that meets it says what the push needed against the
        // room and ceiling its patience ran out under (main 01a20182's order of 2026-11-22 04:15).
        let _ = crate::state::with_state(|state| {
          let ceiling = crate::vcs_share::wait::ceiling(state);
          let room = crate::vcs_share::room(state, id).bytes;
          slates_machine::log_line!(
            "slates-server: a push's intake waited for room and gave up: it needed {needed:?} bytes, was admitted \
             {admitted}, the repository's room is {room} and its ceiling {ceiling}"
          );
        });
        return Some(Err(WaitEnded::Patience));
      }
      crate::vcs_share::wait::Waited::PastCeiling => {
        let _ = crate::state::with_state(|state| {
          let ceiling = crate::vcs_share::wait::ceiling(state);
          slates_machine::log_line!(
            "slates-server: a push's intake needs more than its repository could ever be lent: it needed {needed:?} \
             bytes, was admitted {admitted}, the ceiling is {ceiling}"
          );
        });
        return Some(Err(WaitEnded::PastCeiling));
      }
    }
  }
}

/// Counted: the changelog's and the manifests' texts a push's intake asked of the node's changeset store, let go once
/// landed (goal 93, C1 (1) P5): a delta's base, or the manifest a new one is kept as a delta against. Format: a counter
/// name in the status report.
pub(crate) const LOG_TEXTS_ASKED: &str = "vcs.hg.push_log_texts_asked";

/// Counted most: the most [`LOG_TEXTS_ASKED`] one push's intake asked. Format: a counter name in the status report.
pub(crate) const MOST_LOG_TEXTS_ASKED: &str = "vcs.hg.push_log_texts_asked_most";

/// Counted: of [`LOG_TEXTS_ASKED`], a manifest's base asked again, once, because a row above its chain's let-go link
/// was let go between the ask and its use (a segment landed between the slices; main's ruling of 2026-11-27). Format: a
/// counter name in the status report.
pub(crate) const LOG_TEXTS_REASKED: &str = "vcs.hg.push_log_texts_reasked";

/// Counted: of [`LOG_TEXTS_ASKED`], the parent manifest's read-back, named apart: the manifest the fork holds last, which
/// a new manifest's row is kept as a delta against, asked where it is not also the delta's base (goal 93, C1 (1) P5).
/// Format: a counter name in the status report.
pub(crate) const PREVIOUS_MANIFESTS_ASKED: &str = "vcs.hg.push_previous_manifests_asked";

/// Counted most: the most [`PREVIOUS_MANIFESTS_ASKED`] one push's intake asked. Format: a counter name in the status
/// report.
pub(crate) const MOST_PREVIOUS_MANIFESTS_ASKED: &str = "vcs.hg.push_previous_manifests_asked_most";

/// Counter: a push's file delta bases asked of the node's changeset store: revisions landed before it whose windows were
/// let go (goal 93, C1 (2): every other base is read from the fork's rows). Format: a counter name in the status report.
pub(crate) const BASE_STORE_READS: &str = "vcs.hg.push_base_store_reads";

/// Counter: of [`BASE_STORE_READS`], a base asked again because its windows went again after it was brought back,
/// once a revision at most (main's once rule of 2026-11-27). Format: a counter name in the status report.
pub(crate) const BASE_STORE_REASKED: &str = "vcs.hg.push_base_store_reasked";

/// Counter: the most runs only a push's fork held where no merge was due (goal 93, the index seal's reland), the most of
/// every push's: what a lookup of a new row walked past its parent's runs, within `slates_vcs::Index::tiered_due`'s
/// bound of ⌊log₃(the fork's own tables' bytes ÷ the fewest a seal writes)⌋ + 1. Format: a counter name in the status
/// report.
pub(crate) const MOST_OWN_RUNS: &str = "vcs.hg.push_most_own_runs";

/// Counter: the most runs only a push's fork held after any of its steps, a merge due or under way: at most one past
/// [`MOST_OWN_RUNS`]'s bound (r618). Format: a counter name in the status report.
pub(crate) const MOST_OWN_RUNS_IN_FLIGHT: &str = "vcs.hg.push_most_own_runs_in_flight";

/// Counter: a push's fork's runs merged by the size-tiered rule as it sealed them (goal 93, the index seal's reland),
/// so [`MOST_OWN_RUNS`] is not met by sealing nothing. Format: a counter name in the status report.
pub(crate) const TIERED_MERGES: &str = "vcs.hg.push_tiered_merges";

/// Counts the file delta bases a push's intake asked of the store ([`BASE_STORE_READS`]) and how its fork's runs were
/// kept ([`MOST_OWN_RUNS`], [`TIERED_MERGES`]).
fn count_bases(state: &mut ShardState, intaken: &slates_hg::push::intake::Intaken) {
  state.count(BASE_STORE_READS, intaken.base_store_reads);
  state.count(BASE_STORE_REASKED, intaken.base_store_reasked);
  state.count(LOG_TEXTS_ASKED, intaken.log_texts_asked);
  state.count(LOG_TEXTS_REASKED, intaken.log_texts_reasked);
  state.count_max(MOST_LOG_TEXTS_ASKED, intaken.log_texts_asked);
  state.count(PREVIOUS_MANIFESTS_ASKED, intaken.previous_manifests_asked);
  state.count_max(
    MOST_PREVIOUS_MANIFESTS_ASKED,
    intaken.previous_manifests_asked,
  );
  state.count_max(MOST_OWN_RUNS, intaken.most_own_runs);
  state.count_max(MOST_OWN_RUNS_IN_FLIGHT, intaken.most_own_runs_in_flight);
  state.count(TIERED_MERGES, intaken.tiered_merges);
}

/// The refusal of a whole changegroup's intake that wanted bytes `range` (`slates_hg::framing`): past its end, a
/// truncation.
fn whole_wanted(payload: &[u8], range: core::ops::Range<u64>) -> IntakeRefused {
  IntakeRefused::Unverified(Unverified::Changegroup(
    slates_hg::changegroup::Refusal::Truncated(slates_hg::Truncated {
      what: "changegroup",
      at: range.start,
      needed: range.end.saturating_sub(range.start),
      left: u64::try_from(payload.len())
        .unwrap_or(u64::MAX)
        .saturating_sub(range.start),
    }),
  ))
}

/// Why a made changeset's changegroup was not taken into a fork ([`take_made`]).
pub(crate) enum MadeTake {
  /// The intake refused the changegroup, in its words.
  Refused(Box<Refused>),
  /// The node's changeset store left a want of the intake unanswered (a delta base of the parent's, let go once its
  /// push landed): the store's own typed refusal, never taken for the version not being the head.
  Store(vcs_store::hg_view::StoreUnanswered),
  /// The repository's store is not held here, or the shard's state went away.
  Gone,
}

/// Written out rather than derived, as `hg_made::Unmade`'s is: a refusal's words are all that read its fields, and
/// dead-code analysis ignores derived impls; the output is the derived one's.
impl core::fmt::Debug for MadeTake {
  fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    match self {
      MadeTake::Refused(refused) => formatter.debug_tuple("Refused").field(refused).finish(),
      MadeTake::Store(why) => formatter.debug_tuple("Store").field(why).finish(),
      MadeTake::Gone => formatter.write_str("Gone"),
    }
  }
}

/// `changegroup` taken into its fork, uncut, from a made changeset's task (`vcs_store::hg_made`): one version's change,
/// landed as one changeset (record v7), its texts its own. Its slices are taken a step each, and a want of the node's
/// changeset store between them (a delta base the client's push before it let go) is answered by awaiting the store
/// in the task, as a push's are ([`take_sliced`]'s [`store_wants_answered`]). Until 2026-11-25 the take was one step and
/// such a want was answered `false` in production and by a blocking read in tests, so a made changeset over a let-go
/// parent was never made there and was made here (docs/bugs/2026-11-25-a-made-changeset-over-a-let-go-parent-was-never-
/// made.md).
pub(crate) async fn take_made(
  repository: RepositoryId,
  changegroup: (Version, Vec<u8>),
  room: &mut Admission,
) -> Result<Forked, MadeTake> {
  let lend = u64::MAX;
  let begun =
    crate::state::with_state(|state| begin_intake(state, repository, changegroup, lend, room))
      .flatten();
  let mut taking = match begun {
    Some(Ok(taking)) => taking,
    Some(Err(refused)) => return Err(MadeTake::Refused(intake_refused(&refused))),
    None => return Err(MadeTake::Gone),
  };
  loop {
    let sliced = crate::state::with_state(|state| taking.slice(state, lend, room)).flatten();
    let refused = match sliced {
      Some(Ok(Stepped::More)) => {
        slates_rt::futures::yield_now().await;
        continue;
      }
      Some(Ok(Stepped::Done)) => return made_taken(taking),
      Some(Ok(Stepped::Store)) => match made_wants_answered(&mut taking, repository).await {
        Ok(()) => continue,
        Err(why) => MadeTake::Store(why),
      },
      Some(Ok(Stepped::Wanted(range))) => {
        let wanted = match taking.changegroup.as_ref() {
          Some((_, payload)) => whole_wanted(payload, range),
          None => whole_wanted(&[], range),
        };
        MadeTake::Refused(intake_refused(&wanted))
      }
      Some(Err(refused)) => MadeTake::Refused(intake_refused(&refused)),
      None => MadeTake::Gone,
    };
    let _ = crate::state::with_state(move |state| taking.abandon_in(state));
    return Err(refused);
  }
}

/// [`take_made`]'s want of the node's changeset store answered by awaiting it ([`store_wants_answered`]'s, its refusal
/// typed).
async fn made_wants_answered(
  taking: &mut Taking,
  repository: RepositoryId,
) -> Result<(), vcs_store::hg_view::StoreUnanswered> {
  let Some(intake) = taking.intake.as_mut() else {
    return Err(vcs_store::hg_view::StoreUnanswered::ShardGone);
  };
  vcs_store::hg_view::answered_store_wants_on(
    &mut crate::vcs_http::git::ThisShard,
    intake,
    repository,
  )
  .await
}

/// [`take_made`]'s end once its intake is done, in one step: its pins given back and its fork made. Unpinned before its
/// landing: a made changeset's intake and record are made by its task holding its repository's landing turn, so
/// nothing reads its texts while they are unpinned and not durable (its `disk.land` awaits after); once landed, a
/// window let go meanwhile is brought back from the store.
fn made_taken(mut taking: Taking) -> Result<Forked, MadeTake> {
  crate::state::with_state(move |state| {
    taking.cut_rest();
    taking.unpinned_in(state);
    taking.finish().ok_or(MadeTake::Gone)
  })
  .unwrap_or(Err(MadeTake::Gone))
}

/// What an intake's refusal answers: verification's and the keeping's words, as 7.2 aborts.
fn intake_refused(refused: &IntakeRefused) -> Box<Refused> {
  abort(match refused {
    IntakeRefused::Unverified(fault) => unverified_words(fault),
    IntakeRefused::Unindexed(fault) => unindexed_words(fault),
  })
}

/// [`intake_refused`] as the push's outcome.
fn intake_outcome(refused: &IntakeRefused) -> PushOutcome {
  PushOutcome::refused(&intake_refused(refused))
}

/// The changesets a fork's push brought, read back from its rows, and those its changegroup carried that were held:
/// none without a fork.
fn brought_of(
  forked: Option<&Forked>,
  content: &ContentStore,
  room: &mut Admission,
) -> Result<(Vec<ReadChangeset>, Vec<Node>), Box<Refused>> {
  let Some(forked) = forked else {
    return Ok((Vec::new(), Vec::new()));
  };
  let read = intake::read_changesets(&forked.fork, content, &forked.intaken, room)
    .map_err(|past| abort(unverified_words(&Unverified::PastAdmission(past))))?
    .ok_or_else(|| abort(UNREAD.to_vec()))?;
  Ok((read, forked.intaken.held_changesets.clone()))
}

/// A landing judged ([`judged_landing`]).
enum Judging {
  /// Its outcome; none when no view could be made.
  Done(Option<PushOutcome>),
  /// A work its plan names was not built before it ([`Works::Built`]): its fork, for its driver to build again.
  Unbuilt(Box<Option<Forked>>),
  /// Judged and admitted, its fork in it: to land.
  Judged(Box<Prepared>),
}

/// The driver's judging (A-720): a fork made from an index another push has replaced since is refused; else the push
/// judged over the served view as it is now, its texts read through its fork, and admitted. Every refusal gives the fork
/// back.
fn judged_landing(
  state: &mut ShardState,
  repository: RepositoryId,
  (principal, name): (&Principal, [u8; 32]),
  unbundle: &Unbundle,
  forked: Option<Forked>,
  (works, room): (&mut Works<'_>, &mut Admission),
) -> Judging {
  let moved = forked
    .as_ref()
    .is_some_and(|forked| state.vcs_stores.generation_of(repository) != Some(forked.generation));
  let judged = if moved {
    Some(Err(PushOutcome::Unprocessed(MOVED.to_vec())))
  } else {
    // Judging reads the served view's texts from the repository's windows: the shard's chunk store is lent to it.
    vcs_store::lent_state(state, |state| {
      judged_over(
        state,
        repository,
        (principal, name),
        unbundle,
        forked.as_ref(),
        (&mut *works, room),
      )
    })
  };
  // A work the landing's plan names was not built before it: the fork goes back to the driver, which builds again.
  if matches!(works, Works::Built { missed: true, .. }) {
    return Judging::Unbuilt(Box::new(forked));
  }
  let mut prepared = match judged {
    Some(Ok(prepared)) => prepared,
    other => {
      if let Some(forked) = forked
        && release_index(state, forked.fork).is_err()
      {
        state.count(vcs_store::RELEASE_REFUSED, 1);
      }
      return Judging::Done(other.map(|judged| {
        judged
          .err()
          .unwrap_or(PushOutcome::Unprocessed(MOVED.to_vec()))
      }));
    }
  };
  prepared.forked = forked;
  if let Works::Built { ahead, .. } = works {
    prepared.held_ahead = ahead.to_vec();
  }
  Judging::Judged(Box::new(prepared))
}

/// A judged push landed ([`land`]), its creates taken from `creates` where its driver made them ahead of this step: its
/// outcome.
fn landed_judged(
  state: &mut ShardState,
  (principal, repository): (&Principal, RepositoryId),
  prepared: Prepared,
  creates: Option<&mut push::PreparedCreates>,
) -> Option<PushOutcome> {
  let landed = land(state, (principal, repository), prepared, creates);
  if landed.released.is_err() {
    state.count(vcs_store::RELEASE_REFUSED, 1);
  }
  Some(match landed.answer {
    Ok(reply) => PushOutcome::Accepted(reply),
    Err(refused) => PushOutcome::refused(&refused),
  })
}

/// A judged push's creates made ahead of its landing's step, a slice a turn (goal 93, the landing spin;
/// `push::PreparedCreates`): planned and charged to `room` in a step, made a slice of the shard's budget a step with a
/// yield between, under the repository's landing turn its driver holds; then landed in a step of its own, and what the
/// landing did not take given back. Refused typed where the plan or a create was, with what was made and the fork given
/// back; none where the shard's state is gone.
async fn land_sliced(
  (principal, repository): (&Principal, RepositoryId),
  mut prepared: Box<Prepared>,
  ahead: &[crate::held_ahead::HeldAhead],
  room: &mut Admission,
) -> Option<PushOutcome> {
  let give_back_fork = |state: &mut ShardState, prepared: Box<Prepared>| {
    if let Some(forked) = prepared.forked
      && release_index(state, forked.fork).is_err()
    {
      state.count(vcs_store::RELEASE_REFUSED, 1);
    }
  };
  let planned = crate::state::with_state(|state| {
    push::PreparedCreates::plan(
      state,
      (principal, repository),
      &mut prepared.changes,
      room.left(),
    )
  })?;
  let mut creates = match planned {
    Ok((creates, charged)) => {
      // Checked against what was left: charged within it.
      let _ = room.charge(charged);
      creates
    }
    Err(refused) => {
      crate::state::with_state(|state| give_back_fork(state, prepared))?;
      return Some(PushOutcome::refused(&append_refused(&refused)));
    }
  };
  loop {
    let made = crate::state::with_state(|state| creates.prepare_some(state, ahead))?;
    match made {
      Ok(true) => break,
      Ok(false) => slates_rt::futures::yield_now().await,
      Err(refused) => {
        crate::state::with_state(|state| {
          creates.give_back(state);
          give_back_fork(state, prepared);
        })?;
        return Some(PushOutcome::refused(&append_refused(&refused)));
      }
    }
  }
  // The moved lines' works judged ahead of the step too, a slice a step (goal 93, the landing spin's owed (1)): the step
  // commits each verdict while its green is still at the head it was judged at.
  loop {
    let judged = crate::state::with_state(|state| {
      creates.judge_updates_some(state, (repository, &mut prepared.changes))
    })?;
    if judged {
      break;
    }
    slates_rt::futures::yield_now().await;
  }
  // Size the push's fork cooperatively through one `SortedRunBuilder` run (A-970, R9) before the
  // landing step so bulk pushes emit one clean sorted run under the shard's turn quantum instead of
  // dozens of unmerged single-table runs inside synchronous `land`.
  size_optional_fork(repository, prepared.forked.as_mut()).await?;
  slates_rt::futures::yield_now().await;
  let landing_step = slates_rt::futures::doing("hg_push::landing");
  let landed = crate::state::with_state(|state| {
    let outcome = landed_judged(
      state,
      (principal, repository),
      *prepared,
      Some(&mut creates),
    );
    creates.give_back(state);
    outcome
  });
  drop(landing_step);
  landed.flatten()
}

/// RAII drop guard releasing any in-flight `SortedRunBuilder` inside [`slates_hg::push::sized::SizedStager`]
/// if [`size_fork_sliced`] is cancelled mid-yield (cancellation safety by construction).
struct SizingGuard(Option<slates_hg::push::sized::SizedStager>);

impl Drop for SizingGuard {
  fn drop(&mut self) {
    if let Some(stager) = self.0.take() {
      let _ = crate::state::with_state(|state| {
        vcs_store::within_budget(state, 0, |stores| {
          if let Some(content) = stores.content_mut() {
            let _ = stager.abort(content);
          }
        });
      });
    }
  }
}

/// Takes `forked`'s segment-noted and unsegmented revisions for cooperative sizing, counting
/// `SIZED_REFUSED` once on raw compression failure so synchronous `hg_sized::size_fork` does not
/// retry or double-count.
fn collect_landed_for_sizing(
  forked: &mut Forked,
) -> Option<Result<Vec<slates_hg::push::sized::Landed>, ()>> {
  let sized = core::mem::take(&mut forked.sized);
  let texts = core::mem::take(&mut forked.intaken.texts);
  match vcs_store::hg_sized::collect_landed(sized, &texts, &forked.changegroup.1) {
    Ok(landed) => Some(Ok(landed)),
    Err(_) => {
      crate::state::with_state(|state| state.count(vcs_store::hg_sized::SIZED_REFUSED, 1))?;
      Some(Err(()))
    }
  }
}

/// Runs one cooperatively paced turn of `stager` against `forked.fork` within `room`.
fn size_fork_turn(
  stager: &mut slates_hg::push::sized::SizedStager,
  forked: &mut Forked,
  landed: &[slates_hg::push::sized::Landed],
  room: u64,
  costs: &vcs_store::TurnCosts,
) -> Option<Option<Result<slates_hg::push::sized::SizeStep, slates_hg::index::Refused>>> {
  crate::state::with_state(|state| {
    let quantum = hg_paced_quantum(state, costs);
    let mut clock = slates_rt::futures::now_ns;
    vcs_store::within_budget(state, room, |stores| {
      let content = stores.content_mut()?;
      Some(stager.step_turn(&mut forked.fork, content, landed, quantum, &mut clock))
    })
  })
}

/// Cooperatively sizes `forked` when present via [`size_fork_sliced`].
async fn size_optional_fork(repository: RepositoryId, forked: Option<&mut Forked>) -> Option<()> {
  match forked {
    Some(forked) => size_fork_sliced(repository, forked).await,
    None => Some(()),
  }
}

/// Sizes `forked`'s kept revisions cooperatively across shard turns through one
/// `SortedRunBuilder` run (A-970, R9), leaving `forked.sized` and `forked.intaken.texts` empty so
/// synchronous `hg_sized::size_fork` inside [`land`] is an O(1) no-op.
async fn size_fork_sliced(repository: RepositoryId, forked: &mut Forked) -> Option<()> {
  let _doing = slates_rt::futures::doing("hg_push::size_fork");
  if crate::state::with_state(|state| is_stale(state, repository, forked))? {
    return Some(());
  }
  let Ok(mut landed) = collect_landed_for_sizing(forked)? else {
    return Some(());
  };
  if landed.is_empty() {
    return Some(());
  }
  let costs = vcs_store::TurnCosts::default();
  let mut guard = SizingGuard(Some(slates_hg::push::sized::SizedStager::new()));
  loop {
    let stager = guard.0.as_mut()?;
    let room = stager.room_needed();
    let stepped = size_fork_turn(stager, forked, &landed, room, &costs)?;
    match stepped {
      Some(Ok(slates_hg::push::sized::SizeStep::More)) => {
        if guard
          .0
          .as_ref()
          .is_some_and(slates_hg::push::sized::SizedStager::is_past_grouping)
          && !landed.is_empty()
        {
          landed = Vec::new();
        }
        slates_rt::futures::yield_now().await;
      }
      Some(Ok(slates_hg::push::sized::SizeStep::Done(kept))) => {
        guard.0 = None;
        crate::state::with_state(|state| {
          state.count(vcs_store::hg_sized::SIZED, kept.sized);
          state.count(vcs_store::hg_sized::UNSIZED_LOGS, kept.unsized_logs);
        })?;
        return Some(());
      }
      Some(Err(_)) | None => {
        guard.0 = None;
        crate::state::with_state(|state| state.count(vcs_store::hg_sized::SIZED_REFUSED, 1))?;
        return Some(());
      }
    }
  }
}

/// The landing's judging, in 7.2's order (module docs, "The driver"): over the served view as it is at landing, the
/// push's changesets read back from its fork, its texts read through it; prepared and admitted, or what refused it; none
/// when no view could be made.
fn judged_over(
  state: &ShardState,
  repository: RepositoryId,
  (principal, name): (&Principal, [u8; 32]),
  unbundle: &Unbundle,
  forked: Option<&Forked>,
  (works, room): (&mut Works<'_>, &mut Admission),
) -> Option<Result<Prepared, PushOutcome>> {
  let over = forked.map(|forked| &forked.fork);
  hg_view::with_view_over(state, repository, over, room, |view, _, content, room| {
    let (brought, held_changesets) =
      brought_of(forked, content, room).map_err(|refused| PushOutcome::refused(&refused))?;
    let terms = (view.publishing(), name, room.left());
    let prepared = prepare(
      state,
      repository,
      unbundle,
      view,
      (&brought, &held_changesets),
      terms,
      (works, room),
    )
    .map_err(|refused| PushOutcome::refused(&refused))?;
    admitted(state, (principal, repository), &prepared)
      .map_err(|refused| PushOutcome::refused(&refused))?;
    match hook_refused(state, repository) {
      Some(refused) => Err(PushOutcome::refused(&refused)),
      None => Ok(prepared),
    }
  })
}

/// Whether `unbundle`'s `heads` argument holds at `view` before the bundle is read (7.2's `check_heads`, "preparing
/// changes"): a race, and a view that cannot be judged, are refused before the bundle is processed, as 7.2's `pusherr`.
fn heads_hold(
  heads: &HeadsArgument,
  view: &impl Repository,
  room: &mut Admission,
) -> Result<(), PushOutcome> {
  check::judge_heads_argument(heads, view, Moment::Preparing, room).map_err(|refused| match refused
  {
    CheckRefusal::Raced { words } => PushOutcome::Unprocessed(words),
    CheckRefusal::View(_) => PushOutcome::Unprocessed(VIEW_REFUSED.to_vec()),
  })
}

/// Counter: Mercurial push bundle names computed via parallel remote-shard `blake3::hazmat`
/// subtree hashing (`named_push`). Format: a counter name in the status report.
pub(crate) const PUSH_NAME_PARALLEL: &str = "vcs.hg.push_name_parallel";

/// Derived: minimum two-way fan-in required before remote-shard parallel subtree hashing of a
/// push bundle pays for dispatch and keeps transient wave copies strictly below half the bundle
/// (mirrors `vcs_store::homes::PARALLEL_WAVE_MIN`, R3).
const PUSH_NAME_WAVE_MIN: usize = 2;

/// Format: pairwise arity of a BLAKE3 Merkle binary tree node (§2.1 of the BLAKE3 specification).
const BLAKE3_TREE_ARITY: usize = 2;

/// One chunk-aligned BLAKE3 subtree of the logical stream `repository.bytes || bundle`
/// dispatched to a remote shard for parallel derive-key hashing.
struct PushNameSubtree {
  /// Pre-hashed BLAKE3 derive-key context key for [`PUSH_NAME_CONTEXT`].
  context_key: blake3::hazmat::ContextKey,
  /// Exact byte offset in the logical stream `repository.bytes || bundle` (multiple of `subtree_len`).
  input_offset: u64,
  /// Subtree bytes (`1..=subtree_len`).
  bytes: Vec<u8>,
}

/// Stateless worker entry point hashing one chunk-aligned subtree into its non-root BLAKE3
/// chaining value under `DeriveKeyMaterial` mode.
fn hash_push_name_subtree(item: PushNameSubtree) -> blake3::hazmat::ChainingValue {
  use blake3::hazmat::HasherExt as _;
  let mut hasher = blake3::Hasher::new_from_context_key(&item.context_key);
  if item.input_offset > 0 {
    hasher.set_input_offset(item.input_offset);
  }
  hasher.update(&item.bytes);
  hasher.finalize_non_root()
}

/// Derived parallel wave width (subtrees per scatter wave) for a logical stream of
/// `subtree_count` subtrees of `subtree_len` bytes across `remote_workers` remote shards: zero
/// when fewer than `PUSH_NAME_WAVE_MIN` remote workers, non-power-of-two `subtree_len`, or fewer
/// than `2 * PUSH_NAME_WAVE_MIN` subtrees, and bounded to
/// `remote_workers.min(subtree_count / PUSH_NAME_WAVE_MIN)` so transient wave copies stay strictly
/// below half the bundle (R3).
fn push_name_wave_width(subtree_count: usize, remote_workers: usize, subtree_len: usize) -> usize {
  if remote_workers < PUSH_NAME_WAVE_MIN
    || !slates_vcs::content::is_blake3_subtree_window(subtree_len)
  {
    return 0;
  }
  remote_workers.min(subtree_count / PUSH_NAME_WAVE_MIN)
}

/// Extracts the bytes and exact logical `input_offset` for subtree `index` of size `subtree_len`
/// over the logical stream `prefix || bundle`.
fn build_push_name_subtree(
  context_key: blake3::hazmat::ContextKey,
  prefix: &[u8],
  bundle: &[u8],
  (index, subtree_len): (usize, usize),
) -> Option<PushNameSubtree> {
  if subtree_len <= prefix.len() {
    return None;
  }
  let logical_start = index.checked_mul(subtree_len)?;
  let input_offset = u64::try_from(logical_start).ok()?;
  if index == 0 {
    let take_bundle = subtree_len.checked_sub(prefix.len())?.min(bundle.len());
    let tail = bundle.get(..take_bundle)?;
    let mut bytes = Vec::with_capacity(prefix.len().checked_add(tail.len())?);
    bytes.extend_from_slice(prefix);
    bytes.extend_from_slice(tail);
    return Some(PushNameSubtree {
      context_key,
      input_offset: 0,
      bytes,
    });
  }
  let bundle_start = logical_start.checked_sub(prefix.len())?;
  let bundle_end = bundle_start.checked_add(subtree_len)?.min(bundle.len());
  let slice = bundle.get(bundle_start..bundle_end)?;
  if slice.is_empty() {
    return None;
  }
  Some(PushNameSubtree {
    context_key,
    input_offset,
    bytes: slice.to_vec(),
  })
}

/// Hashes the final single trailing subtree (`index >= 1`) directly from `bundle` with zero copy.
fn hash_push_name_tail_in_place(
  context_key: &blake3::hazmat::ContextKey,
  prefix_len: usize,
  bundle: &[u8],
  (index, subtree_len): (usize, usize),
) -> Option<blake3::hazmat::ChainingValue> {
  use blake3::hazmat::HasherExt as _;
  let logical_start = index.checked_mul(subtree_len)?;
  let input_offset = u64::try_from(logical_start).ok()?;
  let bundle_start = logical_start.checked_sub(prefix_len)?;
  let bundle_end = bundle_start.checked_add(subtree_len)?.min(bundle.len());
  let slice = bundle.get(bundle_start..bundle_end)?;
  if slice.is_empty() {
    return None;
  }
  let mut hasher = blake3::Hasher::new_from_context_key(context_key);
  hasher.set_input_offset(input_offset);
  hasher.update(slice);
  Some(hasher.finalize_non_root())
}

/// Merges two or more contiguous power-of-two-aligned BLAKE3 subtree chaining values into the
/// exact root digest matching `blake3::Hasher::new_derive_key(PUSH_NAME_CONTEXT)` (§2.1 of the
/// BLAKE3 specification).
fn merge_derive_key_cvs(
  mut cvs: Vec<blake3::hazmat::ChainingValue>,
  context_key: &blake3::hazmat::ContextKey,
) -> Option<[u8; 32]> {
  if cvs.len() < BLAKE3_TREE_ARITY {
    return None;
  }
  let mode = blake3::hazmat::Mode::DeriveKeyMaterial(context_key);
  while cvs.len() > BLAKE3_TREE_ARITY {
    let (pairs, remainder) = cvs.as_chunks::<BLAKE3_TREE_ARITY>();
    let mut next = Vec::with_capacity(pairs.len().saturating_add(remainder.len()));
    for [left, right] in pairs {
      next.push(blake3::hazmat::merge_subtrees_non_root(left, right, mode));
    }
    if let Some(&tail) = remainder.first() {
      next.push(tail);
    }
    cvs = next;
  }
  let [left, right] = cvs.as_slice() else {
    return None;
  };
  Some(*blake3::hazmat::merge_subtrees_root(left, right, mode).as_bytes())
}

/// Runs one parallel wave of `PushNameSubtree` hashing across parked `BulkPool` helpers (when
/// `use_bulk_pool` is true) or remote shards (`ComputeScatter::launch_remote`), returning `None`
/// if workers returned an incomplete wave.
async fn run_push_name_wave(
  (origin, shards, quantum_ns, use_bulk_pool): (u16, &[u16], u64, bool),
  batch: Vec<PushNameSubtree>,
) -> Option<Vec<blake3::hazmat::ChainingValue>> {
  let expected = batch.len();
  let wave = if use_bulk_pool {
    crate::bulk_pool::run_batch(batch, hash_push_name_subtree).await
  } else {
    let weight =
      |item: &PushNameSubtree| u64::try_from(item.bytes.len()).unwrap_or(u64::MAX).max(1);
    let work: fn(PushNameSubtree) -> blake3::hazmat::ChainingValue = hash_push_name_subtree;
    crate::xshard::ComputeScatter::launch_remote(origin, shards, batch, weight, work, quantum_ns)
      .finish()
      .await?
  };
  (wave.len() == expected).then_some(wave)
}

/// Scatters parallel `blake3::hazmat` derive-key subtree hashing across `BulkPool` helpers or
/// remote shards in bounded waves of `wave_width` subtrees, counting [`PUSH_NAME_PARALLEL`] on
/// completion.
async fn named_push_parallel(
  dispatch: (u16, &[u16], u64, bool),
  repository: RepositoryId,
  bundle: &[u8],
  (subtree_len, subtree_count, wave_width): (usize, usize, usize),
) -> Option<[u8; 32]> {
  let context_key = blake3::hazmat::hash_derive_key_context(PUSH_NAME_CONTEXT);
  let mut cvs = Vec::with_capacity(subtree_count);
  let mut next = 0usize;
  while subtree_count.saturating_sub(next) >= PUSH_NAME_WAVE_MIN {
    let take = subtree_count.saturating_sub(next).min(wave_width);
    let mut batch = Vec::with_capacity(take);
    for offset in 0..take {
      let index = next.checked_add(offset)?;
      batch.push(build_push_name_subtree(
        context_key,
        &repository.bytes,
        bundle,
        (index, subtree_len),
      )?);
    }
    let wave = run_push_name_wave(dispatch, batch).await?;
    cvs.extend(wave);
    next = next.checked_add(take)?;
  }
  if next < subtree_count {
    cvs.push(hash_push_name_tail_in_place(
      &context_key,
      repository.bytes.len(),
      bundle,
      (next, subtree_len),
    )?);
  }
  let digest = merge_derive_key_cvs(cvs, &context_key)?;
  let _ = crate::state::with_state(|state| state.count(PUSH_NAME_PARALLEL, 1));
  Some(digest)
}

/// A push's name (module docs, "The driver"; A-618: every work's identity begins with it), hashed
/// from `repository.bytes || bundle` under `PUSH_NAME_CONTEXT` derive-key mode: scatters parallel
/// `blake3::hazmat` subtree hashing across parked `BulkPool` helpers (including 1-shard daemons,
/// R8) or remote shards in bounded waves above the derived parallel threshold, and cooperates via
/// `hashed_sliced` when fewer than [`PUSH_NAME_WAVE_MIN`] workers are available or on smaller
/// bundles (A-767 C1, R8).
async fn named_push(repository: RepositoryId, bundle: &[u8]) -> [u8; 32] {
  let scatter = crate::state::with_state(|state| {
    let subtree_len = state.store.content.chunk_bytes();
    let shards = state.shards.clone();
    let quantum_ns = hg_remote_quantum(state);
    (state.shard, shards, quantum_ns, subtree_len)
  });
  if let Some((origin, shards, quantum_ns, subtree_len)) = scatter
    && let Some(logical_len) = repository.bytes.len().checked_add(bundle.len())
  {
    let subtree_count = logical_len.div_ceil(subtree_len.max(1));
    let bulk_workers = crate::bulk_pool::worker_count();
    let use_bulk_pool = bulk_workers >= PUSH_NAME_WAVE_MIN;
    let workers = if use_bulk_pool {
      bulk_workers
    } else {
      shards.len().saturating_sub(1)
    };
    let wave_width = push_name_wave_width(subtree_count, workers, subtree_len);
    if wave_width >= PUSH_NAME_WAVE_MIN
      && let Some(digest) = named_push_parallel(
        (origin, &shards, quantum_ns, use_bulk_pool),
        repository,
        bundle,
        (subtree_len, subtree_count, wave_width),
      )
      .await
    {
      return digest;
    }
  }
  let mut hasher = blake3::Hasher::new_derive_key(PUSH_NAME_CONTEXT);
  hasher.update(&repository.bytes);
  *hashed_sliced(hasher, bundle).await.finalize().as_bytes()
}

/// The refusal of a push to `repository` while its policy configures a Mercurial hook (module docs, "The hook gate"),
/// naming the first.
fn hook_refused(state: &ShardState, repository: RepositoryId) -> Option<Box<Refused>> {
  let record = state.db.partition().repositories().repository(repository)?;
  let hook = record
    .policy
    .hooks
    .iter()
    .find(|hook| hook.point.tool() == VcsTool::Mercurial)?;
  let mut words = HOOK_NOT_RUN.to_vec();
  words.extend_from_slice(hook.name.as_bytes());
  words.extend_from_slice(HOOK_NOT_RUN_AFTER);
  Some(abort(words))
}

/// Slates' words for revisions the index could not keep, in plain English with 40-char lowercase hex node ids.
fn unindexed_words(fault: &Unindexed) -> Vec<u8> {
  refused_message(&unindexed_detail(fault))
}

/// Whether a change was refused because something the push read moved.
fn raced_change(why: &ChangeRefusal) -> bool {
  match why {
    ChangeRefusal::Conflict { .. } | ChangeRefusal::Moved { .. } => true,
    ChangeRefusal::Refused(refusal) => raced(refusal),
    ChangeRefusal::Twice | ChangeRefusal::ApprovalRequired { .. } => false,
  }
}

/// Whether a refusal says that something the push read moved: a green or a log no longer at the position read, a check
/// or a state change that no longer holds, a name taken or retired meanwhile.
fn raced(refusal: &Refusal) -> bool {
  matches!(
    refusal,
    Refusal::Database {
      refusal: DatabaseRefusal::Moved { .. }
        | DatabaseRefusal::CheckFailed { .. }
        | DatabaseRefusal::StateChanged { .. }
    } | Refusal::AlreadyExists { .. }
      | Refusal::NotFound
  )
}

/// 7.2's answer to a refused append (module docs).
fn append_refused(refused: &AppendRefused) -> Box<Refused> {
  let race = match refused {
    AppendRefused::Changes(changes) => changes.iter().any(|change| raced_change(&change.why)),
    AppendRefused::Entry(refusal) => raced(refusal),
    AppendRefused::Repository(_) => false,
  };
  if race {
    Box::new(Refused::PushRaced {
      message: RACED.to_vec(),
    })
  } else {
    abort(refused_words(refused))
  }
}

#[cfg(test)]
mod parallel_chunk_tests {
  use super::{
    ChunkStats, compress_chunk_slice, merge_chunk_wave, pack_bulk_chunk_wave, pack_chunk_wave,
    total_plain_bytes,
  };
  use slates_hg::push::chunked::Chunked;
  use slates_hg::push::intake::KeptText;

  /// Polls a pure cooperative future (yielding only via `yield_now`) to completion, returning its
  /// output and the number of cooperative yields it performed.
  fn poll_counting_yields<F: core::future::Future>(future: F) -> (F::Output, usize) {
    let mut pinned = Box::pin(future);
    let waker = core::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    let mut yields = 0usize;
    loop {
      match pinned.as_mut().poll(&mut cx) {
        core::task::Poll::Ready(out) => return (out, yields),
        core::task::Poll::Pending => yields = yields.saturating_add(1),
      }
    }
  }

  /// Deterministic incompressible bytes (SplitMix64 stream) so zstd stores them near full length
  /// and exercises `merge_chunk_wave`'s copy-slice yield boundary.
  fn incompressible_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
      state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
      let mut z = state;
      z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
      z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
      z ^= z >> 31;
      for byte in z.to_le_bytes() {
        if out.len() < len {
          out.push(byte);
        }
      }
    }
    out
  }

  /// Builds mixed empty, NUL-prefixed, short uncompressed, normal compressible, incompressible, and
  /// one huge `> 3 * budget` delta packed in a single contiguous slice with matching `KeptText`
  /// entries.
  fn build_mixed_deltas(budget: u64) -> (Vec<KeptText>, Vec<u8>) {
    let mut slice = Vec::new();
    let mut texts = Vec::with_capacity(49);
    for idx in 0..48_usize {
      let delta: Vec<u8> = match idx % 5 {
        0 => Vec::new(),
        1 => b"\0\0\0\x04short-nul".to_vec(),
        2 => b"tiny-plain-delta".to_vec(),
        3 => incompressible_bytes(u64::try_from(idx).expect("idx fits u64") + 1, 2048),
        _ => (0..(96 + idx * 2))
          .flat_map(|line| format!("entry-{idx:02}-line-{line:04}\n").into_bytes())
          .collect(),
      };
      let start = u64::try_from(slice.len()).expect("len fits u64");
      slice.extend_from_slice(&delta);
      let end = u64::try_from(slice.len()).expect("len fits u64");
      texts.push(KeptText {
        path: b"f".to_vec(),
        node: [0; 20],
        identity: [0; 32],
        len: u64::try_from(delta.len()).expect("delta len fits u64"),
        base: None,
        place: start..end,
      });
      if idx == 23 {
        let huge_target =
          usize::try_from(budget.saturating_mul(3).saturating_add(257)).expect("huge fits usize");
        let mut huge = Vec::with_capacity(huge_target);
        let mut line = 0usize;
        while huge.len() < huge_target {
          huge.extend_from_slice(format!("huge-delta-line-{line:06}\n").as_bytes());
          line = line.saturating_add(1);
        }
        let h_start = u64::try_from(slice.len()).expect("len fits u64");
        slice.extend_from_slice(&huge);
        let h_end = u64::try_from(slice.len()).expect("len fits u64");
        texts.push(KeptText {
          path: b"f".to_vec(),
          node: [0; 20],
          identity: [0; 32],
          len: u64::try_from(huge.len()).expect("huge len fits u64"),
          base: None,
          place: h_start..h_end,
        });
      }
    }
    (texts, slice)
  }

  /// Outcome of one wave attempt in [`scattered_revlog_chunking_matches_serial_byte_for_byte`].
  enum WaveOutcome {
    Scattered {
      pack_yields: usize,
      merge_yields: usize,
      next_at: usize,
    },
    LargeDelta,
  }

  /// Runs one bounded scatter wave, verifying every slice stays within `budget` and completes in
  /// one step, and merges it into `out`.
  fn run_bounded_wave(
    (texts, slice): (&[KeptText], &[u8]),
    (at, shards, budget): (usize, usize, u64),
    (out, stats): (&mut super::super::hg_run::Chunks, &mut ChunkStats),
  ) -> WaveOutcome {
    let (packed, pack_yields) =
      poll_counting_yields(pack_chunk_wave((texts, slice), at, shards, budget));
    let (parts, next_at) = packed.expect("pack wave");
    if parts.is_empty() {
      return WaveOutcome::LargeDelta;
    }
    assert!(parts.len() <= shards);
    for part in &parts {
      assert!(
        u64::try_from(part.bytes.len()).expect("len fits u64") <= budget,
        "scattered slice exceeded copy-slice budget"
      );
    }
    let done: Vec<_> = parts.into_iter().map(compress_chunk_slice).collect();
    for item in &done {
      let ok = item.as_ref().expect("compress slice");
      assert_eq!(ok.steps, 1, "each bounded slice completes in one turn");
      assert!(ok.most_step <= budget && ok.most_past == 0);
    }
    let (merged, merge_yields) = poll_counting_yields(merge_chunk_wave(done, out, stats, budget));
    merged.expect("merge wave");
    WaveOutcome::Scattered {
      pack_yields,
      merge_yields,
      next_at,
    }
  }

  /// Steps one `> budget` single delta cooperatively via `Chunked::step` into `(out, stats)`.
  fn run_large_delta_cooperative(
    kept: &KeptText,
    slice: &[u8],
    budget: u64,
    (out, stats): (&mut super::super::hg_run::Chunks, &mut ChunkStats),
  ) {
    let one = core::slice::from_ref(kept);
    let mut chunked = Chunked::begin(1).expect("large begin");
    let mut steps = 0u64;
    while chunked.step((one, slice), budget).expect("large step") {
      steps = steps.saturating_add(1);
    }
    steps = steps.saturating_add(1);
    assert!(steps > 1, "large delta must span multiple bounded steps");
    let (plain, _) = chunked.bytes();
    let (most_step, most_past) = (chunked.most_step(), chunked.most_past());
    let (payload, places) = chunked.finish();
    let offset = u64::try_from(out.0.len()).expect("offset fits u64");
    out.0.extend_from_slice(&payload);
    for range in places {
      out.1.push(range.start + offset..range.end + offset);
    }
    stats.fold((plain, most_step, most_past, steps));
    stats.stored = u64::try_from(out.0.len()).expect("stored fits u64");
  }

  /// Parallel wave-bounded zstd revlog chunking (`pack_chunk_wave` + `compress_chunk_slice` +
  /// `merge_chunk_wave`, with `> budget` deltas stepped cooperatively via `Chunked::step`) must:
  /// - produce byte-identical `(payload, places)` to serial `Chunked::step`;
  /// - hold every scattered slice to `<= budget` bytes and 1 step (`most_step <= budget`,
  ///   `most_past == 0`) across multiple waves;
  /// - yield cooperatively on the origin shard while packing and merging.
  #[test]
  fn scattered_revlog_chunking_matches_serial_byte_for_byte() {
    let budget = 4096_u64;
    let shards = 5_usize;
    let (texts, slice) = build_mixed_deltas(budget);
    let mut serial = Chunked::begin(texts.len()).expect("serial begin");
    while serial.step((&texts, &slice), budget).expect("serial step") {}
    let (serial_plain, serial_stored) = serial.bytes();
    let (serial_payload, serial_places) = serial.finish();
    assert_eq!(total_plain_bytes(&texts), serial_plain);

    let mut out = (Vec::new(), Vec::with_capacity(texts.len()));
    let mut stats = ChunkStats::default();
    let (mut at, mut waves, mut large_deltas, mut pack_yields, mut merge_yields) =
      (0usize, 0usize, 0usize, 0usize, 0usize);
    while at < texts.len() {
      match run_bounded_wave(
        (&texts, &slice),
        (at, shards, budget),
        (&mut out, &mut stats),
      ) {
        WaveOutcome::Scattered {
          pack_yields: py,
          merge_yields: my,
          next_at,
        } => {
          waves = waves.saturating_add(1);
          pack_yields = pack_yields.saturating_add(py);
          merge_yields = merge_yields.saturating_add(my);
          at = next_at;
        }
        WaveOutcome::LargeDelta => {
          large_deltas = large_deltas.saturating_add(1);
          run_large_delta_cooperative(&texts[at], &slice, budget, (&mut out, &mut stats));
          at = at.saturating_add(1);
        }
      }
    }

    assert!(waves > 1 && large_deltas == 1 && pack_yields > 0 && merge_yields > 0);
    assert_eq!((out.0, out.1), (serial_payload, serial_places));
    assert_eq!((stats.plain, stats.stored), (serial_plain, serial_stored));
    assert!(stats.most_step > 0 && stats.most_step <= budget && stats.most_past == 0);
  }

  fn assert_bulk_wave_one_step(done: &[super::ChunkSliceResult]) {
    for item in done {
      let ok = item.as_ref().expect("compress bulk slice");
      assert_eq!(ok.steps, 1, "each bulk slice completes in one step");
      assert_eq!(
        ok.most_past, 0,
        "bulk slice must never exceed its slice budget"
      );
    }
  }

  /// Coarse `BulkPool` wave packing (`pack_bulk_chunk_wave` + `compress_chunk_slice` +
  /// `merge_chunk_wave`) over mixed empty, NUL-prefixed, short, incompressible, and `> 3 * budget`
  /// deltas must:
  /// - finish the entire segment in 1 wave (`next_at == texts.len()`) with `parts.len() <= workers`;
  /// - execute every slice in 1 step (`steps == 1`, `most_past == 0`) with zero streaming `CCtx`
  ///   splits across `budget`;
  /// - give the shard up for no one while packing where nothing waits and the turn is within its ceiling (A-783), and
  ///   yield each copy slice while merging;
  /// - produce byte-identical `(payload, places)` to serial `Chunked::step`.
  #[test]
  fn bulk_revlog_chunking_matches_serial_in_one_wave() {
    let budget = 4096_u64;
    let workers = 5_usize;
    let (texts, slice) = build_mixed_deltas(budget);
    let mut serial = Chunked::begin(texts.len()).expect("serial begin");
    while serial.step((&texts, &slice), budget).expect("serial step") {}
    let (serial_plain, serial_stored) = serial.bytes();
    let (serial_payload, serial_places) = serial.finish();

    let pack = || poll_counting_yields(pack_bulk_chunk_wave((&texts, &slice), 0, workers, budget));
    let (packed, first_yields) = pack();
    // The least of several: one the machine held past the turn's ceiling gives the shard up once, whoever waits.
    let pack_yields = (0..8).map(|_| pack().1).fold(first_yields, usize::min);
    let (parts, next_at) = packed.expect("bulk pack wave");
    assert_eq!(
      next_at,
      texts.len(),
      "bulk wave must cover entire segment in 1 wave"
    );
    assert!(!parts.is_empty());
    assert!(parts.len() <= workers);

    let done: Vec<_> = parts.into_iter().map(compress_chunk_slice).collect();
    assert_bulk_wave_one_step(&done);

    let mut out = (Vec::new(), Vec::with_capacity(texts.len()));
    let mut stats = ChunkStats::default();
    let (merged, merge_yields) =
      poll_counting_yields(merge_chunk_wave(done, &mut out, &mut stats, budget));
    merged.expect("merge bulk wave");

    assert_eq!(
      pack_yields, 0,
      "packing gives the shard up for no one where nothing waits"
    );
    assert!(merge_yields > 0);
    assert_eq!((out.0, out.1), (serial_payload, serial_places));
    assert_eq!((stats.plain, stats.stored), (serial_plain, serial_stored));
    assert_eq!(stats.most_past, 0);
  }

  std::thread_local! {
    /// The turns a test's waiting task took, and whether it is to end.
    static PEER: core::cell::Cell<(u64, bool)> = const { core::cell::Cell::new((0, false)) };
  }

  /// A-783 on the wave's packing, its other half. Do: on a shard where another task always waits, pack a segment whose
  /// copy takes several of the shard's step quanta at the memcpy rate measured here. Expect: the shard given up while
  /// packing, the waiting task run meanwhile, and the segment's bytes packed as they are.
  #[test]
  fn bulk_packing_gives_the_shard_up_where_another_task_waits() {
    const DELTAS: usize = 32;
    crate::test_store::run_on_stored_shard(|| async move {
      PEER.set((0, false));
      let budget = crate::state::with_state(|state| {
        let quantum = crate::vcs_store::hg_import::quantum_of(state);
        state.config.copy_slice_bytes_within(quantum)
      })
      .expect("the shard's state");
      let delta = incompressible_bytes(7, usize::try_from(budget).expect("a length"));
      let text = KeptText {
        path: Vec::new(),
        node: [0; 20],
        identity: [0; 32],
        len: budget,
        base: None,
        place: 0..budget,
      };
      let texts = vec![text; DELTAS];
      let peer = async {
        while !PEER.get().1 {
          PEER.set((PEER.get().0 + 1, false));
          slates_rt::futures::yield_now().await;
        }
      };
      slates_rt::futures::spawn_detached(peer).expect("the waiting task");

      let mut packing = Box::pin(pack_bulk_chunk_wave((&texts, &delta), 0, 4, budget));
      let mut yields = 0;
      let packed = core::future::poll_fn(|context| {
        let polled = packing.as_mut().poll(context);
        yields += usize::from(polled.is_pending());
        polled
      })
      .await;
      let turns = PEER.get().0;
      PEER.set((turns, true));

      let (parts, next_at) = packed.expect("the wave packed");
      assert_eq!(next_at, DELTAS);
      assert!(yields > 0, "{DELTAS} copy slices packed in one turn");
      assert!(turns > 0, "the waiting task never ran");
      let packed: Vec<u8> = parts.into_iter().flat_map(|part| part.bytes).collect();
      assert!(packed == delta.repeat(DELTAS));
    });
  }
}

#[cfg(test)]
mod verify_pool_tests {
  use super::tests::{Commit, changegroup, history_of};
  use super::{
    HG_PUSH_ORIGIN_STOLEN_ITEMS, HG_PUSH_ORIGIN_VERIFY_ITEMS, QueuedBatch, StealStop,
    VERIFY_WORKER_BURST_CREDITS, VerifyPool, VerifySliceDone, VerifyWorkerSlot, slice_batch_lpt,
    verify_worker_ceiling_ns,
  };
  use slates_hg::Admission;
  use slates_hg::index::HgIndex;
  use slates_hg::push::ChangegroupPart;
  use slates_hg::push::intake::{BatchWork, Intake, Intaken, Stepped, verify_batch_item};
  use slates_vcs::ContentStore;

  /// Content-store window for deterministic `verify_pool_tests`.
  const TEST_WINDOW: usize = 1 << 12;

  /// 16-commit linear history where each commit adds a distinct 8 KiB file so every changegroup
  /// stage carries 16 independent work items (exceeding `3 * 2 = 6` interactive credits on a
  /// 4-shard daemon).
  const SIXTEEN_COMMITS: [Commit; 16] = [
    ("c00", "f00.txt", &[b'a'; 8192], None, "default"),
    ("c01", "f01.txt", &[b'b'; 8192], Some(0), "default"),
    ("c02", "f02.txt", &[b'c'; 8192], Some(1), "default"),
    ("c03", "f03.txt", &[b'd'; 8192], Some(2), "default"),
    ("c04", "f04.txt", &[b'e'; 8192], Some(3), "default"),
    ("c05", "f05.txt", &[b'f'; 8192], Some(4), "default"),
    ("c06", "f06.txt", &[b'g'; 8192], Some(5), "default"),
    ("c07", "f07.txt", &[b'h'; 8192], Some(6), "default"),
    ("c08", "f08.txt", &[b'i'; 8192], Some(7), "default"),
    ("c09", "f09.txt", &[b'j'; 8192], Some(8), "default"),
    ("c10", "f10.txt", &[b'k'; 8192], Some(9), "default"),
    ("c11", "f11.txt", &[b'l'; 8192], Some(10), "default"),
    ("c12", "f12.txt", &[b'm'; 8192], Some(11), "default"),
    ("c13", "f13.txt", &[b'n'; 8192], Some(12), "default"),
    ("c14", "f14.txt", &[b'o'; 8192], Some(13), "default"),
    ("c15", "f15.txt", &[b'p'; 8192], Some(14), "default"),
  ];

  /// Builds a valid changegroup 03 with `count` commits (`1..=16`).
  fn linear_part(count: usize) -> ChangegroupPart {
    let made = history_of(&SIXTEEN_COMMITS[..count]);
    let indices: Vec<usize> = (0..count).collect();
    changegroup(&made, &indices)
  }

  /// Builds a valid changegroup 03 with arbitrary `count` commits (each touching a distinct 8 KiB
  /// file so file-stage batching yields `count` independent `FileGroup` items).
  fn linear_part_many(count: usize) -> ChangegroupPart {
    let labels: &'static [String] = Box::leak(
      (0..count)
        .map(|idx| format!("c{idx:03}"))
        .collect::<Vec<_>>()
        .into_boxed_slice(),
    );
    let files: &'static [String] = Box::leak(
      (0..count)
        .map(|idx| format!("f{idx:03}.txt"))
        .collect::<Vec<_>>()
        .into_boxed_slice(),
    );
    let bodies: &'static [Vec<u8>] = Box::leak(
      (0..count)
        .map(|idx| vec![b'a'.wrapping_add(u8::try_from(idx % 26).unwrap_or(0)); 8192])
        .collect::<Vec<_>>()
        .into_boxed_slice(),
    );
    let commits: Vec<Commit> = (0..count)
      .map(|idx| {
        (
          labels[idx].as_str(),
          files[idx].as_str(),
          bodies[idx].as_slice(),
          idx.checked_sub(1),
          "default",
        )
      })
      .collect();
    let made = history_of(&commits);
    let indices: Vec<usize> = (0..count).collect();
    changegroup(&made, &indices)
  }

  /// Finishes an active `Intake` serially until `Stepped::Done`.
  fn finish_serial(
    mut intake: Intake,
    payload: &[u8],
    store: &mut ContentStore,
    room: &mut Admission,
  ) -> Intaken {
    loop {
      match intake.step(payload, store, room).expect("serial step") {
        Stepped::More => {}
        Stepped::Done => break,
        other => panic!("unexpected serial step: {other:?}"),
      }
    }
    let (fork, intaken) = intake.finish().ok().expect("serial finish");
    fork.release(store).expect("serial release");
    intaken
  }

  /// Runs serial `Intake::step` on `part` as the independent correctness oracle.
  fn serial_oracle(part: &ChangegroupPart) -> Intaken {
    let mut store = ContentStore::new(1 << 24, TEST_WINDOW).expect("oracle store");
    let mut index = HgIndex::new();
    let mut room = Admission::new(u64::MAX);
    let intake = Intake::begin(
      (part.version, part.payload.as_slice()),
      &mut index,
      &mut store,
      &mut room,
    )
    .expect("oracle begin");
    finish_serial(intake, &part.payload, &mut store, &mut room)
  }

  /// Extracts a real multi-item changelog batch from `part`.
  fn sample_changelog_batch(part: &ChangegroupPart) -> Vec<BatchWork> {
    let mut store = ContentStore::new(1 << 24, TEST_WINDOW).expect("batch store");
    let mut index = HgIndex::new();
    let mut room = Admission::new(u64::MAX);
    let intake = Intake::begin(
      (part.version, part.payload.as_slice()),
      &mut index,
      &mut store,
      &mut room,
    )
    .expect("batch begin");
    let (batch, _) = intake
      .prepare_batch_pipelined(&part.payload, &store, &room, (1 << 20, 64, 4))
      .expect("changelog batch prepared");
    intake.abandon(&mut store).expect("batch abandon");
    batch
  }

  /// Reads one named refusal/metric counter from shard-local state.
  fn read_counter(name: &str) -> u64 {
    crate::state::with_state(|state| state.refusals.get(name).copied().unwrap_or(0)).unwrap_or(0)
  }

  /// Constructs an in-memory [`VerifyPool`] wired to two mock worker channels (no spawned tasks)
  /// so unit tests control slice delivery order, timing, and `others_waiting` deterministically.
  fn manual_pool_with_two_workers() -> (
    VerifyPool,
    Vec<slates_rt::sync::ChannelReceiver<super::VerifySlice>>,
    slates_rt::sync::Sender<VerifySliceDone>,
  ) {
    let (out_tx, out_rx) =
      slates_rt::sync::channel::<VerifySliceDone>(2 * VERIFY_WORKER_BURST_CREDITS)
        .expect("out channel");
    let mut workers = Vec::new();
    let mut worker_rxs = Vec::new();
    for _ in 0..2 {
      let (in_tx, in_rx) =
        slates_rt::sync::channel::<super::VerifySlice>(VERIFY_WORKER_BURST_CREDITS)
          .expect("in channel");
      workers.push(VerifyWorkerSlot {
        in_tx,
        in_flight: 0,
        in_flight_weight: 0,
      });
      worker_rxs.push(in_rx);
    }
    let pool = VerifyPool {
      workers,
      bulk_slots: 0,
      bulk_in_flight: 0,
      out_tx: None,
      out_rx: Some(out_rx),
      initialized: true,
      batches: std::collections::VecDeque::new(),
      pending_slices: std::collections::VecDeque::new(),
      next_seq: 0,
      quantum_ns: 1_000,
      quantum_slice_bytes: 1 << 20,
    };
    (pool, worker_rxs, out_tx)
  }

  /// Starts a multi-shard `StoredDaemon` for live `VerifyPool` stealing and cancel-safety gates.
  fn verify_test_daemon(name: &str, shards: u16) -> crate::test_store::StoredDaemon {
    let profile = crate::daemon::test_profile();
    let instance = format!("{name}-{}-{shards}", std::process::id());
    let config = crate::DaemonConfig::derive(&profile, &instance, Some(shards));
    let daemon = crate::test_store::StoredDaemon::start(
      name,
      &profile,
      config,
      crate::SegmentSource::Create { name: instance },
    )
    .expect("verify test daemon starts");
    daemon
      .bootstrap(true)
      .expect("verify test daemon bootstraps");
    daemon
  }

  /// W9-HG-STEAL (`step_ceiling_ns` & `others_waiting` gate):
  /// Do: queue a real multi-item batch into `VerifyPool` whose pending slices remain un-dispatched
  /// (simulating busy remote workers at full credit) and drive `steal_front_turn` under three
  /// deterministic regimes:
  ///   (a) `others_waiting() == true` -> steals strictly `0` items and requests yield;
  ///   (b) exhausted `ceiling_ns == 0` -> steals strictly `1` item and requests yield;
  ///   (c) generous `ceiling_ns` with `!others_waiting()` -> steals remaining items and stops at
  ///       `front_is_ready()`.
  /// Expect: exact item counts in every regime and complete exact-order reassembly.
  #[test]
  fn w9_hg_verify_pool_steal_turn_enforces_step_ceiling_and_others_waiting() {
    let part = linear_part(8);
    let batch = sample_changelog_batch(&part);
    let total = batch.len();
    assert_eq!(total, 8, "expected 8 changelog items");
    let (mut pool, _worker_rxs, _out_tx) = manual_pool_with_two_workers();
    // Hold both mock workers at full interactive credit so slices stay queued for stealing.
    for worker in &mut pool.workers {
      worker.in_flight = super::VERIFY_WORKER_CREDITS;
    }
    pool
      .batches
      .push_back(QueuedBatch::new(0, total, None, None));
    pool.pending_slices.extend(slice_batch_lpt(0, batch, 1, 2));

    let (stolen_waiting, stop_waiting) = pool
      .steal_front_turn(u64::MAX, || 100, || true)
      .expect("waiting turn ok");
    assert_eq!(
      (stolen_waiting, stop_waiting),
      (0, StealStop::OthersWaiting)
    );

    let (stolen_ceiling, stop_ceiling) = pool
      .steal_front_turn(0, || 100, || false)
      .expect("ceiling turn ok");
    assert_eq!((stolen_ceiling, stop_ceiling), (1, StealStop::HitCeiling));
    assert!(!pool.front_is_ready());

    let (stolen_rest, stop_rest) = pool
      .steal_front_turn(u64::MAX, || 100, || false)
      .expect("full turn ok");
    assert_eq!(usize::try_from(stolen_rest).expect("fits usize"), total - 1);
    assert_eq!(stop_rest, StealStop::Exhausted);
    assert!(pool.front_is_ready());
    let done = pool.pop_front_done().expect("front reassembles whole");
    assert_eq!(done.len(), total);
  }

  /// Drains all slices currently queued in `worker_rxs`, executes them in reversed order, and
  /// pushes every completion into `out_tx`.
  fn execute_dispatched_reversed(
    worker_rxs: &mut [slates_rt::sync::ChannelReceiver<super::VerifySlice>],
    out_tx: &slates_rt::sync::Sender<VerifySliceDone>,
  ) {
    let mut dispatched = Vec::new();
    for (worker_idx, rx) in worker_rxs.iter_mut().enumerate() {
      while let Ok(Some(slice)) = rx.try_recv() {
        dispatched.push((worker_idx, slice));
      }
    }
    dispatched.reverse();
    for (worker_idx, slice) in dispatched {
      let results = slice
        .items
        .into_iter()
        .map(|(index, work)| (index, verify_batch_item(work)))
        .collect();
      let sent = out_tx.try_send(VerifySliceDone {
        worker_idx,
        batch_seq: slice.batch_seq,
        weight: slice.weight,
        results,
        aborted_items: None,
      });
      assert!(sent.is_ok(), "completion fits bounded out channel");
    }
  }

  /// W9-HG-STEAL (out-of-order multi-credit completion ordering & speculative discard safety):
  /// Do: enqueue two real batches (`Batch 0` and speculative `Batch 1`) onto a 2-worker
  /// `VerifyPool`, dispatch slices in burst mode, discard speculative `Batch 1` while its slices
  /// are in flight, deliver all completions in reversed order across workers (including stale
  /// `Batch 1` completions), then apply `Batch 0` and complete the rest of the changegroup.
  /// Expect: exact changegroup item ordering (`apply_batch` matches serial oracle bit-exact),
  /// stale discarded completions never contaminate `Batch 0`, and every worker's `in_flight` and
  /// `in_flight_weight` return to exact `0`.
  #[test]
  fn w9_hg_verify_pool_out_of_order_multi_credit_and_discarded_completions() {
    let part = linear_part(8);
    let expected = serial_oracle(&part);
    let mut store = ContentStore::new(1 << 24, TEST_WINDOW).expect("ooo store");
    let mut index = HgIndex::new();
    let mut room = Admission::new(u64::MAX);
    let mut intake = Intake::begin(
      (part.version, part.payload.as_slice()),
      &mut index,
      &mut store,
      &mut room,
    )
    .expect("ooo begin");

    let (batch0, cursor1) = intake
      .prepare_batch_pipelined(&part.payload, &store, &room, (1 << 20, 4, 2))
      .expect("batch0 prepared");
    let cursor1 = cursor1.expect("batch0 produces cursor1");
    let (batch1, _) = intake
      .prepare_batch_from_cursor(&part.payload, &store, &room, &cursor1, (1 << 20, 4, 2))
      .expect("batch1 prepared");

    let (mut pool, mut worker_rxs, out_tx) = manual_pool_with_two_workers();
    pool.enqueue_batch(batch0, None, None);
    pool.enqueue_batch(batch1, Some(cursor1), None);
    assert!(pool.pump_burst(), "burst pump dispatches slices");
    assert!(pool.total_in_flight() >= 2, "multi-credit slices in flight");

    // Discard speculative Batch 1 while its slices are already queued in worker channels.
    pool.batches.pop_back();
    execute_dispatched_reversed(&mut worker_rxs, &out_tx);

    assert!(pool.pump(), "pump drains out-of-order and stale slices");
    assert_eq!(pool.total_in_flight(), 0);
    assert!(pool.workers.iter().all(|w| w.in_flight_weight == 0));
    assert!(pool.front_is_ready());
    let done0 = pool.pop_front_done().expect("batch0 reassembled in order");
    intake
      .apply_batch(&mut store, &mut room, done0)
      .expect("batch0 applies cleanly in exact stream order");

    let actual = finish_serial(intake, &part.payload, &mut store, &mut room);
    assert_eq!(actual.changesets, expected.changesets);
    assert_eq!(actual.kept, expected.kept);
    assert_eq!(actual.texts, expected.texts);
  }

  /// W9-HG-STEAL (live multi-shard cancel-safety on `VerifyPool::drop`):
  /// Do: on a live 4-shard daemon, enqueue an 8-item batch into `VerifyPool`, dispatch slices onto
  /// remote workers `1..3`, drop `VerifyPool` mid-flight without awaiting completions, and shut
  /// down the daemon.
  /// Expect: dropping `VerifyPool` mid-flight tears down all remote worker tasks cleanly so
  /// `daemon.stop()` returns promptly without hanging or leaking worker tasks.
  #[test]
  fn w9_hg_verify_pool_cancel_safety_on_multi_shard_daemon() {
    let daemon = verify_test_daemon("w9-steal-cancel", 4);
    let part = linear_part(8);
    let had_remote = crate::test_store::run_on_first(
      &daemon,
      move || {
        let part = part.clone();
        async move {
          let batch = sample_changelog_batch(&part);
          let mut cancelled = VerifyPool::default();
          cancelled.ensure_workers();
          cancelled.quantum_slice_bytes = 1;
          cancelled.enqueue_batch(batch, None, None);
          let remote = cancelled.has_remote_workers();
          drop(cancelled);
          slates_rt::futures::yield_now().await;
          remote
        }
      },
      std::time::Duration::from_secs(30),
    );
    daemon.stop();
    assert!(
      had_remote,
      "4-shard daemon must launch remote verify workers"
    );
  }

  /// Runs a multi-file live `VerifyPool::await_front_batch(true)` pass on shard 0 of a 4-shard
  /// daemon with `expected_files` strictly exceeding all interactive worker credits (remote shards
  /// plus parked `BulkPool` helpers) so shard 0 genuinely steals >= 1 item.
  async fn run_live_steal_files_batch(
    part: ChangegroupPart,
    expected_files: usize,
  ) -> (Intaken, u64, u64) {
    let mut store = ContentStore::new(1 << 24, TEST_WINDOW).expect("nv store");
    let mut index = HgIndex::new();
    let mut room = Admission::new(u64::MAX);
    let mut intake = Intake::begin(
      (part.version, part.payload.as_slice()),
      &mut index,
      &mut store,
      &mut room,
    )
    .expect("nv begin");
    while !intake.in_files_stage() {
      let _ = intake
        .step(&part.payload, &mut store, &mut room)
        .expect("advance to files");
    }
    let (batch, _) = intake
      .prepare_batch_pipelined(
        &part.payload,
        &store,
        &room,
        (1 << 22, expected_files.max(64), 3),
      )
      .expect("multi-file batch prepared");
    assert_eq!(
      batch.len(),
      expected_files,
      "expected all {expected_files} files in batch"
    );

    let before_stolen = read_counter(HG_PUSH_ORIGIN_STOLEN_ITEMS);
    let before_origin = read_counter(HG_PUSH_ORIGIN_VERIFY_ITEMS);

    let max_item_weight = batch.iter().map(BatchWork::weight).max().unwrap_or(1);
    let mut pool = VerifyPool::default();
    pool.ensure_workers();
    pool.quantum_slice_bytes = max_item_weight;
    pool.enqueue_batch(batch, None, None);
    let done = pool
      .await_front_batch(true)
      .await
      .expect("multi-file live steal completes");
    drop(pool);

    intake
      .apply_batch(&mut store, &mut room, done)
      .expect("multi-file batch applies");
    let actual = finish_serial(intake, &part.payload, &mut store, &mut room);
    let stolen_delta = read_counter(HG_PUSH_ORIGIN_STOLEN_ITEMS).saturating_sub(before_stolen);
    let origin_delta = read_counter(HG_PUSH_ORIGIN_VERIFY_ITEMS).saturating_sub(before_origin);
    (actual, stolen_delta, origin_delta)
  }

  /// W9-HG-STEAL (non-vacuous live stealing counter on a multi-file batch):
  /// Do: build a multi-commit / multi-file changegroup sized strictly above all interactive worker
  /// credits (remote shards × 2 + parked `BulkPool` helpers × 1) and drive
  /// `VerifyPool::await_front_batch(true)` on a live 4-shard daemon so shard 0 MUST cooperatively
  /// steal at least one item while workers verify.
  /// Expect: `HG_PUSH_ORIGIN_STOLEN_ITEMS > 0` (non-vacuity), `HG_PUSH_ORIGIN_VERIFY_ITEMS == 0`,
  /// and exact bit-for-bit parity with serial `Intake::step`.
  #[test]
  fn w9_hg_verify_pool_live_stealing_non_vacuity_on_multi_shard_daemon() {
    let commits = crate::daemon::test_profile()
      .facts
      .cpus_at_once()
      .saturating_mul(2)
      .max(16);
    let part = linear_part_many(commits);
    let expected = serial_oracle(&part);
    let daemon = verify_test_daemon("w9-steal-nv", 4);
    let (actual, stolen_delta, origin_delta) = crate::test_store::run_on_first(
      &daemon,
      move || run_live_steal_files_batch(part.clone(), commits),
      std::time::Duration::from_secs(30),
    );
    daemon.stop();
    assert!(
      stolen_delta > 0,
      "non-vacuity: shard 0 must cooperatively steal >= 1 item when {commits} slices exceed worker credits"
    );
    assert_eq!(
      origin_delta, 0,
      "multi-shard push must record 0 planned/fallback origin verify items"
    );
    assert_eq!(actual.changesets, expected.changesets);
    assert_eq!(actual.kept, expected.kept);
    assert_eq!(actual.texts, expected.texts);
  }

  /// Reads the shard-local runtime `waiting_found` counter directly from `ShardContext`.
  fn read_waiting_found() -> u64 {
    slates_rt::registry::with_current(|context| context.counters().waiting_found).unwrap_or(0)
  }

  /// Spawns one concurrent `await_front_batch(true)` task over a manual 2-worker [`VerifyPool`]
  /// loaded with an 8-item batch (4 dispatched + 4 pending stealable slices).
  fn spawn_concurrent_await_task(
    part: &ChangegroupPart,
  ) -> (
    slates_rt::shard::TaskId,
    slates_rt::sync::ChannelReceiver<usize>,
    Vec<slates_rt::sync::ChannelReceiver<super::VerifySlice>>,
    slates_rt::sync::Sender<VerifySliceDone>,
  ) {
    let batch = sample_changelog_batch(part);
    let item_cap = batch.iter().map(BatchWork::weight).max().unwrap_or(1);
    let (mut pool, worker_rxs, out_tx) = manual_pool_with_two_workers();
    pool.quantum_slice_bytes = item_cap;
    pool.enqueue_batch(batch, None, None);
    assert!(
      pool.stealable_slice_pos().is_some(),
      "concurrent test requires pending stealable slices"
    );
    let (res_tx, res_rx) = slates_rt::sync::channel::<usize>(1).expect("res channel");
    let id = slates_rt::futures::spawn(async move {
      let done = pool.await_front_batch(true).await;
      let count = done.map_or(0, |items| items.len());
      let _ = res_tx.try_send(count);
    })
    .expect("spawn await task");
    (id, res_rx, worker_rxs, out_tx)
  }

  /// Drives two concurrent `await_front_batch(true)` tasks on shard 0 while delaying remote
  /// completions across `200` cooperative yields, returning `(waiting_found_delta, count_a, count_b)`.
  async fn run_concurrent_await_front_batch(part: ChangegroupPart) -> (u64, usize, usize) {
    let before_found = read_waiting_found();
    let (id_a, mut res_a, mut rxs_a, tx_a) = spawn_concurrent_await_task(&part);
    let (id_b, mut res_b, mut rxs_b, tx_b) = spawn_concurrent_await_task(&part);

    // Give both tasks 200 turns with zero completions arriving; if `OthersWaiting` spins
    // `yield_now()` instead of parking on `await_one_completion()`, `waiting_found` explodes
    // by >= 400 during this window alone.
    for _ in 0..200 {
      slates_rt::futures::yield_now().await;
    }

    for _ in 0..16 {
      execute_dispatched_reversed(&mut rxs_a, &tx_a);
      execute_dispatched_reversed(&mut rxs_b, &tx_b);
      slates_rt::futures::yield_now().await;
    }
    slates_rt::futures::join(id_a).await.expect("join task a");
    slates_rt::futures::join(id_b).await.expect("join task b");
    let count_a = res_a.try_recv().ok().flatten().unwrap_or(0);
    let count_b = res_b.try_recv().ok().flatten().unwrap_or(0);
    let delta = read_waiting_found().saturating_sub(before_found);
    (delta, count_a, count_b)
  }

  /// W9-HG-STEAL R1 P2 blocker regression (`StealStop::OthersWaiting` must park, never spin):
  /// Do: spawn two concurrent `VerifyPool::await_front_batch(true)` tasks on shard 0 with pending
  /// stealable slices while remote completions are held back across 200 cooperative driver yields,
  /// then release completions in reversed order.
  /// Expect: both tasks park cleanly on `await_one_completion().await` so `rt.waiting_found` stays
  /// strictly bounded (`<= 40`, vs `>= 400` under the `yield_now()` busy-spin bug) and both tasks
  /// reassemble all 8 items.
  #[test]
  fn w9_hg_verify_pool_concurrent_await_front_batch_parks_without_spinning() {
    let part = linear_part(8);
    let daemon = verify_test_daemon("w9-steal-park", 4);
    let (found_delta, count_a, count_b) = crate::test_store::run_on_first(
      &daemon,
      move || run_concurrent_await_front_batch(part.clone()),
      std::time::Duration::from_secs(30),
    );
    daemon.stop();
    assert_eq!((count_a, count_b), (8, 8));
    assert!(
      found_delta <= 40,
      "concurrent await_front_batch must park on OthersWaiting instead of spinning: rt.waiting_found delta={found_delta}"
    );
  }

  /// Runs a 16-file live batch with `quantum_slice_bytes` set strictly below every item's weight.
  async fn run_live_oversized_files_batch(part: ChangegroupPart) -> (Intaken, u64, u64) {
    let mut store = ContentStore::new(1 << 24, TEST_WINDOW).expect("ov store");
    let mut index = HgIndex::new();
    let mut room = Admission::new(u64::MAX);
    let mut intake = Intake::begin(
      (part.version, part.payload.as_slice()),
      &mut index,
      &mut store,
      &mut room,
    )
    .expect("ov begin");
    while !intake.in_files_stage() {
      let _ = intake
        .step(&part.payload, &mut store, &mut room)
        .expect("advance to files");
    }
    let (batch, _) = intake
      .prepare_batch_pipelined(&part.payload, &store, &room, (1 << 22, 64, 3))
      .expect("16-file oversized batch prepared");
    let before_stolen = read_counter(HG_PUSH_ORIGIN_STOLEN_ITEMS);
    let before_origin = read_counter(HG_PUSH_ORIGIN_VERIFY_ITEMS);

    let mut pool = VerifyPool::default();
    pool.ensure_workers();
    pool.quantum_slice_bytes = 1;
    pool.enqueue_batch(batch, None, None);
    let done = pool
      .await_front_batch(true)
      .await
      .expect("16-file oversized batch completes via remote workers");
    drop(pool);

    intake
      .apply_batch(&mut store, &mut room, done)
      .expect("16-file oversized batch applies");
    let actual = finish_serial(intake, &part.payload, &mut store, &mut room);
    let stolen_delta = read_counter(HG_PUSH_ORIGIN_STOLEN_ITEMS).saturating_sub(before_stolen);
    let origin_delta = read_counter(HG_PUSH_ORIGIN_VERIFY_ITEMS).saturating_sub(before_origin);
    (actual, stolen_delta, origin_delta)
  }

  /// W9-HG-STEAL R1 P3 (`pop_stealable_item` weight cap):
  /// Do: (a) queue real items whose weight exceeds `pool.quantum_slice_bytes` and inspect
  /// `stealable_slice_pos` / `pop_stealable_item`; (b) drive a live 16-file batch on a 4-shard
  /// daemon with `pool.quantum_slice_bytes = 1` (below every 8 KiB file).
  /// Expect: shard 0 steals strictly `0` oversized items and remote workers verify every item
  /// bit-identically to the serial oracle.
  #[test]
  fn w9_hg_verify_pool_skips_oversized_items_for_stealing_and_remote_workers_finish() {
    let part8 = linear_part(8);
    let batch = sample_changelog_batch(&part8);
    let min_weight = batch.iter().map(BatchWork::weight).min().unwrap_or(1);
    assert!(min_weight > 1, "real changelog items weigh > 1 byte");
    let (mut pool, _worker_rxs, _out_tx) = manual_pool_with_two_workers();
    pool.quantum_slice_bytes = min_weight.saturating_sub(1);
    for worker in &mut pool.workers {
      worker.in_flight = super::VERIFY_WORKER_CREDITS;
    }
    pool
      .batches
      .push_back(QueuedBatch::new(0, batch.len(), None, None));
    pool
      .pending_slices
      .extend(slice_batch_lpt(0, batch, pool.quantum_slice_bytes, 2));
    assert!(
      pool.stealable_slice_pos().is_none(),
      "oversized pending slices must not be offered to shard-0 stealing"
    );
    assert!(
      pool.pop_stealable_item().is_none(),
      "pop_stealable_item must refuse items heavier than quantum_slice_bytes"
    );

    let part16 = linear_part(16);
    let expected = serial_oracle(&part16);
    let daemon = verify_test_daemon("w9-steal-cap", 4);
    let (actual, stolen_delta, origin_delta) = crate::test_store::run_on_first(
      &daemon,
      move || run_live_oversized_files_batch(part16.clone()),
      std::time::Duration::from_secs(30),
    );
    daemon.stop();
    assert_eq!(
      stolen_delta, 0,
      "shard 0 must steal 0 items exceeding quantum_slice_bytes"
    );
    assert_eq!(origin_delta, 0);
    assert_eq!(actual.changesets, expected.changesets);
    assert_eq!(actual.kept, expected.kept);
    assert_eq!(actual.texts, expected.texts);
  }

  /// Polls `run_verify_worker` over `VERIFY_WORKER_BURST_CREDITS` preloaded single-item slices
  /// with `quantum_ns = 0`, returning `(completed_slices, pending_polls)`.
  fn poll_burst_worker_slices(batch: Vec<BatchWork>) -> (usize, usize) {
    let (in_tx, in_rx) =
      slates_rt::sync::channel::<super::VerifySlice>(VERIFY_WORKER_BURST_CREDITS)
        .expect("in channel");
    let (out_tx, mut out_rx) =
      slates_rt::sync::channel::<VerifySliceDone>(VERIFY_WORKER_BURST_CREDITS)
        .expect("out channel");
    for (index, item) in batch.into_iter().enumerate() {
      let weight = item.weight();
      let sent = in_tx.try_send(super::VerifySlice {
        batch_seq: 0,
        weight,
        items: vec![(index, item)],
      });
      assert!(sent.is_ok(), "preload burst slice");
    }
    drop(in_tx);

    let mut worker = core::pin::pin!(super::run_verify_worker(0, in_rx, out_tx, 0));
    let waker = core::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    let mut pending_polls = 0usize;
    let mut completed = 0usize;
    for _ in 0..64 {
      let done = worker.as_mut().poll(&mut cx).is_ready();
      while let Ok(Some(_)) = out_rx.try_recv() {
        completed += 1;
      }
      if done {
        break;
      }
      pending_polls += 1;
    }
    (completed, pending_polls)
  }

  /// W9-HG-STEAL R1 P3 (`run_verify_worker` burst pacing):
  /// Do: preload `VERIFY_WORKER_BURST_CREDITS` (8) single-item slices into `run_verify_worker`
  /// with `quantum_ns = 0` and manually poll the worker future until all 8 completions arrive.
  /// Expect: `verify_worker_ceiling_ns` caps `HEARTBEAT_NS` to `STEP_QUANTUM_CEILING_NS`, and
  /// `run_verify_worker` yields cleanly between burst slices (`pending_polls >= 7`) instead of
  /// draining all 8 burst slices inside one un-yielded poll step.
  #[test]
  fn w9_hg_verify_worker_yields_between_burst_slices() {
    assert_eq!(
      verify_worker_ceiling_ns(Some(crate::daemon::HEARTBEAT_NS), 50_000),
      crate::config::STEP_QUANTUM_CEILING_NS
    );
    assert_eq!(verify_worker_ceiling_ns(Some(0), 50_000), 50_000);
    assert_eq!(verify_worker_ceiling_ns(Some(100_000), 50_000), 100_000);

    let part = linear_part(VERIFY_WORKER_BURST_CREDITS);
    let batch = sample_changelog_batch(&part);
    assert_eq!(batch.len(), VERIFY_WORKER_BURST_CREDITS);
    let (completed, pending_polls) = poll_burst_worker_slices(batch);
    assert_eq!(completed, VERIFY_WORKER_BURST_CREDITS);
    assert!(
      pending_polls >= VERIFY_WORKER_BURST_CREDITS - 1,
      "run_verify_worker must yield between back-to-back burst slices, got pending_polls={pending_polls}"
    );
  }

  /// Polls `pool.await_front_batch(true)` once with a no-op waker and reports whether it
  /// immediately failed fast with `Poll::Ready(None)`.
  fn poll_await_front_failed_fast(pool: &mut VerifyPool) -> bool {
    let mut fut = core::pin::pin!(pool.await_front_batch(true));
    let waker = core::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    matches!(fut.as_mut().poll(&mut cx), core::task::Poll::Ready(None))
  }

  /// W9-HG-STEAL R2 polish (`drain_ready_completions` fail-fast on closed `out_rx`):
  /// Do: (a) check an idle/single-shard `VerifyPool::default()` (`workers.is_empty()`,
  /// `out_rx.is_none()`); (b) drop `out_tx` on a live 2-worker pool with pending stealable slices,
  /// trigger `drain_ready_completions()` twice so the second call enters with `out_rx == None` and
  /// `!workers.is_empty()`, then call `pump()` and poll `await_front_batch(true)` once.
  /// Expect: (a) idle pool returns `true`; (b) both `drain_ready_completions()` calls and `pump()`
  /// return `false`, and `await_front_batch(true)` fails fast (`Poll::Ready(None)`) without
  /// wasting a shard-0 steal turn on any pending slice.
  #[test]
  fn w9_hg_verify_pool_drain_ready_completions_fails_fast_when_out_rx_closed() {
    let mut idle = VerifyPool::default();
    assert!(
      idle.drain_ready_completions() && idle.pump(),
      "idle/single-shard pool with no workers must keep drain_ready_completions and pump true"
    );

    let part = linear_part(8);
    let batch = sample_changelog_batch(&part);
    let item_cap = batch.iter().map(BatchWork::weight).max().unwrap_or(1);
    let (mut pool, _worker_rxs, out_tx) = manual_pool_with_two_workers();
    pool.quantum_slice_bytes = item_cap;
    pool.enqueue_batch(batch, None, None);
    let pending_before = pool.pending_slices.len();
    assert!(
      pending_before > 0 && pool.stealable_slice_pos().is_some(),
      "test requires pending stealable slices before out_rx closes"
    );

    drop(out_tx);
    assert!(
      !pool.drain_ready_completions() && pool.out_rx.is_none(),
      "first drain observes closed out_rx, clears out_rx, and returns false"
    );
    assert!(
      !pool.drain_ready_completions() && !pool.pump(),
      "subsequent drain and pump with out_rx == None and live workers must fail fast"
    );
    assert!(
      poll_await_front_failed_fast(&mut pool),
      "await_front_batch must fail fast on closed out_rx"
    );
    assert_eq!(
      pool.pending_slices.len(),
      pending_before,
      "fail-fast must not waste a shard-0 steal turn on pending slices"
    );
  }

  /// Controllable task handle and channels for concurrent `await_while_pumping_and_stealing` tests.
  struct ConcurrentTargetTask {
    id: slates_rt::shard::TaskId,
    target_tx: slates_rt::sync::Sender<u64>,
    res_rx: slates_rt::sync::ChannelReceiver<Option<u64>>,
    poll_rx: slates_rt::sync::ChannelReceiver<bool>,
    worker_rxs: Vec<slates_rt::sync::ChannelReceiver<super::VerifySlice>>,
    out_tx: slates_rt::sync::Sender<VerifySliceDone>,
  }

  /// Outcome of [`run_concurrent_await_while_pumping_and_stealing`].
  struct ConcurrentTargetParkOutcome {
    found_delta: u64,
    stolen_delta: u64,
    polls_a_idle: Vec<bool>,
    polls_b_idle: Vec<bool>,
    polls_a_worker: Vec<bool>,
    worker0_refilled: usize,
    out_a: Option<u64>,
    out_b: Option<u64>,
  }

  /// Spawns one concurrent `await_while_pumping_and_stealing(target_fut, true)` task over a manual
  /// 2-worker [`VerifyPool`] loaded with an 8-item batch (4 dispatched + 4 pending stealable slices).
  /// Records `poll.is_pending()` for every poll so the driver can assert strictly one `Poll::Pending`
  /// with zero self-wake (`yield_now()`) while `others_waiting()` is true and `stolen == 0`.
  fn spawn_concurrent_target_await_task(part: &ChangegroupPart) -> ConcurrentTargetTask {
    let batch = sample_changelog_batch(part);
    let item_cap = batch.iter().map(BatchWork::weight).max().unwrap_or(1);
    let (mut pool, worker_rxs, out_tx) = manual_pool_with_two_workers();
    pool.quantum_slice_bytes = item_cap;
    pool.enqueue_batch(batch, None, None);
    assert!(
      pool.stealable_slice_pos().is_some(),
      "concurrent target await test requires pending stealable slices"
    );
    let (target_tx, mut target_rx) = slates_rt::sync::channel::<u64>(1).expect("target channel");
    let (res_tx, res_rx) = slates_rt::sync::channel::<Option<u64>>(1).expect("res channel");
    let (poll_tx, poll_rx) = slates_rt::sync::channel::<bool>(16).expect("poll channel");
    let id = slates_rt::futures::spawn(async move {
      let mut first_poll = true;
      let target_fut = core::pin::pin!(target_rx.recv());
      let mut fut = core::pin::pin!(pool.await_while_pumping_and_stealing(target_fut, true));
      let outcome = core::future::poll_fn(|cx| {
        if first_poll {
          first_poll = false;
          assert!(
            slates_rt::futures::others_waiting(),
            "non-vacuity: concurrent await_while_pumping_and_stealing requires others_waiting() on first poll"
          );
        }
        let poll = fut.as_mut().poll(cx);
        let _ = poll_tx.try_send(poll.is_pending());
        poll
      })
      .await
      .ok();
      let _ = res_tx.try_send(outcome);
    })
    .expect("spawn target await task");
    ConcurrentTargetTask {
      id,
      target_tx,
      res_rx,
      poll_rx,
      worker_rxs,
      out_tx,
    }
  }

  /// Drains all recorded `poll.is_pending()` observations currently buffered in `poll_rx`.
  fn drain_poll_observations(poll_rx: &mut slates_rt::sync::ChannelReceiver<bool>) -> Vec<bool> {
    let mut polls = Vec::new();
    while let Ok(Some(is_pending)) = poll_rx.try_recv() {
      polls.push(is_pending);
    }
    polls
  }

  /// Completes one dispatched slice from `worker_rxs[0]` and sends its completion to `out_tx`.
  fn complete_one_worker_slice(
    worker_rxs: &mut [slates_rt::sync::ChannelReceiver<super::VerifySlice>],
    out_tx: &slates_rt::sync::Sender<VerifySliceDone>,
  ) -> bool {
    let Some(rx) = worker_rxs.first_mut() else {
      return false;
    };
    let Ok(Some(slice)) = rx.try_recv() else {
      return false;
    };
    let results = slice
      .items
      .into_iter()
      .map(|(index, item)| (index, verify_batch_item(item)))
      .collect();
    out_tx
      .try_send(VerifySliceDone {
        worker_idx: 0,
        batch_seq: slice.batch_seq,
        weight: slice.weight,
        results,
        aborted_items: None,
      })
      .is_ok()
  }

  /// Counts and drains all queued slices currently waiting on `worker_rxs[0]`.
  fn drain_worker_zero_slices(
    worker_rxs: &mut [slates_rt::sync::ChannelReceiver<super::VerifySlice>],
  ) -> usize {
    let Some(rx) = worker_rxs.first_mut() else {
      return 0;
    };
    let mut count = 0usize;
    while let Ok(Some(_)) = rx.try_recv() {
      count += 1;
    }
    count
  }

  /// Drives two concurrent `await_while_pumping_and_stealing(target_fut, true)` tasks on shard 0
  /// while holding back targets and remote completions across `200` cooperative yields, then wakes
  /// task A via a worker completion and both tasks via their targets.
  async fn run_concurrent_await_while_pumping_and_stealing(
    part: ChangegroupPart,
  ) -> ConcurrentTargetParkOutcome {
    let before_found = read_waiting_found();
    let before_stolen = read_counter(HG_PUSH_ORIGIN_STOLEN_ITEMS);
    let mut task_a = spawn_concurrent_target_await_task(&part);
    let mut task_b = spawn_concurrent_target_await_task(&part);

    // Give both tasks 200 turns with neither targets nor worker completions arriving.
    // If `yield_after_steal` called `yield_now()` when `stolen == 0` under `others_waiting()`
    // instead of returning `None` directly to `poll_target_or_worker`, each task would wake its
    // own waker on poll 1 and observe 2 pending polls here instead of 1; a loop-level busy-spin
    // would additionally inflate `waiting_found`.
    for _ in 0..200 {
      slates_rt::futures::yield_now().await;
    }
    let found_delta = read_waiting_found().saturating_sub(before_found);
    let stolen_delta = read_counter(HG_PUSH_ORIGIN_STOLEN_ITEMS).saturating_sub(before_stolen);
    let polls_a_idle = drain_poll_observations(&mut task_a.poll_rx);
    let polls_b_idle = drain_poll_observations(&mut task_b.poll_rx);

    // Wake task A via one worker completion and confirm `poll_target_or_worker` applies it,
    // refills worker 0 back up to `VERIFY_WORKER_CREDITS` (2), and re-parks in a single poll
    // without self-waking before waking both targets.
    assert!(
      complete_one_worker_slice(&mut task_a.worker_rxs, &task_a.out_tx),
      "worker 0 must hold an initial dispatched slice"
    );
    for _ in 0..4 {
      slates_rt::futures::yield_now().await;
    }
    let polls_a_worker = drain_poll_observations(&mut task_a.poll_rx);
    let worker0_refilled = drain_worker_zero_slices(&mut task_a.worker_rxs);

    let _ = task_a.target_tx.try_send(42);
    let _ = task_b.target_tx.try_send(99);
    slates_rt::futures::join(task_a.id)
      .await
      .expect("join task a");
    slates_rt::futures::join(task_b.id)
      .await
      .expect("join task b");
    let out_a = task_a.res_rx.try_recv().ok().flatten().flatten();
    let out_b = task_b.res_rx.try_recv().ok().flatten().flatten();
    // Keep worker channels alive until both tasks have joined so `out_rx` stays open throughout.
    drop((task_a.out_tx, task_b.worker_rxs, task_b.out_tx));
    ConcurrentTargetParkOutcome {
      found_delta,
      stolen_delta,
      polls_a_idle,
      polls_b_idle,
      polls_a_worker,
      worker0_refilled,
      out_a,
      out_b,
    }
  }

  /// W9-HG-STEAL R2 polish (`await_while_pumping_and_stealing` / `yield_after_steal` parks on poll
  /// 1 without self-waking when `stolen == 0` under `others_waiting()`):
  /// Do: spawn two concurrent `VerifyPool::await_while_pumping_and_stealing(target_fut, true)`
  /// tasks on shard 0 with pending stealable slices while targets and remote completions are held
  /// back across 200 cooperative driver yields, then deliver one worker completion to task A and
  /// resolve both targets.
  /// Expect: on poll 1 both tasks observe `others_waiting() == true`, steal `0` items, skip
  /// `yield_now()` in `yield_after_steal` (returning `Poll::Pending` without waking their own
  /// waker: strictly `1` pending poll each across 200 turns instead of `2` under a spurious
  /// `yield_now()`), and park cleanly in `poll_target_or_worker` (`rt.waiting_found <= 40`);
  /// waking task A via a worker completion runs strictly `1` additional pending poll (again without
  /// self-waking) and refills worker 0 back to `VERIFY_WORKER_CREDITS` (2); and both tasks return
  /// their exact target values `(Some(42), Some(99))`.
  #[test]
  fn w9_hg_verify_pool_concurrent_await_while_pumping_and_stealing_parks_without_spinning() {
    let part = linear_part(8);
    let daemon = verify_test_daemon("w9-target-park", 4);
    let outcome = crate::test_store::run_on_first(
      &daemon,
      move || run_concurrent_await_while_pumping_and_stealing(part.clone()),
      std::time::Duration::from_secs(30),
    );
    daemon.stop();
    assert_eq!((outcome.out_a, outcome.out_b), (Some(42), Some(99)));
    assert_eq!(
      outcome.stolen_delta, 0,
      "concurrent tasks under others_waiting() must steal 0 items before parking"
    );
    assert_eq!(
      (&outcome.polls_a_idle, &outcome.polls_b_idle),
      (&vec![true], &vec![true]),
      "await_while_pumping_and_stealing must return Poll::Pending without waking its own waker when others_waiting() && stolen == 0"
    );
    assert_eq!(
      outcome.polls_a_worker,
      vec![true],
      "post-worker-completion loop iteration must re-park in 1 pending poll without self-waking"
    );
    assert_eq!(
      outcome.worker0_refilled,
      super::VERIFY_WORKER_CREDITS,
      "poll_target_or_worker must wake on worker completion and refill worker 0 to full credit"
    );
    assert!(
      outcome.found_delta <= 40,
      "concurrent await_while_pumping_and_stealing must park in poll_target_or_worker without loop spinning: rt.waiting_found delta={}",
      outcome.found_delta
    );
  }

  /// Target future that returns `Poll::Pending` on its first poll and `Poll::Ready(value)` on its
  /// second poll, driving `await_while_pumping_and_stealing` past `poll_once(target)` into the
  /// steal/park path without blocking.
  struct PendingOnceTarget {
    pending: bool,
    value: u64,
  }

  impl core::future::Future for PendingOnceTarget {
    type Output = u64;

    fn poll(
      mut self: core::pin::Pin<&mut Self>,
      _cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<u64> {
      if self.pending {
        self.pending = false;
        return core::task::Poll::Pending;
      }
      core::task::Poll::Ready(self.value)
    }
  }

  /// Polls `pool.await_while_pumping_and_stealing(PendingOnceTarget, true)` twice with a no-op
  /// waker, asserting poll 1 returns `Poll::Pending` and poll 2 returns `Poll::Ready(expected)`.
  fn poll_await_target_pending_once(pool: &mut VerifyPool, expected: u64) {
    let target = core::pin::pin!(PendingOnceTarget {
      pending: true,
      value: expected,
    });
    let mut fut = core::pin::pin!(pool.await_while_pumping_and_stealing(target, true));
    let waker = core::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    assert!(
      fut.as_mut().poll(&mut cx).is_pending(),
      "first poll must return Poll::Pending directly from target.await"
    );
    assert_eq!(
      fut.as_mut().poll(&mut cx),
      core::task::Poll::Ready(expected),
      "second poll must resolve directly from target.await"
    );
  }

  /// W9-HG-STEAL R1 P5 (`await_while_pumping_and_stealing` fail-fast on closed pool):
  /// Do: load two live 2-worker pools with pending stealable slices; close `out_tx` on pool (a),
  /// and drop `worker_rxs` while worker 0 has free credit on pool (b); then drive
  /// `await_while_pumping_and_stealing(target, true)` over a target pending on poll 1.
  /// Expect: both pools detect `!self.pump()` on entry, skip `steal_while_target_pending` with
  /// strictly `0` wasted steals (`pending_slices.len()` unchanged), and finish via `target.await`.
  #[test]
  fn w9_hg_verify_pool_await_while_pumping_and_stealing_fails_fast_when_closed() {
    let part = linear_part(8);
    let batch_a = sample_changelog_batch(&part);
    let item_cap = batch_a.iter().map(BatchWork::weight).max().unwrap_or(1);

    let (mut pool_a, _worker_rxs_a, out_tx_a) = manual_pool_with_two_workers();
    pool_a.quantum_slice_bytes = item_cap;
    pool_a.enqueue_batch(batch_a, None, None);
    let pending_a = pool_a.pending_slices.len();
    assert!(pending_a > 0 && pool_a.stealable_slice_pos().is_some());
    drop(out_tx_a);
    poll_await_target_pending_once(&mut pool_a, 77);
    assert!(pool_a.out_rx.is_none());
    assert_eq!(
      pool_a.pending_slices.len(),
      pending_a,
      "closed out_rx must skip steal_while_target_pending with 0 wasted steals"
    );

    let batch_b = sample_changelog_batch(&part);
    let (mut pool_b, worker_rxs_b, _out_tx_b) = manual_pool_with_two_workers();
    pool_b.quantum_slice_bytes = item_cap;
    pool_b.enqueue_batch(batch_b, None, None);
    let pending_b = pool_b.pending_slices.len();
    assert!(pending_b > 0 && pool_b.stealable_slice_pos().is_some());
    pool_b.workers[0].in_flight = 0;
    drop(worker_rxs_b);
    poll_await_target_pending_once(&mut pool_b, 88);
    assert_eq!(
      pool_b.pending_slices.len(),
      pending_b,
      "closed worker channel must skip steal_while_target_pending with 0 wasted steals"
    );
  }

  /// Helper building a fresh unsized fork from `part` inside `state`'s content store.
  fn build_unsized_test_fork(
    state: &mut crate::state::ShardState,
    part: &ChangegroupPart,
  ) -> (HgIndex, Intaken, Vec<slates_hg::push::sized::Landed>) {
    crate::vcs_store::within_budget(state, 1 << 24, |stores| {
      let content = stores.content_mut().expect("content store");
      let mut index = HgIndex::new();
      let mut room = Admission::new(u64::MAX);
      let mut intake = Intake::begin(
        (part.version, part.payload.as_slice()),
        &mut index,
        content,
        &mut room,
      )
      .expect("intake begin");
      while intake
        .step(&part.payload, content, &mut room)
        .expect("intake step")
        != slates_hg::push::intake::Stepped::Done
      {}
      let (mut fork, intaken) = intake.finish().ok().expect("intake finish");
      let _ = fork.rows().seal_all(content).expect("seal baseline");
      let landed = slates_hg::push::sized::raw(&intaken.texts, &part.payload).expect("sized raw");
      index.release(content).expect("release base");
      (fork, intaken, landed)
    })
  }

  /// Builds a synthetic unsized `HgIndex` + `Vec<Landed>` exceeding one `256 KiB` table window
  /// (`8_200` file revisions across 10 logs plus 1 changeset/manifest = `~275 KiB`), guaranteeing
  /// `SizedStager` selects `SortedRunBuilder` on a real daemon shard.
  fn build_bulk_unsized_fork(
    state: &mut crate::state::ShardState,
  ) -> (HgIndex, Vec<slates_hg::push::sized::Landed>) {
    crate::vcs_store::within_budget(state, 1 << 24, |stores| {
      let content = stores.content_mut().expect("content");
      let mut fork = HgIndex::new();
      let cs_text = b"bulk-cs\n";
      let cs_id = *blake3::hash(cs_text).as_bytes();
      let cs_content = content.put_object(cs_text).expect("cs");
      let cs_node = [0x11u8; 20];
      let mf_node = [0x22u8; 20];
      fork
        .append_changesets(
          content,
          &[slates_hg::index::NewChangeset {
            node: cs_node,
            p1: slates_hg::NULL_NODE,
            p2: slates_hg::NULL_NODE,
            flags: 0,
            len: u64::try_from(cs_text.len()).expect("len"),
            text: cs_content,
            manifest: mf_node,
            closed: false,
            branch: b"default",
          }],
        )
        .expect("cs append");
      let mf_text = b"f0\x0000000000000000000000000000000000000000\n";
      let mf_id = *blake3::hash(mf_text).as_bytes();
      let mf_content = content.put_object(mf_text).expect("mf");
      fork
        .append_stored(
          content,
          slates_hg::index::Log::Manifest,
          &[(
            slates_hg::index::NewRevision {
              node: mf_node,
              p1: slates_hg::NULL_NODE,
              p2: slates_hg::NULL_NODE,
              link: cs_node,
              flags: 0,
              len: u64::try_from(mf_text.len()).expect("len"),
              bytes: mf_content,
              block: None,
            },
            (slates_hg::index::NONE, 0, 0),
          )],
        )
        .expect("mf append");
      let mut landed = vec![
        slates_hg::push::sized::Landed {
          path: slates_hg::push::intake::CHANGELOG_PATH.to_vec(),
          node: cs_node,
          len: 32,
          identity: cs_id,
          base: None,
          place: None,
        },
        slates_hg::push::sized::Landed {
          path: slates_hg::push::intake::MANIFEST_PATH.to_vec(),
          node: mf_node,
          len: 48,
          identity: mf_id,
          base: None,
          place: None,
        },
      ];
      let file_text = b"x";
      let file_id = *blake3::hash(file_text).as_bytes();
      let file_content = content.put_object(file_text).expect("file");
      for file_idx in 0_u32..10 {
        let path = format!("dir/file-{file_idx}.txt").into_bytes();
        let mut batch = Vec::with_capacity(820);
        let mut prev = slates_hg::NULL_NODE;
        for rev in 0_u32..820 {
          let mut seed = [0u8; 8];
          seed[0..4].copy_from_slice(&file_idx.to_be_bytes());
          seed[4..8].copy_from_slice(&rev.to_be_bytes());
          let node = *blake3::hash(&seed)
            .as_bytes()
            .first_chunk::<20>()
            .expect("20");
          batch.push((
            slates_hg::index::NewRevision {
              node,
              p1: prev,
              p2: slates_hg::NULL_NODE,
              link: cs_node,
              flags: 0,
              len: 1,
              bytes: file_content,
              block: None,
            },
            (slates_hg::index::NONE, 0, 0),
          ));
          landed.push(slates_hg::push::sized::Landed {
            path: path.clone(),
            node,
            len: 20,
            identity: file_id,
            base: None,
            place: None,
          });
          prev = node;
        }
        fork
          .append_stored(content, slates_hg::index::Log::File(&path), &batch)
          .expect("file append");
      }
      content.release(&cs_content).expect("release cs");
      content.release(&mf_content).expect("release mf");
      content.release(&file_content).expect("release file");
      fork.rows().seal_all(content).expect("seal");
      (fork, landed)
    })
  }

  /// Exercises `SizingGuard::drop` outside `with_state` after buffering/flushing rows in
  /// `SortedRunBuilder`, verifying zero store leak.
  fn check_sizing_guard_drop() -> (HgIndex, u64, u64) {
    let (mut unsized_fork, landed, mid_baseline) = crate::state::with_state(|state| {
      let (fork2, landed) = build_bulk_unsized_fork(state);
      let mid = state
        .vcs_stores
        .content()
        .map_or(0, slates_vcs::ContentStore::used);
      (fork2, landed, mid)
    })
    .expect("unsized bulk fork");
    {
      let mut guard = super::SizingGuard(Some(slates_hg::push::sized::SizedStager::new()));
      let charged_mid = crate::state::with_state(|state| {
        let mut clock = || 0_u64;
        crate::vcs_store::within_budget(state, 1 << 24, |stores| {
          let content = stores.content_mut().expect("content");
          let stager = guard.0.as_mut().expect("stager");
          let mut turns = 0_u32;
          while turns < 10_000 {
            turns = turns.saturating_add(1);
            let _ = stager
              .step_turn(&mut unsized_fork, content, &landed, 0, &mut clock)
              .expect("step");
            if content.used() > mid_baseline {
              break;
            }
          }
          content.used()
        })
      })
      .expect("step guard");
      assert!(
        charged_mid > mid_baseline,
        "non-vacuity: guard must hold buffered SortedRunBuilder rows before drop"
      );
    }
    let after_drop = crate::state::with_state(|state| {
      state
        .vcs_stores
        .content()
        .map_or(0, slates_vcs::ContentStore::used)
    })
    .expect("after drop");
    (unsized_fork, mid_baseline, after_drop)
  }

  /// W11-B (live cooperative `size_fork_sliced` + `SizingGuard` cancel safety):
  /// Do: on a live daemon shard, (a) run `size_fork_sliced` on a tiny single-window fork
  /// (`linear_part(12)`, 36 rows <= 256 KiB window) and verify it writes into the in-memory tail
  /// with zero extra runs (`added_runs == 0`, `rendered().is_some()`, `SIZED >= 36`); (b) run
  /// `size_fork_sliced` on a bulk multi-table fork (`8_202` revisions > 256 KiB window) and verify
  /// it streams every `S` + `X` row through `SortedRunBuilder` (`streamed_rows > 8_200`,
  /// `own_runs()` grows by strictly 1, `rendered().is_some()`); (c) start a `SizingGuard` over a
  /// bulk `SizedStager`, step it into `SizedRows`, and drop the guard outside `with_state`.
  /// Expect: `ContentStore::used()` returns to exact baseline (zero leaks).
  #[test]
  fn w11b_hg_size_fork_sliced_streams_one_run_and_guard_drop_is_leak_free() {
    let daemon = verify_test_daemon("w11b-size-fork", 2);
    let part = linear_part(12);
    let (
      small_runs,
      small_rendered,
      sized_delta,
      bulk_streamed,
      bulk_runs,
      bulk_rendered,
      mid_baseline,
      after_drop,
      after_all,
    ) = crate::test_store::run_on_first(
      &daemon,
      move || {
        let part = part.clone();
        async move {
          let repo = slates_db::catalog::RepositoryId {
            bytes: [0x5Au8; 16],
          };
          let (mut fork, intaken, _, generation) = crate::state::with_state(|state| {
            let record = slates_db::catalog::RepositoryRecord {
              id: repo,
              name: "w11b-size-fork".to_owned(),
              tool: slates_db::catalog::VcsTool::Mercurial,
              format: slates_db::catalog::ObjectFormat::Sha1,
              default_branch: None,
              owner: slates_db::catalog::Principal::Uid {
                host: slates_db::HostId(0),
                uid: 0,
              },
              policy: slates_db::catalog::RepositoryPolicy::default(),
              index_bits: 0,
            };
            crate::vcs_store::make(state, &record);
            let generation = state.vcs_stores.generation_of(repo).expect("repo gen");
            let (fork, intaken, landed) = build_unsized_test_fork(state, &part);
            (fork, intaken, landed, generation)
          })
          .expect("setup on shard");
          let small_runs_before = fork.rows().own_runs();
          let sized_before = read_counter(crate::vcs_store::hg_sized::SIZED);
          let mut small_forked = super::Forked {
            fork,
            intaken,
            generation,
            record: None,
            changegroup: (part.version, part.payload.clone()),
            room: u64::MAX,
            segments: Vec::new(),
            sized: Vec::new(),
          };
          super::size_fork_sliced(repo, &mut small_forked)
            .await
            .expect("small size_fork_sliced");
          assert!(small_forked.sized.is_empty() && small_forked.intaken.texts.is_empty());
          let small_runs = small_forked
            .fork
            .rows()
            .own_runs()
            .saturating_sub(small_runs_before);
          let small_rendered = small_forked.fork.rendered().is_some();
          let sized_delta =
            read_counter(crate::vcs_store::hg_sized::SIZED).saturating_sub(sized_before);

          let (mut bulk_fork, bulk_landed) =
            crate::state::with_state(build_bulk_unsized_fork).expect("bulk fork");
          let bulk_runs_before = bulk_fork.rows().own_runs();
          let mut bulk_forked = super::Forked {
            fork: bulk_fork,
            intaken: super::Intaken::default(),
            generation,
            record: None,
            changegroup: (part.version, Vec::new()),
            room: u64::MAX,
            segments: Vec::new(),
            sized: bulk_landed,
          };
          super::size_fork_sliced(repo, &mut bulk_forked)
            .await
            .expect("bulk size_fork_sliced");
          let bulk_streamed = bulk_forked.fork.rows().counters().streamed_rows;
          let bulk_runs = bulk_forked
            .fork
            .rows()
            .own_runs()
            .saturating_sub(bulk_runs_before);
          let bulk_rendered = bulk_forked.fork.rendered().is_some();

          let (unsized_fork, mid_baseline, after_drop) = check_sizing_guard_drop();
          let after_all = crate::state::with_state(|state| {
            let _ = super::release_index(state, unsized_fork);
            let _ = super::release_index(state, bulk_forked.fork);
            let _ = super::release_index(state, small_forked.fork);
            state
              .vcs_stores
              .content()
              .map_or(0, slates_vcs::ContentStore::used)
          })
          .expect("release forks");
          (
            small_runs,
            small_rendered,
            sized_delta,
            bulk_streamed,
            bulk_runs,
            bulk_rendered,
            mid_baseline,
            after_drop,
            after_all,
          )
        }
      },
      std::time::Duration::from_secs(30),
    );
    daemon.stop();
    assert_eq!(
      small_runs, 0,
      "single-window push must stay in RAM tail with zero extra runs"
    );
    assert!(small_rendered, "small sized fork must be stream-renderable");
    assert!(
      sized_delta >= 36,
      "expected 12 cs + 12 mf + 12 file revisions sized"
    );
    assert!(
      bulk_streamed > 8_200,
      "non-vacuity: multi-table bulk push must stream through SortedRunBuilder"
    );
    assert_eq!(
      bulk_runs, 1,
      "multi-table bulk size_fork_sliced must emit strictly 1 sorted run"
    );
    assert!(bulk_rendered, "bulk sized fork must be stream-renderable");
    assert_eq!(
      after_drop, mid_baseline,
      "SizingGuard::drop mid-stream must release every buffered row and table charge"
    );
    assert_eq!(after_all, 0, "releasing forks must leave zero store leaks");
  }

  /// Builds a multi-file, multi-branch (`default`, `feature`, `stable`), multi-snapshot
  /// changegroup large enough to engage `BulkPool` verify batches, `BulkPool` zstd chunk waves,
  /// and `SortedRunBuilder` index row streaming.
  fn multi_branch_bulk_part(commits: usize, file_bytes: usize) -> ChangegroupPart {
    let branches = ["default", "feature", "stable"];
    let labels: &'static [String] = Box::leak(
      (0..commits)
        .map(|idx| format!("mb{idx:03}"))
        .collect::<Vec<_>>()
        .into_boxed_slice(),
    );
    let files: &'static [String] = Box::leak(
      (0..commits)
        .map(|idx| format!("dir/mod-{idx:04}.txt"))
        .collect::<Vec<_>>()
        .into_boxed_slice(),
    );
    let bodies: &'static [Vec<u8>] = Box::leak(
      (0..commits)
        .map(|idx| {
          let mut buf = format!("commit-{idx:03}-branch-{}\n", branches[idx % 3]).into_bytes();
          let fill = b'a'.wrapping_add(u8::try_from(idx % 26).unwrap_or(0));
          if buf.len() < file_bytes {
            buf.resize(file_bytes, fill);
          }
          buf
        })
        .collect::<Vec<_>>()
        .into_boxed_slice(),
    );
    let mut branch_tip: [Option<usize>; 3] = [None, None, None];
    let mut specs: Vec<Commit> = Vec::with_capacity(commits);
    for idx in 0..commits {
      let branch_idx = idx % 3;
      let parent = branch_tip[branch_idx];
      specs.push((
        labels[idx].as_str(),
        files[idx].as_str(),
        bodies[idx].as_slice(),
        parent,
        branches[branch_idx],
      ));
      branch_tip[branch_idx] = Some(idx);
    }
    let made = history_of(&specs);
    let indices: Vec<usize> = (0..commits).collect();
    changegroup(&made, &indices)
  }

  /// One committed filelog revision entry captured by [`snapshot_committed_hg`].
  type FileSnapRow = (
    Vec<u8>,
    slates_hg::Node,
    slates_vcs::ContentId,
    Option<slates_vcs::ContentId>,
    Option<u32>,
  );

  /// Snapshot of committed `HgIndex` state collected after a full push for byte-parity checks.
  #[derive(Debug, PartialEq, Eq)]
  struct CommittedHgSnapshot {
    rendered: bool,
    topo_heads: Option<Vec<slates_hg::Node>>,
    branch_head_revs: Vec<u32>,
    cs_contents: Vec<(slates_hg::Node, slates_vcs::ContentId, Vec<u8>, Option<u32>)>,
    mf_contents: Vec<(
      slates_hg::Node,
      slates_vcs::ContentId,
      u32,
      u64,
      Option<u32>,
    )>,
    file_contents: Vec<FileSnapRow>,
  }

  /// Captures every committed changeset, manifest, and filelog `ContentId`, `SizedEntry`, and head
  /// summary for `repo`.
  fn snapshot_committed_hg(
    state: &mut crate::state::ShardState,
    repo: slates_db::catalog::RepositoryId,
  ) -> CommittedHgSnapshot {
    crate::vcs_store::lent_state(state, |state| {
      let (content, hg) = state
        .vcs_stores
        .mercurial_ref(repo)
        .expect("committed hg store");
      let index = &hg.index;
      let rendered = index.rendered().is_some();
      let topo_heads = index.topological_head_nodes(content);
      let branch_head_revs = index.branch_heads().head_revs();
      let cs_len = index.len(content, slates_hg::index::Log::Changelog);
      let mut cs_contents = Vec::with_capacity(usize::try_from(cs_len).unwrap_or(0));
      for rev in 0..cs_len {
        let row = index.changeset(content, rev).expect("cs row");
        let sized = index
          .sized_entry(content, slates_hg::index::Log::Changelog, rev)
          .map(|entry| entry.span.len);
        cs_contents.push((row.node, row.text, row.branch.to_vec(), sized));
      }
      let mf_len = index.len(content, slates_hg::index::Log::Manifest);
      let mut mf_contents = Vec::with_capacity(usize::try_from(mf_len).unwrap_or(0));
      for rev in 0..mf_len {
        let row = index
          .revision(content, slates_hg::index::Log::Manifest, rev)
          .expect("mf row");
        let sized = index
          .sized_entry(content, slates_hg::index::Log::Manifest, rev)
          .map(|entry| entry.span.len);
        mf_contents.push((row.node, row.bytes, row.base, row.len, sized));
      }
      let file_paths: Vec<Vec<u8>> = index.file_logs(content).map(|path| path.to_vec()).collect();
      let mut file_contents = Vec::new();
      for path in &file_paths {
        let log = slates_hg::index::Log::File(path);
        let len = index.len(content, log);
        for rev in 0..len {
          let row = index.revision(content, log, rev).expect("file row");
          let sized = index
            .sized_entry(content, log, rev)
            .map(|entry| entry.span.len);
          file_contents.push((path.clone(), row.node, row.bytes, row.block, sized));
        }
      }
      CommittedHgSnapshot {
        rendered,
        topo_heads,
        branch_head_revs,
        cs_contents,
        mf_contents,
        file_contents,
      }
    })
  }

  /// Pushes `part` into a fresh Mercurial repository on a `shards`-shard stored daemon (with
  /// `BulkPool` active or temporarily cleared via [`crate::bulk_pool::TestInlineGuard`]) and
  /// returns its committed snapshot plus `(bulk_batches, bulk_slices, bulk_zstd_waves,
  /// sorted_run_rows, origin_verify)`.
  fn run_differential_push_on_daemon(
    name: &'static str,
    shards: u16,
    use_bulk_pool: bool,
    part: ChangegroupPart,
  ) -> (CommittedHgSnapshot, (u64, u64, u64, u64, u64)) {
    let daemon = verify_test_daemon(name, shards);
    let out = crate::test_store::run_on_first(
      &daemon,
      move || {
        let part = part.clone();
        async move {
          let _inline = (!use_bulk_pool).then(crate::bulk_pool::TestInlineGuard::disable);
          let owner = slates_db::catalog::Principal::Uid {
            host: slates_db::HostId(0),
            uid: 1234,
          };
          let repo = crate::test_store::created(
            &owner,
            (
              name,
              slates_ipc::protocol::VcsTool::Mercurial,
              slates_ipc::protocol::ObjectFormat::Sha1,
              "branch:default:0",
            ),
          )
          .await
          .0;
          let seg_bytes =
            crate::state::with_state(|state| state.config.copy_slice_bytes().saturating_mul(2))
              .unwrap_or(256 << 10)
              .max(256 << 10);
          let prev_seg = crate::repository::hg_run::TEST_SEGMENT_BYTES.replace(seg_bytes);
          let before = (
            read_counter(super::HG_PUSH_BULK_POOL_BATCHES),
            read_counter(super::HG_PUSH_BULK_POOL_SLICES),
            read_counter(super::HG_PUSH_BULK_POOL_ZSTD_WAVES),
            read_counter(super::HG_PUSH_SORTED_RUN_ROWS),
            read_counter(super::HG_PUSH_ORIGIN_VERIFY_ITEMS),
          );
          super::tests::pushed_changegroup(repo, part).await;
          crate::repository::hg_run::TEST_SEGMENT_BYTES.set(prev_seg);
          let after = (
            read_counter(super::HG_PUSH_BULK_POOL_BATCHES),
            read_counter(super::HG_PUSH_BULK_POOL_SLICES),
            read_counter(super::HG_PUSH_BULK_POOL_ZSTD_WAVES),
            read_counter(super::HG_PUSH_SORTED_RUN_ROWS),
            read_counter(super::HG_PUSH_ORIGIN_VERIFY_ITEMS),
          );
          let snap = crate::state::with_state(|state| snapshot_committed_hg(state, repo))
            .expect("snapshot committed hg");
          (
            snap,
            (
              after.0.saturating_sub(before.0),
              after.1.saturating_sub(before.1),
              after.2.saturating_sub(before.2),
              after.3.saturating_sub(before.3),
              after.4.saturating_sub(before.4),
            ),
          )
        }
      },
      std::time::Duration::from_secs(60),
    );
    daemon.stop();
    out
  }

  /// W12-A1b (differential byte-parity oracle: inline `workers == 0` vs `BulkPool` `workers > 1`):
  /// Do: push a 72-commit, 12-file, 3-branch, multi-snapshot changegroup end-to-end onto BOTH a
  /// 1-shard inline daemon (`workers == 0`) and a 4-shard `BulkPool` daemon (`workers > 1`).
  /// Expect: byte-identical committed `HgIndex` rows, `ContentId`s, `SizedEntry` lengths, branch
  /// heads, and topological heads; and non-vacuity on the `BulkPool` daemon
  /// (`HG_PUSH_BULK_POOL_BATCHES > 0`, `HG_PUSH_BULK_POOL_SLICES > 0`,
  /// `HG_PUSH_BULK_POOL_ZSTD_WAVES > 0`, `HG_PUSH_ORIGIN_VERIFY_ITEMS == 0`).
  #[test]
  fn w12_a1b_bulk_pool_vs_inline_differential_byte_parity_and_non_vacuity() {
    let part = multi_branch_bulk_part(72, 24 << 10);
    let (inline_snap, inline_counts) =
      run_differential_push_on_daemon("w12-a1b-inline", 1, false, part.clone());
    let (bulk_snap, bulk_counts) = run_differential_push_on_daemon("w12-a1b-bulk", 4, true, part);

    assert_eq!(
      bulk_snap, inline_snap,
      "BulkPool + SortedRunBuilder push must be byte-for-byte identical to inline push"
    );
    assert!(
      inline_counts.4 > 0,
      "non-vacuity: 1-shard inline run must verify locally"
    );
    assert_eq!(
      bulk_counts.4, 0,
      "multi-shard BulkPool run must verify 0 items on shard 0"
    );
    if crate::bulk_pool::derived_workers(crate::daemon::test_profile().facts.cpus_at_once(), 4)
      .get()
      > 0
    {
      assert!(
        bulk_counts.0 > 0 && bulk_counts.1 > 0,
        "non-vacuity: BulkPool verify batches & slices must move: {bulk_counts:?}"
      );
      assert!(
        bulk_counts.2 > 0,
        "non-vacuity: BulkPool zstd chunk waves must move: {bulk_counts:?}"
      );
    }
  }

  /// W12-A1b (cancellation safety & bounded admission with `BulkPool`):
  /// Do: on a live 4-shard daemon with parked `BulkPool` helpers, (a) enqueue a large batch onto
  /// `VerifyPool`, assert slices offload onto `BulkPool` (`bulk_in_flight > 0`), and drop
  /// `VerifyPool` mid-flight; (b) start an end-to-end `pushed_changegroup` future, poll until
  /// `HG_PUSH_BULK_POOL_SLICES` moves, and drop the future mid-batch; (c) run a follow-up full
  /// `VerifyPool` batch on the SAME daemon and shut down.
  /// Expect: zero leaked `BulkPool` slots (follow-up batch offloads cleanly and matches serial
  /// oracle bit-for-bit), zero leaked `Admission` holds on clean release, and prompt `daemon.stop()`.
  #[test]
  fn w12_a1b_bulk_pool_cancel_safety_bounded_admission_and_zero_leaks() {
    let commits = crate::daemon::test_profile()
      .facts
      .cpus_at_once()
      .saturating_mul(2)
      .max(16);
    let part = linear_part_many(commits);
    let expected = serial_oracle(&part);
    let daemon = verify_test_daemon("w12-a1b-cancel", 4);
    let (mid_bulk_in_flight, cancelled_push, followup_bulk_slices, followup_actual) =
      crate::test_store::run_on_first(
        &daemon,
        move || {
          let part = part.clone();
          async move {
            // (a) Drop VerifyPool mid-flight while BulkPool helpers are executing slices.
            let mut store = ContentStore::new(1 << 24, TEST_WINDOW).expect("cancel store");
            let mut index = HgIndex::new();
            let mut room = Admission::new(u64::MAX);
            let mut intake = Intake::begin(
              (part.version, part.payload.as_slice()),
              &mut index,
              &mut store,
              &mut room,
            )
            .expect("cancel begin");
            while !intake.in_files_stage() {
              let _ = intake
                .step(&part.payload, &mut store, &mut room)
                .expect("advance to files");
            }
            let (batch, _) = intake
              .prepare_batch_pipelined(
                &part.payload,
                &store,
                &room,
                (1 << 22, commits.max(64), commits),
              )
              .expect("cancel batch");
            let mut pool = VerifyPool::default();
            pool.ensure_workers();
            pool.quantum_slice_bytes = 1;
            pool.enqueue_batch(batch, None, None);
            let mid_bulk_in_flight = pool.bulk_in_flight;
            drop(pool);
            intake.abandon(&mut store).expect("abandon cancel intake");
            index.release(&mut store).expect("release cancel index");
            assert_eq!(
              store.used(),
              0,
              "dropping cancelled intake must leak 0 store bytes"
            );

            // (b) Drop an end-to-end push future mid-batch once BulkPool slices have dispatched.
            let owner = slates_db::catalog::Principal::Uid {
              host: slates_db::HostId(0),
              uid: 1234,
            };
            let repo = crate::test_store::created(
              &owner,
              (
                "w12-a1b-cancel-repo",
                slates_ipc::protocol::VcsTool::Mercurial,
                slates_ipc::protocol::ObjectFormat::Sha1,
                "branch:default:0",
              ),
            )
            .await
            .0;
            let slices_before = read_counter(super::HG_PUSH_BULK_POOL_SLICES);
            let cancelled_push = {
              let mut push_fut =
                core::pin::pin!(super::tests::pushed_changegroup(repo, part.clone()));
              core::future::poll_fn(|cx| match push_fut.as_mut().poll(cx) {
                core::task::Poll::Ready(()) => core::task::Poll::Ready(false),
                core::task::Poll::Pending => {
                  if read_counter(super::HG_PUSH_BULK_POOL_SLICES) > slices_before {
                    core::task::Poll::Ready(true)
                  } else {
                    core::task::Poll::Pending
                  }
                }
              })
              .await
            };
            slates_rt::futures::yield_now().await;

            // (c) Verify BulkPool slots remain healthy and leak-free on a follow-up batch.
            let before_followup = read_counter(super::HG_PUSH_BULK_POOL_SLICES);
            let (followup_actual, _, _) = run_live_steal_files_batch(part, commits).await;
            let followup_bulk_slices =
              read_counter(super::HG_PUSH_BULK_POOL_SLICES).saturating_sub(before_followup);
            (
              mid_bulk_in_flight,
              cancelled_push,
              followup_bulk_slices,
              followup_actual,
            )
          }
        },
        std::time::Duration::from_secs(45),
      );
    daemon.stop();
    if crate::bulk_pool::derived_workers(crate::daemon::test_profile().facts.cpus_at_once(), 4)
      .get()
      > 0
    {
      assert!(
        mid_bulk_in_flight > 0,
        "non-vacuity: cancelled VerifyPool must have BulkPool slices in flight before drop"
      );
      assert!(
        cancelled_push,
        "non-vacuity: end-to-end push must cancel mid-batch after dispatching BulkPool slices"
      );
      assert!(
        followup_bulk_slices > 0,
        "follow-up batch after cancellation must offload cleanly across BulkPool"
      );
    }
    assert_eq!(followup_actual.changesets, expected.changesets);
    assert_eq!(followup_actual.kept, expected.kept);
    assert_eq!(followup_actual.texts, expected.texts);
  }

  /// Builds a CG03 `ChangegroupPart` for a single multi-window (`> 256 KiB` window) file
  /// Generates `rev_count` synthetic multi-window `i18n/ja.po` bodies (`1.125–1.25 MiB` each).
  fn branch_back_ja_po_texts(rev_count: usize) -> Vec<Vec<u8>> {
    let mut texts: Vec<Vec<u8>> = Vec::with_capacity(rev_count);
    for rev in 0..rev_count {
      let size = if matches!(rev, 12 | 13 | 15 | 16..=17) {
        1280 << 10
      } else {
        1152 << 10
      };
      let mut body = Vec::with_capacity(size);
      let mut line = 0_usize;
      while body.len() < size {
        let tag = if line == rev % 32 { rev } else { 0 };
        body.extend_from_slice(
          format!("msgid \"ja_po_entry_{line:05}_rev_{tag:02}_padding_line\"\n").as_bytes(),
        );
        line += 1;
      }
      body.truncate(size);
      texts.push(body);
    }
    texts
  }

  /// replicating `i18n/ja.po`'s overlapping `based_later` branch-backs (`rev 11 -> 12 & 14`,
  /// `rev 12 -> 13 & 15`, `rev 13 -> 16`).
  fn branch_back_ja_po_part() -> ChangegroupPart {
    use slates_hg::changegroup::{Changegroup, Group, Revision, Version};
    use slates_hg::{NULL_NODE, Node, delta, node};

    let rev_count = 18_usize;
    let texts = branch_back_ja_po_texts(rev_count);
    let hex = |n: &Node| -> Vec<u8> {
      let mut out = Vec::new();
      slates_hg::pushkey::encode_hex(n, &mut out);
      out
    };
    let mut cs_node = NULL_NODE;
    let mut mf_node = NULL_NODE;
    let mut file_nodes: Vec<Node> = Vec::with_capacity(rev_count);
    let mut cs_meta = Vec::with_capacity(rev_count);
    let mut mf_meta = Vec::with_capacity(rev_count);
    let mut file_meta = Vec::with_capacity(rev_count);
    let mut datas: Vec<Vec<u8>> = Vec::with_capacity(rev_count * 3);
    for (rev, text) in texts.iter().enumerate() {
      let file_p1 = file_nodes.last().copied().unwrap_or(NULL_NODE);
      let f_node = node::compute(&file_p1, &NULL_NODE, text).expect("file node");
      let mf_text = [&b"i18n/ja.po\0"[..], &hex(&f_node), b"\n"].concat();
      let next_mf = node::compute(&mf_node, &NULL_NODE, &mf_text).expect("mf node");
      let cs_text = [
        &hex(&next_mf)[..],
        b"\ntest\n0 0\ni18n/ja.po\n\nrev ",
        rev.to_string().as_bytes(),
      ]
      .concat();
      let next_cs = node::compute(&cs_node, &NULL_NODE, &cs_text).expect("cs node");
      let mut cs_full = Vec::new();
      delta::encode_full_text(&cs_text, &mut cs_full).expect("encode cs");
      cs_meta.push((next_cs, cs_node, datas.len()));
      datas.push(cs_full);
      let mut mf_full = Vec::new();
      delta::encode_full_text(&mf_text, &mut mf_full).expect("encode mf");
      mf_meta.push((next_mf, mf_node, next_cs, datas.len()));
      datas.push(mf_full);
      let base_idx = match rev {
        0 => None,
        14 => Some(11_usize),
        15 => Some(12_usize),
        16 => Some(13_usize),
        _ => Some(rev - 1),
      };
      let mut file_delta = Vec::new();
      let base_node = match base_idx {
        None => {
          delta::encode_full_text(text, &mut file_delta).expect("encode whole");
          NULL_NODE
        }
        Some(base_rev) => {
          delta::encode_lines(&texts[base_rev], text, &mut file_delta).expect("encode delta");
          file_nodes[base_rev]
        }
      };
      file_meta.push((f_node, file_p1, base_node, next_cs, datas.len()));
      datas.push(file_delta);
      file_nodes.push(f_node);
      cs_node = next_cs;
      mf_node = next_mf;
    }
    let mut revisions = Vec::with_capacity(rev_count * 3);
    for (n, p1, data_idx) in &cs_meta {
      revisions.push(Revision {
        node: *n,
        p1: *p1,
        p2: NULL_NODE,
        base: NULL_NODE,
        link: *n,
        flags: 0,
        info: None,
        protocol_flags: 0,
        data: &datas[*data_idx],
        sidedata: None,
      });
    }
    for (n, p1, link, data_idx) in &mf_meta {
      revisions.push(Revision {
        node: *n,
        p1: *p1,
        p2: NULL_NODE,
        base: NULL_NODE,
        link: *link,
        flags: 0,
        info: None,
        protocol_flags: 0,
        data: &datas[*data_idx],
        sidedata: None,
      });
    }
    for (n, p1, base, link, data_idx) in &file_meta {
      revisions.push(Revision {
        node: *n,
        p1: *p1,
        p2: NULL_NODE,
        base: *base,
        link: *link,
        flags: 0,
        info: None,
        protocol_flags: 0,
        data: &datas[*data_idx],
        sidedata: None,
      });
    }
    let cg = Changegroup {
      version: Version::V03,
      revisions,
      changelog: 0..rev_count,
      manifests: rev_count..2 * rev_count,
      trees: Vec::new(),
      files: vec![Group {
        name: b"i18n/ja.po",
        revisions: 2 * rev_count..3 * rev_count,
      }],
    };
    let mut payload = Vec::new();
    cg.encode(&mut payload).expect("encode cg03");
    ChangegroupPart {
      version: Version::V03,
      payload,
      ..changegroup(&history_of(&[("a", "f", b"x", None, "default")]), &[0])
    }
  }

  /// W12-A1b Root Cause 1 end-to-end server regression (`i18n/ja.po` overlapping branch-back
  /// `based_later` bases across batch + `SegmentPipeline`/`segment_let_go` cuts):
  ///
  /// Do: push an 18-revision multi-window (`1.125–1.25 MiB > 256 KiB` window, `~21 MiB` total)
  /// `i18n/ja.po` changegroup with overlapping `based_later` bases (`rev 11 -> 12 & 14`,
  /// `rev 12 -> 13 & 15`, `rev 13 -> 16`) onto a live 4-shard `StoredDaemon` under real production
  /// `segment_bytes` (`2 MiB`) and `segment_resident_bytes` (`16 MiB`), so a real segment cuts
  /// between `rev 11..13` (`3.625 MiB > 2 MiB`) and their consumers `rev 14..16`.
  ///
  /// Expect: `BASE_STORE_READS == 0` (zero `Stepped::Store` readbacks and zero `TextCache` pins),
  /// non-vacuous `HG_PUSH_BULK_POOL_BATCHES > 0`, and byte-identical committed `HgIndex` vs a
  /// 1-shard inline daemon.
  #[test]
  fn w12_a1b_branch_back_based_later_file_bases_zero_store_reads() {
    let part = branch_back_ja_po_part();
    let run = |name: &'static str, shards: u16, use_bulk_pool: bool, p: ChangegroupPart| {
      let daemon = verify_test_daemon(name, shards);
      let res = crate::test_store::run_on_first(
        &daemon,
        move || {
          let p = p.clone();
          async move {
            let _inline = (!use_bulk_pool).then(crate::bulk_pool::TestInlineGuard::disable);
            let owner = slates_db::catalog::Principal::Uid {
              host: slates_db::HostId(0),
              uid: 1234,
            };
            let repo = crate::test_store::created(
              &owner,
              (
                name,
                slates_ipc::protocol::VcsTool::Mercurial,
                slates_ipc::protocol::ObjectFormat::Sha1,
                "branch:default:0",
              ),
            )
            .await
            .0;
            let before_reads = read_counter(super::BASE_STORE_READS);
            let before_bulk = read_counter(super::HG_PUSH_BULK_POOL_BATCHES);
            super::tests::pushed_changegroup(repo, p).await;
            let reads = read_counter(super::BASE_STORE_READS).saturating_sub(before_reads);
            let bulk = read_counter(super::HG_PUSH_BULK_POOL_BATCHES).saturating_sub(before_bulk);
            let snap = crate::state::with_state(|state| snapshot_committed_hg(state, repo))
              .expect("snapshot committed hg");
            (snap, reads, bulk)
          }
        },
        std::time::Duration::from_secs(60),
      );
      daemon.stop();
      res
    };
    let (inline_snap, inline_reads, _) = run("w12-a1b-japo-inline", 1, false, part.clone());
    let (bulk_snap, bulk_reads, bulk_batches) = run("w12-a1b-japo-bulk", 4, true, part);
    assert_eq!(bulk_snap.rendered, inline_snap.rendered);
    assert_eq!(bulk_snap.topo_heads, inline_snap.topo_heads);
    assert_eq!(bulk_snap.branch_head_revs, inline_snap.branch_head_revs);
    assert_eq!(bulk_snap.cs_contents, inline_snap.cs_contents);
    assert_eq!(bulk_snap.mf_contents, inline_snap.mf_contents);
    assert_eq!(
      bulk_snap.file_contents, inline_snap.file_contents,
      "branch-back multi-window push must match 1-shard inline oracle content and sized lengths byte-for-byte"
    );
    assert!(
      bulk_batches > 0,
      "non-vacuity: 4-shard push must run BulkPool batches"
    );
    assert_eq!(
      inline_reads, 0,
      "1-shard inline push must incur zero Stepped::Store base reads on branch-back based_later bases"
    );
    assert_eq!(
      bulk_reads, 0,
      "4-shard BulkPool push must incur zero Stepped::Store base reads on branch-back based_later bases"
    );
  }

  /// P1-5 & R2 P3-2 RED->GREEN: A 1-shard daemon with parked `BulkPool` helpers MUST run the exact
  /// same unified `BulkPool` code path (zero `shards.len() > 1` R8 mode switches) AND match FULL
  /// [`CommittedHgSnapshot`] (including non-vacuous `sized: Option<u32>` lengths on every
  /// changeset, manifest, and file row) 3-way across 1-shard inline, 1-shard unified `BulkPool`,
  /// and 4-shard `BulkPool`.
  #[test]
  fn p1_5_single_shard_daemon_uses_unified_bulk_pool_path() {
    let cpus = crate::daemon::test_profile().facts.cpus_at_once();
    if crate::bulk_pool::derived_workers(cpus, 1).get() == 0 {
      return;
    }
    let part = multi_branch_bulk_part(72, 24 << 10);
    let (inline_snap, _) =
      run_differential_push_on_daemon("p1-5-1shard-inline", 1, false, part.clone());
    let (one_snap, one_counts) =
      run_differential_push_on_daemon("p1-5-1shard-unified", 1, true, part.clone());
    let (four_snap, _) = run_differential_push_on_daemon("p1-5-4shard-bulk", 4, true, part);
    assert_eq!(
      one_snap, inline_snap,
      "R8 3-way parity: 1-shard unified CommittedHgSnapshot must match 1-shard inline"
    );
    assert_eq!(
      one_snap, four_snap,
      "R8 3-way parity: 1-shard unified CommittedHgSnapshot must match 4-shard"
    );
    assert!(
      one_snap.cs_contents.iter().all(|row| row.3.is_some())
        && one_snap.mf_contents.iter().all(|row| row.4.is_some())
        && one_snap.file_contents.iter().all(|row| row.4.is_some()),
      "non-vacuity: every committed cs/mf/file row must carry populated sized lengths"
    );
    assert!(
      one_counts.0 > 0 && one_counts.1 > 0 && one_counts.2 > 0,
      "1-shard daemon must use BulkPool verify batches, slices, and zstd waves (R8), got {one_counts:?}"
    );
  }

  /// P1-6 RED->GREEN: Dropping `DeferredFileBases` on push abort/cancel MUST NOT run synchronous
  /// `hg_run::let_go_landed` or mark/evict shared `holders >= 2` windows to `Kept::Away`.
  #[test]
  fn p1_6_dropping_deferred_file_bases_never_evicts_shared_windows() {
    let daemon = verify_test_daemon("p1-6-drop-deferred", 1);
    let (away_after_drop, still_held) = crate::test_store::run_on_first(
      &daemon,
      || async move {
        let owner = slates_db::catalog::Principal::Uid {
          host: slates_db::HostId(0),
          uid: 1234,
        };
        let _repo = crate::test_store::created(
          &owner,
          (
            "p1-6-drop-repo",
            slates_ipc::protocol::VcsTool::Mercurial,
            slates_ipc::protocol::ObjectFormat::Sha1,
            "branch:default:0",
          ),
        )
        .await;
        let (shared_id, win_id) = crate::state::with_state(|state| {
          let shared_bytes = vec![0x5Au8; 64 << 10];
          crate::vcs_store::within_budget(state, 1 << 20, |stores| {
            let content = stores.content_mut().expect("content");
            let id1 = content.put_object(&shared_bytes).expect("hold 1");
            let id2 = content.put_object(&shared_bytes).expect("hold 2");
            assert_eq!(id1, id2);
            let win = content.root_of(&id1);
            (id1, win)
          })
        })
        .expect("put shared");
        let entry = slates_hg::filerev::FileContents {
          path: b"shared.bin".to_vec(),
          node: [0x11; 20],
          bytes: shared_id,
          block: None,
        };
        {
          let mut active_windows = std::collections::HashSet::new();
          active_windows.insert(win_id);
          let deferred = super::DeferredFileBases {
            entries: vec![entry],
            active_windows,
            bytes: 64 << 10,
            budget: 1 << 20,
          };
          drop(deferred);
        }
        crate::state::with_state(|state| {
          let away = crate::vcs_store::lent_state(state, |state| {
            let content = state.vcs_stores.content().expect("content");
            content.is_away(&win_id)
          });
          // Clean up both test holds.
          let left = crate::vcs_store::lent_state(state, |state| {
            let content = state.vcs_stores.content_mut().expect("content");
            let _ = content.release(&shared_id);
            let _ = content.release(&shared_id);
            content.form(&shared_id).is_some()
          });
          (away, left)
        })
        .expect("check state")
      },
      std::time::Duration::from_secs(30),
    );
    daemon.stop();
    assert!(
      !away_after_drop,
      "dropping DeferredFileBases must NEVER mark/evict shared windows to Kept::Away"
    );
    assert!(!still_held, "test holds released cleanly");
  }

  /// P2-7 RED->GREEN: A multi-window bystander sharing one window with an active `based_later`
  /// base MUST NOT be deferred with `bytes = 0` bypassing `deferred.budget`; instead ONLY genuinely
  /// needed entries stay in `DeferredFileBases`, bystander non-active windows are freed immediately,
  /// and `deferred.bytes` equals the exact retained unique-window sum (`<= budget`).
  #[test]
  fn p2_7_deferred_file_bases_no_zero_byte_bystander_bypass() {
    let mut store = ContentStore::new(1 << 20, TEST_WINDOW).expect("store");
    let w1 = vec![0xA1u8; TEST_WINDOW];
    let w2 = vec![0xB2u8; TEST_WINDOW];
    let w3 = vec![0xC3u8; TEST_WINDOW];
    let active_id = store.put_object(&w1).expect("put active");
    let mut bystander_bytes = Vec::with_capacity(TEST_WINDOW * 3);
    bystander_bytes.extend_from_slice(&w1);
    bystander_bytes.extend_from_slice(&w2);
    bystander_bytes.extend_from_slice(&w3);
    let bystander_id = store.put_object(&bystander_bytes).expect("put bystander");

    // Build an Intake whose active_file_base_needed is true ONLY for `active_node` (by creating a
    // 3-rev file where rev 0 is used by rev 1 & rev 2 and advancing past rev 0).
    let rev0_text = w1.clone();
    let rev1_text = [&w1[..], b"edit1\n"].concat();
    let rev2_text = [&w1[..], b"edit2\n"].concat();
    let hex = |n: &slates_hg::Node| -> Vec<u8> {
      let mut out = Vec::new();
      slates_hg::pushkey::encode_hex(n, &mut out);
      out
    };
    let n0 = slates_hg::node::compute(&slates_hg::NULL_NODE, &slates_hg::NULL_NODE, &rev0_text)
      .expect("n0");
    let n1 = slates_hg::node::compute(&n0, &slates_hg::NULL_NODE, &rev1_text).expect("n1");
    let n2 = slates_hg::node::compute(&n1, &slates_hg::NULL_NODE, &rev2_text).expect("n2");
    let mf0_t = [&b"f\0"[..], &hex(&n0), b"\n"].concat();
    let mf1_t = [&b"f\0"[..], &hex(&n1), b"\n"].concat();
    let mf2_t = [&b"f\0"[..], &hex(&n2), b"\n"].concat();
    let m0 =
      slates_hg::node::compute(&slates_hg::NULL_NODE, &slates_hg::NULL_NODE, &mf0_t).expect("m0");
    let m1 = slates_hg::node::compute(&m0, &slates_hg::NULL_NODE, &mf1_t).expect("m1");
    let m2 = slates_hg::node::compute(&m1, &slates_hg::NULL_NODE, &mf2_t).expect("m2");
    let cs0_t = [&hex(&m0)[..], b"\ntest\n0 0\nf\n\nc0"].concat();
    let cs1_t = [&hex(&m1)[..], b"\ntest\n0 0\nf\n\nc1"].concat();
    let cs2_t = [&hex(&m2)[..], b"\ntest\n0 0\nf\n\nc2"].concat();
    let c0 =
      slates_hg::node::compute(&slates_hg::NULL_NODE, &slates_hg::NULL_NODE, &cs0_t).expect("c0");
    let c1 = slates_hg::node::compute(&c0, &slates_hg::NULL_NODE, &cs1_t).expect("c1");
    let c2 = slates_hg::node::compute(&c1, &slates_hg::NULL_NODE, &cs2_t).expect("c2");
    let enc_full = |t: &[u8]| {
      let mut d = Vec::new();
      slates_hg::delta::encode_full_text(t, &mut d).expect("full");
      d
    };
    let enc_delta = |a: &[u8], b: &[u8]| {
      let mut d = Vec::new();
      slates_hg::delta::encode_lines(a, b, &mut d).expect("delta");
      d
    };
    let datas = [
      enc_full(&cs0_t),
      enc_full(&cs1_t),
      enc_full(&cs2_t),
      enc_full(&mf0_t),
      enc_full(&mf1_t),
      enc_full(&mf2_t),
      enc_full(&rev0_text),
      enc_delta(&rev0_text, &rev1_text),
      enc_delta(&rev0_text, &rev2_text),
    ];
    let cg = slates_hg::changegroup::Changegroup {
      version: slates_hg::changegroup::Version::V03,
      revisions: vec![
        slates_hg::changegroup::Revision {
          node: c0,
          p1: slates_hg::NULL_NODE,
          p2: slates_hg::NULL_NODE,
          base: slates_hg::NULL_NODE,
          link: c0,
          flags: 0,
          info: None,
          protocol_flags: 0,
          data: &datas[0],
          sidedata: None,
        },
        slates_hg::changegroup::Revision {
          node: c1,
          p1: c0,
          p2: slates_hg::NULL_NODE,
          base: slates_hg::NULL_NODE,
          link: c1,
          flags: 0,
          info: None,
          protocol_flags: 0,
          data: &datas[1],
          sidedata: None,
        },
        slates_hg::changegroup::Revision {
          node: c2,
          p1: c1,
          p2: slates_hg::NULL_NODE,
          base: slates_hg::NULL_NODE,
          link: c2,
          flags: 0,
          info: None,
          protocol_flags: 0,
          data: &datas[2],
          sidedata: None,
        },
        slates_hg::changegroup::Revision {
          node: m0,
          p1: slates_hg::NULL_NODE,
          p2: slates_hg::NULL_NODE,
          base: slates_hg::NULL_NODE,
          link: c0,
          flags: 0,
          info: None,
          protocol_flags: 0,
          data: &datas[3],
          sidedata: None,
        },
        slates_hg::changegroup::Revision {
          node: m1,
          p1: m0,
          p2: slates_hg::NULL_NODE,
          base: slates_hg::NULL_NODE,
          link: c1,
          flags: 0,
          info: None,
          protocol_flags: 0,
          data: &datas[4],
          sidedata: None,
        },
        slates_hg::changegroup::Revision {
          node: m2,
          p1: m1,
          p2: slates_hg::NULL_NODE,
          base: slates_hg::NULL_NODE,
          link: c2,
          flags: 0,
          info: None,
          protocol_flags: 0,
          data: &datas[5],
          sidedata: None,
        },
        slates_hg::changegroup::Revision {
          node: n0,
          p1: slates_hg::NULL_NODE,
          p2: slates_hg::NULL_NODE,
          base: slates_hg::NULL_NODE,
          link: c0,
          flags: 0,
          info: None,
          protocol_flags: 0,
          data: &datas[6],
          sidedata: None,
        },
        slates_hg::changegroup::Revision {
          node: n1,
          p1: n0,
          p2: slates_hg::NULL_NODE,
          base: n0,
          link: c1,
          flags: 0,
          info: None,
          protocol_flags: 0,
          data: &datas[7],
          sidedata: None,
        },
        slates_hg::changegroup::Revision {
          node: n2,
          p1: n1,
          p2: slates_hg::NULL_NODE,
          base: n0,
          link: c2,
          flags: 0,
          info: None,
          protocol_flags: 0,
          data: &datas[8],
          sidedata: None,
        },
      ],
      changelog: 0..3,
      manifests: 3..6,
      trees: Vec::new(),
      files: vec![slates_hg::changegroup::Group {
        name: b"f",
        revisions: 6..9,
      }],
    };
    let mut payload = Vec::new();
    cg.encode(&mut payload).expect("encode");
    let mut idx = HgIndex::new();
    let mut room = Admission::new(u64::MAX);
    let mut intake = Intake::begin(
      (slates_hg::changegroup::Version::V03, payload.as_slice()),
      &mut idx,
      &mut store,
      &mut room,
    )
    .expect("begin");
    // Step until `n0` is committed and `active_file_base_needed(b"f", &n0)` becomes true.
    while !intake.active_file_base_needed(b"f", &n0) {
      let _ = intake.step(&payload, &mut store, &mut room).expect("step");
    }
    assert!(!intake.active_file_base_needed(b"f", &n1));

    let entry_active = slates_hg::filerev::FileContents {
      path: b"f".to_vec(),
      node: n0,
      bytes: active_id,
      block: None,
    };
    let entry_bystander = slates_hg::filerev::FileContents {
      path: b"f".to_vec(),
      node: n1,
      bytes: bystander_id,
      block: None,
    };
    let budget = u64::try_from(TEST_WINDOW).unwrap();
    let (next_deferred, active_windows, next_bytes, ready) = super::partition_active_base_entries(
      &store,
      Vec::new(),
      vec![entry_active, entry_bystander],
      Some(&intake),
      budget,
    );
    assert_eq!(
      next_deferred.len(),
      1,
      "only genuinely needed active base may be deferred (no 0-byte bystander bypass)"
    );
    assert_eq!(
      active_windows.len(),
      1,
      "only the active base's unique window may be protected"
    );
    assert!(active_windows.contains(&store.root_of(&active_id)));
    assert_eq!(
      ready.len(),
      1,
      "bystander sharing one window must still enter ready so its non-active windows free immediately"
    );
    assert_eq!(next_bytes, budget);
    intake.abandon(&mut store).expect("abandon");
    idx.release(&mut store).expect("release");
    let _ = store.release(&active_id);
    let _ = store.release(&bystander_id);
  }

  /// P2-7 live window-exclusion check: Do: call `hg_run::let_go_landed_slice_paced_excluding` on a
  /// 3-window bystander `[w1, w2, w3]` while `w1` is in `excluded`. Expect: `w2` and `w3` are
  /// freed immediately (`is_away == true`), while `w1` stays resident (`is_away == false`).
  #[test]
  fn p2_7_excluding_active_window_frees_bystander_non_active_windows() {
    let daemon = verify_test_daemon("p2-7-exclude-win", 1);
    let (w1_away, w2_away, w3_away, freed) = crate::test_store::run_on_first(
      &daemon,
      || async move {
        let owner = slates_db::catalog::Principal::Uid {
          host: slates_db::HostId(0),
          uid: 1234,
        };
        let _repo = crate::test_store::created(
          &owner,
          (
            "p2-7-exclude-repo",
            slates_ipc::protocol::VcsTool::Mercurial,
            slates_ipc::protocol::ObjectFormat::Sha1,
            "branch:default:0",
          ),
        )
        .await;
        crate::state::with_state(|state| {
          let window = state
            .vcs_stores
            .content()
            .map_or(256 << 10, slates_vcs::ContentStore::window);
          let w1 = vec![0xA1u8; window];
          let w2 = vec![0xB2u8; window];
          let w3 = vec![0xC3u8; window];
          let mut bystander_bytes = Vec::with_capacity(window * 3);
          bystander_bytes.extend_from_slice(&w1);
          bystander_bytes.extend_from_slice(&w2);
          bystander_bytes.extend_from_slice(&w3);
          let (bystander_id, win1, win2, win3) =
            crate::vcs_store::within_budget(state, u64::try_from(window * 8).unwrap(), |stores| {
              let content = stores.content_mut().expect("content");
              let id = content.put_object(&bystander_bytes).expect("put bystander");
              let layout = content.object_layout(&id);
              assert_eq!(layout.len(), 3, "bystander must span 3 windows");
              (
                id,
                content.root_of(&layout[0].0),
                content.root_of(&layout[1].0),
                content.root_of(&layout[2].0),
              )
            });
          let bystander_entry = slates_hg::filerev::FileContents {
            path: b"bystander.bin".to_vec(),
            node: [0x22; 20],
            bytes: bystander_id,
            block: None,
          };
          let mut excluded = std::collections::HashSet::new();
          excluded.insert(win1);
          let excluded_ref = &excluded;
          let mut costs = crate::vcs_store::TurnCosts::ZERO;
          let (freed, taken) = super::super::hg_run::let_go_landed_slice_paced_excluding(
            state,
            core::slice::from_ref(&bystander_entry),
            core::slice::from_ref(&excluded_ref),
            &mut costs,
          );
          assert_eq!(taken, 1);
          let (a1, a2, a3) = crate::vcs_store::lent_state(state, |state| {
            let content = state.vcs_stores.content().expect("content");
            (
              content.is_away(&win1),
              content.is_away(&win2),
              content.is_away(&win3),
            )
          });
          let _ = crate::vcs_store::lent_state(state, |state| {
            state
              .vcs_stores
              .content_mut()
              .expect("content")
              .release(&bystander_id)
          });
          (a1, a2, a3, freed)
        })
        .expect("state")
      },
      std::time::Duration::from_secs(30),
    );
    daemon.stop();
    assert!(!w1_away, "excluded active window w1 must stay resident");
    assert!(w2_away, "non-active bystander window w2 must be freed");
    assert!(w3_away, "non-active bystander window w3 must be freed");
    assert!(
      freed > 0,
      "non-active bystander bytes must be counted freed"
    );
  }

  /// R2 Blocker #1 [P1] RED->GREEN: Hash/alloc/unpack refusal in `prehash_segment_sections` on a
  /// healthy shard MUST map to `Some(PushOutcome::Refused(...UNLANDED...))` (never `None` / HTTP
  /// `503` / SSH `not_served`).
  #[test]
  fn r2_p1_prehash_refusal_returns_unlanded_not_503() {
    let daemon = verify_test_daemon("r2-p1-prehash", 1);
    let outcome = crate::test_store::run_on_first(
      &daemon,
      || async move {
        let owner = slates_db::catalog::Principal::Uid {
          host: slates_db::HostId(0),
          uid: 1234,
        };
        let repo = crate::test_store::created(
          &owner,
          (
            "r2-p1-repo",
            slates_ipc::protocol::VcsTool::Mercurial,
            slates_ipc::protocol::ObjectFormat::Sha1,
            "branch:default:0",
          ),
        )
        .await
        .0;
        let part = linear_part(4);
        let unbundle = slates_hg::push::Unbundle {
          parts: vec![super::tests::taken(
            0,
            slates_hg::push::Asks::Changegroup(part),
          )],
        };
        let raw = super::tests::bundled(&unbundle);
        let mut room = slates_hg::Admission::new(1 << 24);
        super::TEST_PREHASH_REFUSED.with(|flag| flag.set(true));
        let res = super::unbundle(
          repo,
          (&owner, &slates_hg::push::check::HeadsArgument::Force, &raw),
          &mut room,
        )
        .await;
        super::TEST_PREHASH_REFUSED.with(|flag| flag.set(false));
        res
      },
      std::time::Duration::from_secs(30),
    );
    daemon.stop();
    let Some(super::PushOutcome::Refused(reply)) = outcome else {
      panic!("expected Some(PushOutcome::Refused(UNLANDED)), got {outcome:?}");
    };
    let mut bytes = Vec::new();
    reply.encode(&mut bytes).expect("encode reply");
    let needle = super::UNLANDED;
    assert!(
      bytes.windows(needle.len()).any(|w| w == needle),
      "refusal payload must contain UNLANDED words, got {:?}",
      String::from_utf8_lossy(&bytes)
    );
    // Also confirm `prehash_segment_sections` returns outer `None` ONLY when off-shard (shard gone).
    let mut pool = VerifyPool::default();
    let mut fut = core::pin::pin!(super::prehash_segment_sections(
      b"rec".to_vec(),
      (Vec::new(), Vec::new()),
      Vec::new(),
      (&mut pool, 0),
    ));
    let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
    assert!(
      matches!(
        core::future::Future::poll(fut.as_mut(), &mut cx),
        core::task::Poll::Ready(None)
      ),
      "off-shard prehash_segment_sections must still return outer None"
    );
  }

  /// Helper asserting `VerifyPool::release_worker_credit` + `finish_front_local` completes batch 0
  /// when speculative `BulkPool` slices abort in `abort_order` (`[0, 1]` or `[1, 0]`).
  async fn assert_aborted_bulk_slice_order_case(abort_order: [u64; 2]) {
    let part = linear_part(4);
    let mut all = sample_changelog_batch(&part);
    let b1_work = all.split_off(2);
    let b0_work = all;
    assert_eq!((b0_work.len(), b1_work.len()), (2, 2));

    let mut pool = VerifyPool {
      initialized: true,
      bulk_slots: 2,
      bulk_in_flight: 2,
      quantum_ns: 1_000_000,
      quantum_slice_bytes: 1 << 16,
      ..VerifyPool::default()
    };
    pool.batches.push_back(QueuedBatch::new(0, 2, None, None));
    pool.batches.push_back(QueuedBatch::new(1, 2, None, None));

    let mut slices = std::collections::HashMap::new();
    slices.insert(0u64, b0_work.into_iter().enumerate().collect::<Vec<_>>());
    slices.insert(1u64, b1_work.into_iter().enumerate().collect::<Vec<_>>());

    for seq in abort_order {
      let items = slices.remove(&seq).expect("slice items");
      let done = VerifySliceDone {
        worker_idx: super::VERIFY_BULK_WORKER_IDX,
        batch_seq: seq,
        weight: 64,
        results: Vec::new(),
        aborted_items: Some(items),
      };
      pool.apply_worker_done(done);
    }

    let seqs: Vec<u64> = pool.pending_slices.iter().map(|s| s.batch_seq).collect();
    assert_eq!(
      seqs,
      vec![0, 1],
      "abort order {abort_order:?}: pending_slices must stay ordered [0, 1], got {seqs:?}"
    );
    let front_done = pool.finish_front_local().await;
    assert_eq!(
      front_done.as_ref().map(Vec::len),
      Some(2),
      "abort order {abort_order:?}: finish_front_local must complete batch 0 cleanly"
    );
    assert_eq!(pool.pending_slices.len(), 1);
    assert_eq!(pool.pending_slices.front().map(|s| s.batch_seq), Some(1));
  }

  /// R2 Blocker #2 [P2] RED->GREEN: Aborted speculative `BulkPool` slices injected in either
  /// `(seq=0, seq=1)` or `(seq=1, seq=0)` order MUST preserve monotonic `batch_seq` ordering in
  /// `pending_slices` so `finish_front_local()` always completes batch `0`.
  #[test]
  fn r2_p2_aborted_speculative_bulk_slices_preserve_batch_seq_order() {
    let daemon = verify_test_daemon("r2-p2-verify-order", 1);
    crate::test_store::run_on_first(
      &daemon,
      || async move {
        assert_aborted_bulk_slice_order_case([0, 1]).await;
        assert_aborted_bulk_slice_order_case([1, 0]).await;
      },
      std::time::Duration::from_secs(30),
    );
    daemon.stop();
  }

  /// R2 Server P3-1 RED->GREEN: Releasing an earlier segment's deferred `based_later` entry (via
  /// either `segment_let_go` or `release_deferred_file_bases`) MUST NOT evict a window retained by
  /// `TipRetain` in a later segment.
  #[test]
  fn r2_p3_1_deferred_release_never_evicts_tip_retain_shared_windows() {
    let daemon = verify_test_daemon("r2-p3-1-tip-retain", 1);
    let (away_after_seg, away_after_drain) = crate::test_store::run_on_first(
      &daemon,
      || async move {
        let owner = slates_db::catalog::Principal::Uid {
          host: slates_db::HostId(0),
          uid: 1234,
        };
        let repo = crate::test_store::created(
          &owner,
          (
            "r2-p3-1-repo",
            slates_ipc::protocol::VcsTool::Mercurial,
            slates_ipc::protocol::ObjectFormat::Sha1,
            "branch:default:0",
          ),
        )
        .await
        .0;
        let (shared_id, win_id) = crate::state::with_state(|state| {
          let bytes = vec![0x77u8; 32 << 10];
          crate::vcs_store::within_budget(state, 1 << 20, |stores| {
            let content = stores.content_mut().expect("content");
            let id = content.put_object(&bytes).expect("put shared");
            let win = content.root_of(&id);
            (id, win)
          })
        })
        .expect("put shared");
        let entry = slates_hg::filerev::FileContents {
          path: b"shared-tip.bin".to_vec(),
          node: [0x22; 20],
          bytes: shared_id,
          block: None,
        };
        let mut tip_windows = std::collections::HashSet::new();
        tip_windows.insert(win_id);
        let mut taking = super::Taking {
          intake: None,
          changegroup: None,
          room: 0,
          generation: 0,
          costs: crate::vcs_store::TurnCosts::ZERO,
          record_costs: crate::vcs_store::TurnCosts::ZERO,
          chunk_costs: crate::vcs_store::TurnCosts::ZERO,
          let_go_costs: crate::vcs_store::TurnCosts::ZERO,
          tip_retain: Some(super::TipRetain {
            nodes: std::collections::HashSet::new(),
            windows: tip_windows,
            budget: 0,
          }),
          counted: slates_hg::push::pins::Counted::default(),
          sized: Vec::new(),
        };
        let mut deferred = super::DeferredFileBases {
          entries: vec![entry.clone()],
          active_windows: std::collections::HashSet::new(),
          bytes: 32 << 10,
          budget: 1 << 20,
        };
        let mut run = super::super::hg_run::Run::new(repo);
        // (a) `segment_let_go` drains `deferred.entries` because `intake` is None (not needed).
        super::segment_let_go(&mut run, Vec::new(), 0, &mut taking, &mut deferred)
          .await
          .expect("segment_let_go");
        let away_after_seg = crate::state::with_state(|state| {
          crate::vcs_store::lent_state(state, |state| {
            state
              .vcs_stores
              .content()
              .expect("content")
              .is_away(&win_id)
          })
        })
        .expect("check away_after_seg");
        // (b) Re-populate `deferred.entries` and drain via `release_deferred_file_bases`.
        deferred.entries.push(entry);
        super::release_deferred_file_bases(
          &mut run,
          &mut deferred,
          taking.tip_retain.as_ref().map(|retain| &retain.windows),
          &mut taking.let_go_costs,
        )
        .await
        .expect("release_deferred_file_bases");
        let away_after_drain = crate::state::with_state(|state| {
          let away = crate::vcs_store::lent_state(state, |state| {
            state
              .vcs_stores
              .content()
              .expect("content")
              .is_away(&win_id)
          });
          crate::vcs_store::lent_state(state, |state| {
            let _ = state
              .vcs_stores
              .content_mut()
              .expect("content")
              .release(&shared_id);
          });
          away
        })
        .expect("check away_after_drain");
        (away_after_seg, away_after_drain)
      },
      std::time::Duration::from_secs(30),
    );
    daemon.stop();
    assert!(
      !away_after_seg,
      "segment_let_go must NOT evict window retained by TipRetain"
    );
    assert!(
      !away_after_drain,
      "release_deferred_file_bases must NOT evict window retained by TipRetain"
    );
  }
}

#[cfg(test)]
mod tip_residency_tests {
  use slates_db::catalog::{Principal, RepositoryId};
  use slates_hg::changegroup::{Changegroup, Group, Revision, Version};
  use slates_hg::index::Log;
  use slates_hg::push::ChangegroupPart;
  use slates_hg::{NULL_NODE, Node, delta, node};
  use slates_ipc::protocol::{ObjectFormat, VcsTool};

  use super::tests::{Commit, Made, changegroup, edited, history_of, pushed_changegroup};
  use super::{LOG_TEXTS_ASKED, TREE_DIFF_ENTRIES_TOUCHED, WORK_LOG_TEXTS_READ};

  /// Shape: test owner matching `hg_push::tests::owner()`.
  fn test_owner() -> Principal {
    Principal::Uid {
      host: slates_db::HostId(0),
      uid: 1234,
    }
  }

  /// Reads one named shard counter.
  fn read_counter(name: &str) -> u64 {
    crate::state::with_state(|state| state.refusals.get(name).copied().unwrap_or(0)).unwrap_or(0)
  }

  /// Builds a changegroup 03 for a single incremental commit whose manifest is encoded as a delta
  /// against `parent_manifest` (matching stock `hg push` wire traffic).
  fn delta_commit_part(commit: &Made, parent_manifest: (Node, &[u8])) -> ChangegroupPart {
    let mut cs_delta = Vec::new();
    delta::encode_full_text(&commit.text, &mut cs_delta).expect("cs delta");
    let mut mf_delta = Vec::new();
    delta::encode_lines(parent_manifest.1, &commit.manifest.2, &mut mf_delta).expect("mf delta");
    let mut file_delta = Vec::new();
    match &commit.file_base {
      Some((_, base)) => {
        delta::encode_lines(base, &commit.file.2, &mut file_delta).expect("file delta")
      }
      None => delta::encode_full_text(&commit.file.2, &mut file_delta).expect("file full"),
    }
    let (file_p1, file_base) = commit
      .file_base
      .as_ref()
      .map_or((NULL_NODE, NULL_NODE), |(base, _)| (*base, *base));
    let revisions = vec![
      Revision {
        node: commit.node,
        p1: commit.p1,
        p2: NULL_NODE,
        base: NULL_NODE,
        link: commit.node,
        flags: 0,
        info: None,
        protocol_flags: 0,
        data: &cs_delta,
        sidedata: None,
      },
      Revision {
        node: commit.manifest.0,
        p1: commit.manifest.1,
        p2: NULL_NODE,
        base: parent_manifest.0,
        link: commit.node,
        flags: 0,
        info: None,
        protocol_flags: 0,
        data: &mf_delta,
        sidedata: None,
      },
      Revision {
        node: commit.file.1,
        p1: file_p1,
        p2: NULL_NODE,
        base: file_base,
        link: commit.node,
        flags: 0,
        info: None,
        protocol_flags: 0,
        data: &file_delta,
        sidedata: None,
      },
    ];
    let group = Changegroup {
      version: Version::V03,
      revisions,
      changelog: 0..1,
      manifests: 1..2,
      trees: Vec::new(),
      files: vec![Group {
        name: commit.file.0.as_slice(),
        revisions: 2..3,
      }],
    };
    let mut payload = Vec::new();
    group.encode(&mut payload).expect("encode cg");
    ChangegroupPart {
      version: Version::V03,
      changesets: None,
      target_phase: None,
      tree_manifests: false,
      payload,
    }
  }

  /// Creates a commit that closes `branch` (`close:1` extra) on top of `parent` with an unchanged
  /// manifest.
  fn closing_commit(parent: &Made, branch: &str, desc: &str) -> Made {
    let hex_mf = crate::verbs::hex_of(&parent.manifest.0);
    let extras = format!(" branch:{branch}\0close:1");
    let text = format!("{hex_mf}\ntest\n0 0{extras}\n\n{desc}").into_bytes();
    let cs_node = node::compute(&parent.node, &NULL_NODE, &text).expect("close cs sha1");
    Made {
      node: cs_node,
      p1: parent.node,
      text,
      manifest: (
        parent.manifest.0,
        parent.manifest.0,
        parent.manifest.2.clone(),
      ),
      file: parent.file.clone(),
      file_base: None,
    }
  }

  /// Builds a changegroup 03 for a branch-closing changeset carrying only the changelog revision
  /// (manifest unchanged).
  fn close_only_part(commit: &Made) -> ChangegroupPart {
    let mut cs_delta = Vec::new();
    delta::encode_full_text(&commit.text, &mut cs_delta).expect("close cs delta");
    let group = Changegroup {
      version: Version::V03,
      revisions: vec![Revision {
        node: commit.node,
        p1: commit.p1,
        p2: NULL_NODE,
        base: NULL_NODE,
        link: commit.node,
        flags: 0,
        info: None,
        protocol_flags: 0,
        data: &cs_delta,
        sidedata: None,
      }],
      changelog: 0..1,
      manifests: 1..1,
      trees: Vec::new(),
      files: Vec::new(),
    };
    let mut payload = Vec::new();
    group.encode(&mut payload).expect("encode close cg");
    ChangegroupPart {
      version: Version::V03,
      changesets: None,
      target_phase: None,
      tree_manifests: false,
      payload,
    }
  }

  /// Creates a Mercurial repository on the current stored shard.
  async fn create_hg_repo(name: &str) -> RepositoryId {
    crate::test_store::created(
      &test_owner(),
      (
        name,
        VcsTool::Mercurial,
        ObjectFormat::Sha1,
        "branch:default:0",
      ),
    )
    .await
    .0
  }

  /// Collects the window `ContentId`s of `repo`'s current tip manifest object.
  fn tip_manifest_windows(repo: RepositoryId, mf_node: &Node) -> Vec<slates_vcs::ContentId> {
    crate::state::with_state(|state| {
      crate::vcs_store::lent_state(state, |state| {
        let (content, store) = state.vcs_stores.mercurial_ref(repo)?;
        let rev = store.index.rev(content, Log::Manifest, mf_node)?;
        let row = store.index.revision(content, Log::Manifest, rev)?;
        Some(
          content
            .object_layout(&row.bytes)
            .into_iter()
            .map(|(window, _)| window)
            .collect(),
        )
      })
    })
    .flatten()
    .unwrap_or_default()
  }

  /// Returns `(used_bytes, away_count, pinned_by_homes)` for `windows` on the current shard.
  fn inspect_windows(windows: &[slates_vcs::ContentId]) -> (u64, usize, usize) {
    crate::state::with_state(|state| {
      crate::vcs_store::lent_state(state, |state| {
        let content = state.vcs_stores.content()?;
        let away = windows.iter().filter(|w| content.is_away(w)).count();
        let homes = windows
          .iter()
          .filter(|w| crate::vcs_store::landed_pin(w) == Some("homes"))
          .count();
        Some((content.used(), away, homes))
      })
    })
    .flatten()
    .unwrap_or((0, windows.len(), 0))
  }

  /// Builds a 40-commit linear history with distinct nested file paths so bulk push cuts multiple
  /// segments and produces a 40-line manifest.
  fn bulk_history_40() -> Vec<Made> {
    let paths: Vec<&'static str> = (0..40)
      .map(|idx| -> &'static str {
        Box::leak(format!("pkg/mod{}/file{idx:02}.txt", idx / 10).into_boxed_str())
      })
      .collect();
    let payload: &'static [u8] = Box::leak(vec![b'x'; 1024].into_boxed_slice());
    let commits: Vec<Commit> = (0..40)
      .map(|idx| ("bulk", paths[idx], payload, idx.checked_sub(1), "default"))
      .collect();
    history_of(&commits)
  }

  /// W12-A1a red-first test #1: bulk push forcing multi-segment landings + `let_go_committed`,
  /// followed by a 1-file incremental push on tip.
  /// Expect: `log_texts_asked == 0`, `WORK_LOG_TEXTS_READ == 0`, `TREE_DIFF_ENTRIES_TOUCHED <= 2`.
  #[test]
  fn hg_push_inc_zero_store_readback_after_bulk_push() {
    crate::test_store::run_on_stored_shard(|| async move {
      let repo = create_hg_repo("w12-a1a-inc-zero-readback").await;
      // Force multiple segment landings and release_older_manifests during bulk push.
      super::super::hg_run::TEST_SEGMENT_BYTES.with(|cell| cell.set(16 * 1024));
      let mut made = bulk_history_40();
      let bulk_indices: Vec<usize> = (0..made.len()).collect();
      let bulk_part = changegroup(&made, &bulk_indices);
      pushed_changegroup(repo, bulk_part).await;
      let segments_landed = read_counter(super::super::hg_run::SEGMENTS_LANDED);
      assert!(
        segments_landed >= 2,
        "non-vacuity: bulk push must cut >= 2 segments (got {segments_landed})"
      );

      let parent_idx = made.len() - 1;
      let parent_mf_node = made[parent_idx].manifest.0;
      let parent_mf_bytes = made[parent_idx].manifest.2.clone();
      let inc = edited(
        &made,
        parent_idx,
        ("pkg/mod0/file00.txt", b"edited-payload\n", &[b'x'; 1024]),
        "inc-1-file",
      );
      let inc_part = delta_commit_part(&inc, (parent_mf_node, &parent_mf_bytes));
      made.push(inc);

      let log_asked_before = read_counter(LOG_TEXTS_ASKED);
      let work_log_before = read_counter(WORK_LOG_TEXTS_READ);
      let diff_touched_before = read_counter(TREE_DIFF_ENTRIES_TOUCHED);
      pushed_changegroup(repo, inc_part).await;
      super::super::hg_run::TEST_SEGMENT_BYTES.with(|cell| cell.set(0));

      let log_asked = read_counter(LOG_TEXTS_ASKED).saturating_sub(log_asked_before);
      let work_log_reads = read_counter(WORK_LOG_TEXTS_READ).saturating_sub(work_log_before);
      let diff_touched =
        read_counter(TREE_DIFF_ENTRIES_TOUCHED).saturating_sub(diff_touched_before);
      assert_eq!(
        log_asked, 0,
        "incremental push on active tip must incur zero intake log_texts_asked"
      );
      assert_eq!(
        work_log_reads, 0,
        "incremental push on active tip must incur zero begun_work store reads"
      );
      assert!(
        diff_touched <= 2,
        "O(Delta) manifest diff must touch <= 2 entries on 1-file edit (got {diff_touched})"
      );
    });
  }

  /// W12-A1a red-first test #2: 50 consecutive pushes + manifest delta-chain rollover + branch
  /// close + second repo sharing identical manifest windows + deleting repo A.
  /// Expect: `ContentStore::used()` strictly bounded, closed branch evicted, zero leaked
  /// `by: "homes"` pins, and deleting repo A does NOT evict repo B's shared protected window.
  #[test]
  fn tip_chain_residency_bounded_and_cross_repo_safe() {
    crate::test_store::run_on_stored_shard(|| async move {
      let repo_a = create_hg_repo("w12-a1a-repo-a").await;
      let repo_b = create_hg_repo("w12-a1a-repo-b").await;
      let base_commits: [Commit; 2] = [
        ("c0", "shared/a.txt", b"initial-a\n", None, "default"),
        ("c1", "shared/b.txt", b"initial-b\n", Some(0), "default"),
      ];
      let mut made = history_of(&base_commits);
      let init_part = changegroup(&made, &[0, 1]);
      pushed_changegroup(repo_a, init_part.clone()).await;
      pushed_changegroup(repo_b, init_part).await;

      // Verify shared tip manifest window is resident in both repos before deleting repo A.
      let shared_mf = made[1].manifest.0;
      let shared_windows = tip_manifest_windows(repo_b, &shared_mf);
      assert!(!shared_windows.is_empty(), "non-vacuity: shared tip window");
      let (_, away_before, homes_before) = inspect_windows(&shared_windows);
      assert_eq!(
        away_before, 0,
        "shared tip manifest window must stay resident"
      );
      assert_eq!(
        homes_before, 0,
        "protected windows must never leak by: homes"
      );

      // Push 50 consecutive incremental edits on repo A to force manifest delta-chain rollovers.
      let rolled_root_windows = tip_manifest_windows(repo_a, &made[0].manifest.0);
      assert!(
        !rolled_root_windows.is_empty(),
        "non-vacuity: rev 0 manifest window"
      );
      let mut prev_bytes = b"initial-a\n".to_vec();
      for step in 0_u32..50 {
        let parent_idx = made.len() - 1;
        let parent_mf = (
          made[parent_idx].manifest.0,
          made[parent_idx].manifest.2.clone(),
        );
        let next_bytes = format!("payload-step-{step:03}-padding-to-grow-chain\n").into_bytes();
        let next = edited(
          &made,
          parent_idx,
          ("shared/a.txt", &next_bytes, &prev_bytes),
          "rollover-step",
        );
        let part = delta_commit_part(&next, (parent_mf.0, &parent_mf.1));
        pushed_changegroup(repo_a, part).await;
        prev_bytes = next_bytes;
        made.push(next);
      }
      // Verify manifest delta-chain actually rolled over and evicted superseded chain root windows.
      let rolled_root_still_on_b = tip_manifest_windows(repo_b, &made[0].manifest.0);
      assert!(
        !rolled_root_still_on_b.is_empty(),
        "non-vacuity: rev 0 exists on repo B"
      );
      let mid_windows = tip_manifest_windows(repo_a, &made[10].manifest.0);
      assert!(
        !mid_windows.is_empty() && inspect_windows(&mid_windows).1 == mid_windows.len(),
        "non-vacuity: superseded delta-chain manifests after rollover must be evicted"
      );

      // Open a feature branch on repo A, then close it and verify its changeset window is evicted.
      let feat_commits: [Commit; 3] = [
        ("c0", "shared/a.txt", b"initial-a\n", None, "default"),
        ("c1", "shared/b.txt", b"initial-b\n", Some(0), "default"),
        ("feat", "feat/x.txt", b"feature\n", Some(1), "feat"),
      ];
      let feat_hist = history_of(&feat_commits);
      let feat_part = changegroup(&feat_hist, &[2]);
      pushed_changegroup(repo_a, feat_part).await;
      let feat_mf_windows = tip_manifest_windows(repo_a, &feat_hist[2].manifest.0);
      assert_eq!(
        inspect_windows(&feat_mf_windows).1,
        0,
        "open feature branch tip manifest must be resident"
      );
      let close_cs = closing_commit(&feat_hist[2], "feat", "close-feat");
      pushed_changegroup(repo_a, close_only_part(&close_cs)).await;
      assert_eq!(
        inspect_windows(&feat_mf_windows).1,
        feat_mf_windows.len(),
        "closing a branch must evict its tip manifest windows"
      );

      // Verify ContentStore used bytes remain bounded by derived segment_resident_bytes + index rows.
      let (used_after_50, cap) = crate::state::with_state(|state| {
        let cap = super::super::hg_run::segment_resident_bytes(state);
        let used = state
          .vcs_stores
          .content()
          .map_or(0, slates_vcs::ContentStore::used);
        (used, cap)
      })
      .expect("shard state");
      assert!(
        used_after_50 < cap,
        "50 pushes + chain rollover must keep ContentStore::used() ({used_after_50}) bounded (< {cap})"
      );
      assert_eq!(
        read_counter(super::super::hg_run::TEXTS_PINNED),
        0,
        "zero leaked by: homes pins across 50 pushes"
      );

      // Destroy repo A: `vcs_store::free` immediately removes repo A from `TIP_RESIDENCY`
      // without needing any third-repo push, while repo B's shared window stays resident (refcount > 0).
      crate::state::with_state(|state| {
        let _ = crate::repository::destroy_repository(state, &test_owner(), "w12-a1a-repo-a");
      })
      .expect("destroy repo A");
      assert!(
        !super::super::hg_run::tip_residency_holds_repo(repo_a),
        "destroy_repository must immediately remove repo A from TIP_RESIDENCY"
      );
      slates_rt::futures::yield_now().await;

      let (_, away_after_delete, homes_after_delete) = inspect_windows(&shared_windows);
      assert_eq!(
        away_after_delete, 0,
        "deleting repo A must NOT evict repo B's shared protected window"
      );
      assert_eq!(
        homes_after_delete, 0,
        "shared protected window must have zero homes pins"
      );
    });
  }

  /// W12-A1a R1 P1 test: `destroy_repository(repo_a)` immediately removes `repo_a` from
  /// `TIP_RESIDENCY` via `vcs_store::free` and cooperatively evicts refcount-0 windows (even
  /// windows still referenced as non-tip history in another live repo) WITHOUT needing a third
  /// repository push.
  #[test]
  fn destroy_repository_immediately_evicts_refcount_zero_windows_without_push() {
    crate::test_store::run_on_stored_shard(|| async move {
      let repo_holder = create_hg_repo("w12-a1a-holder").await;
      let repo_victim = create_hg_repo("w12-a1a-victim").await;
      let base_commits: [Commit; 2] = [
        ("c0", "shared/a.txt", b"initial-a\n", None, "default"),
        ("c1", "shared/b.txt", b"initial-b\n", Some(0), "default"),
      ];
      let mut made = history_of(&base_commits);
      let init_part = changegroup(&made, &[0, 1]);
      pushed_changegroup(repo_holder, init_part.clone()).await;

      // Roll over `repo_holder`'s manifest chain so `made[1]` is non-tip in `repo_holder`.
      let mut prev_bytes = b"initial-a\n".to_vec();
      for step in 0_u32..50 {
        let parent_idx = made.len() - 1;
        let parent_mf = (
          made[parent_idx].manifest.0,
          made[parent_idx].manifest.2.clone(),
        );
        let next_bytes = format!("holder-rollover-{step:03}-padding\n").into_bytes();
        let next = edited(
          &made,
          parent_idx,
          ("shared/a.txt", &next_bytes, &prev_bytes),
          "holder-step",
        );
        let part = delta_commit_part(&next, (parent_mf.0, &parent_mf.1));
        pushed_changegroup(repo_holder, part).await;
        prev_bytes = next_bytes;
        made.push(next);
      }
      let target_mf = made[1].manifest.0;
      let target_windows = tip_manifest_windows(repo_holder, &target_mf);
      assert!(
        !target_windows.is_empty(),
        "non-vacuity: target window exists"
      );
      assert_eq!(
        inspect_windows(&target_windows).1,
        target_windows.len(),
        "non-vacuity: target window evicted from repo_holder before repo_victim pushes"
      );

      // Push `[c0, c1]` to `repo_victim`: brings `target_windows` back resident with refcount 1.
      pushed_changegroup(repo_victim, init_part).await;
      assert_eq!(
        inspect_windows(&target_windows).1,
        0,
        "repo_victim tip must keep target_windows resident"
      );
      assert!(super::super::hg_run::tip_residency_holds_repo(repo_victim));

      // Destroy `repo_victim`: must immediately clear `TIP_RESIDENCY` and cooperatively evict
      // `target_windows` (still held in `repo_holder`'s HgIndex!) without any third push.
      crate::state::with_state(|state| {
        let _ = crate::repository::destroy_repository(state, &test_owner(), "w12-a1a-victim");
      })
      .expect("destroy repo_victim");
      assert!(
        !super::super::hg_run::tip_residency_holds_repo(repo_victim),
        "vcs_store::free must immediately remove repo_victim from TIP_RESIDENCY"
      );
      for _ in 0..64 {
        if inspect_windows(&target_windows).1 == target_windows.len() {
          break;
        }
        slates_rt::futures::yield_now().await;
      }
      assert_eq!(
        inspect_windows(&target_windows).1,
        target_windows.len(),
        "refcount-0 window must be cooperatively evicted by vcs_store::free without any new push"
      );
    });
  }

  /// W12-A1a R1 P1 test: hosting `K` repositories on one shard stays strictly `<= shard_cap` via
  /// cross-repository LRU eviction of the coldest repositories.
  #[test]
  fn tip_residency_shard_wide_lru_bounds_k_repos() {
    crate::test_store::run_on_stored_shard(|| async move {
      let shard_cap: u64 = 16 * 1024;
      super::super::hg_run::TEST_SEGMENT_BYTES.with(|cell| cell.set(shard_cap));
      let mut repos = Vec::new();
      let mut tip_windows = Vec::new();
      for repo_idx in 0_usize..8 {
        let name = format!("w12-a1a-lru-{repo_idx}");
        let repo = create_hg_repo(&name).await;
        // ~45 distinct files per repo -> ~3.2 KiB manifest + changelog (> 16 KiB across 8 repos).
        let paths: Vec<&'static str> = (0..45)
          .map(|file_idx| -> &'static str {
            Box::leak(
              format!("r{repo_idx}/dir{}/file_{file_idx:02}.txt", file_idx / 10).into_boxed_str(),
            )
          })
          .collect();
        let commits: Vec<Commit> = (0..45)
          .map(|file_idx| {
            (
              "lru",
              paths[file_idx],
              b"v\n".as_slice(),
              file_idx.checked_sub(1),
              "default",
            )
          })
          .collect();
        let made = history_of(&commits);
        let all: Vec<usize> = (0..made.len()).collect();
        pushed_changegroup(repo, changegroup(&made, &all)).await;
        let (_, total_bytes, _) = super::super::hg_run::tip_residency_stats();
        assert!(
          total_bytes <= shard_cap,
          "shard-wide TIP_RESIDENCY bytes ({total_bytes}) must stay <= cap ({shard_cap}) after repo {repo_idx}"
        );
        tip_windows.push(tip_manifest_windows(repo, &made[made.len() - 1].manifest.0));
        repos.push(repo);
      }
      super::super::hg_run::TEST_SEGMENT_BYTES.with(|cell| cell.set(0));

      let (tracked_repos, total_bytes, _) = super::super::hg_run::tip_residency_stats();
      assert!(
        total_bytes <= shard_cap && tracked_repos < repos.len(),
        "non-vacuity: LRU must evict cold repos (tracked={tracked_repos}/{}, bytes={total_bytes}/{shard_cap})",
        repos.len()
      );
      assert!(
        !super::super::hg_run::tip_residency_holds_repo(repos[0]),
        "coldest repo 0 must have been evicted by shard-wide LRU"
      );
      assert_eq!(
        inspect_windows(&tip_windows[0]).1,
        tip_windows[0].len(),
        "LRU-evicted repo 0's tip manifest windows must be evicted from ContentStore"
      );
      let newest = repos.len() - 1;
      assert!(
        super::super::hg_run::tip_residency_holds_repo(repos[newest]),
        "hottest repo must remain protected in TIP_RESIDENCY"
      );
      assert_eq!(
        inspect_windows(&tip_windows[newest]).1,
        0,
        "hottest repo's tip manifest windows must stay resident"
      );
      assert!(
        read_counter(super::super::hg_run::TIP_RESIDENCY_LRU_EVICTIONS) > 0,
        "non-vacuity: shard LRU eviction counter must move"
      );
      assert!(
        read_counter(super::super::hg_run::TIP_RESIDENCY_EVICT_QUEUED_MOST) > 0,
        "non-vacuity: peak queued tip eviction counter must move"
      );
      assert!(
        read_counter(super::super::hg_run::TIP_RESIDENCY_BYTES) > 0,
        "non-vacuity: peak protected tip residency bytes counter must move"
      );
    });
  }

  /// W12-A1a R1 P1 test: multi-branch bulk push preserves BOTH Branch A's and Branch B's tip
  /// manifest delta chains across `select_older_manifests` and `let_go_committed` while keeping
  /// total retained bytes strictly `<= keep_budget`.
  #[test]
  fn multi_branch_push_preserves_both_tip_chains_within_budget() {
    crate::test_store::run_on_stored_shard(|| async move {
      let repo = create_hg_repo("w12-a1a-multi-branch").await;
      let keep_budget: u64 = 32 * 1024;
      super::super::hg_run::TEST_SEGMENT_BYTES.with(|cell| cell.set(keep_budget));
      let payload: &'static [u8] = Box::leak(vec![b'm'; 1024].into_boxed_slice());
      let mut commits: Vec<Commit> = vec![("root", "root.txt", payload, None, "default")];
      let mut branch_a_tip = 0_usize;
      for idx in 0..20 {
        let path: &'static str = Box::leak(format!("branch_a/f{idx:02}.txt").into_boxed_str());
        commits.push(("a", path, payload, Some(branch_a_tip), "default"));
        branch_a_tip = commits.len() - 1;
      }
      let mut branch_b_tip = 0_usize;
      for idx in 0..20 {
        let path: &'static str = Box::leak(format!("branch_b/f{idx:02}.txt").into_boxed_str());
        commits.push(("b", path, payload, Some(branch_b_tip), "branch-b"));
        branch_b_tip = commits.len() - 1;
      }
      let made = history_of(&commits);
      let all: Vec<usize> = (0..made.len()).collect();
      pushed_changegroup(repo, changegroup(&made, &all)).await;
      assert!(
        read_counter(super::super::hg_run::SEGMENTS_LANDED) >= 2,
        "non-vacuity: multi-branch push must cut >= 2 segments"
      );

      let (_, total_bytes, _) = super::super::hg_run::tip_residency_stats();
      assert!(
        total_bytes <= keep_budget,
        "multi-branch retained bytes ({total_bytes}) must stay <= keep_budget ({keep_budget})"
      );
      let a_windows = tip_manifest_windows(repo, &made[branch_a_tip].manifest.0);
      let b_windows = tip_manifest_windows(repo, &made[branch_b_tip].manifest.0);
      assert!(!a_windows.is_empty() && !b_windows.is_empty());
      assert_eq!(
        inspect_windows(&a_windows).1,
        0,
        "Branch A tip manifest must NOT be evicted by Branch B"
      );
      assert_eq!(
        inspect_windows(&b_windows).1,
        0,
        "Branch B tip manifest must remain resident"
      );

      // Push an incremental 1-file edit onto Branch A and verify zero store readbacks!
      let inc_a = edited(
        &made,
        branch_a_tip,
        ("branch_a/f00.txt", b"branch-a-edited\n", payload),
        "inc-branch-a",
      );
      let inc_part = delta_commit_part(
        &inc_a,
        (
          made[branch_a_tip].manifest.0,
          &made[branch_a_tip].manifest.2,
        ),
      );
      let log_before = read_counter(LOG_TEXTS_ASKED);
      let work_before = read_counter(WORK_LOG_TEXTS_READ);
      pushed_changegroup(repo, inc_part).await;
      super::super::hg_run::TEST_SEGMENT_BYTES.with(|cell| cell.set(0));
      assert_eq!(
        read_counter(LOG_TEXTS_ASKED).saturating_sub(log_before),
        0,
        "incremental push on Branch A must incur zero intake log_texts_asked"
      );
      assert_eq!(
        read_counter(WORK_LOG_TEXTS_READ).saturating_sub(work_before),
        0,
        "incremental push on Branch A must incur zero begun_work log reads"
      );
    });
  }

  /// W12-A1a R2 P1 Blocker #1 red-first test: dropping `let_go_committed` right at its first
  /// `yield_now().await` after `refresh_tip_residency` LRU-evicts repo A must NOT permanently leak
  /// repo A's evicted tip windows in `ContentStore`.
  #[test]
  fn let_go_committed_cancellation_does_not_leak_evicted_tip_windows() {
    crate::test_store::run_on_stored_shard(|| async move {
      let shard_cap: u64 = 10 * 1024;
      super::super::hg_run::TEST_SEGMENT_BYTES.with(|cell| cell.set(shard_cap));
      let repo_a = create_hg_repo("w12-a1a-cancel-repo-a").await;
      let repo_b = create_hg_repo("w12-a1a-cancel-repo-b").await;

      // Build ~7 KiB manifest per repo (90 files * ~72B/line) so repo A + repo B > 10 KiB cap,
      // forcing repo B's `refresh_tip_residency` to LRU-evict repo A.
      let make_history = |prefix: &'static str| -> Vec<Made> {
        let paths: Vec<&'static str> = (0..90)
          .map(|idx| -> &'static str {
            Box::leak(format!("{prefix}/pkg{}/file_name_{idx:03}.txt", idx / 10).into_boxed_str())
          })
          .collect();
        let commits: Vec<Commit> = (0..90)
          .map(|idx| {
            (
              prefix,
              paths[idx],
              b"v\n".as_slice(),
              idx.checked_sub(1),
              "default",
            )
          })
          .collect();
        history_of(&commits)
      };

      let made_a = make_history("ra");
      let all_a: Vec<usize> = (0..made_a.len()).collect();
      pushed_changegroup(repo_a, changegroup(&made_a, &all_a)).await;
      let repo_a_windows = tip_manifest_windows(repo_a, &made_a[made_a.len() - 1].manifest.0);
      assert!(
        !repo_a_windows.is_empty(),
        "non-vacuity: repo A tip windows"
      );
      assert!(
        super::super::hg_run::tip_residency_holds_repo(repo_a),
        "non-vacuity: repo A tracked in TipResidency"
      );
      assert_eq!(
        inspect_windows(&repo_a_windows).1,
        0,
        "non-vacuity: repo A tip windows resident before repo B push"
      );

      // Push repo B and drop its future the exact poll `refresh_tip_residency` evicts repo A
      // (while `let_go_committed` is parked at its first `yield_now().await`).
      let made_b = make_history("rb");
      let all_b: Vec<usize> = (0..made_b.len()).collect();
      let part_b = changegroup(&made_b, &all_b);
      let cancelled_mid_let_go = {
        let mut push_fut = std::pin::pin!(pushed_changegroup(repo_b, part_b));
        core::future::poll_fn(|cx| match push_fut.as_mut().poll(cx) {
          core::task::Poll::Ready(()) => core::task::Poll::Ready(false),
          core::task::Poll::Pending => {
            if !super::super::hg_run::tip_residency_holds_repo(repo_a) {
              core::task::Poll::Ready(true)
            } else {
              core::task::Poll::Pending
            }
          }
        })
        .await
      };
      assert!(
        cancelled_mid_let_go,
        "non-vacuity: push future must be dropped mid-let_go_committed after LRU eviction"
      );

      // Pump the shard so the detached cooperative drainer finishes all queued tip evictions.
      for _ in 0..128 {
        if inspect_windows(&repo_a_windows).1 == repo_a_windows.len() {
          break;
        }
        slates_rt::futures::yield_now().await;
      }
      super::super::hg_run::TEST_SEGMENT_BYTES.with(|cell| cell.set(0));
      assert_eq!(
        inspect_windows(&repo_a_windows).1,
        repo_a_windows.len(),
        "cancelling let_go_committed mid-drain must NOT permanently leak LRU-evicted repo A windows"
      );
    });
  }

  /// W12-A1a R2 P3 #1 test: `select_trailing_manifest_windows` strictly enforces `keep_budget`
  /// (never bypassing for an oversized trailing entry), stops on overflow (`break`), and counts
  /// shared windows once.
  #[test]
  fn select_trailing_manifest_windows_enforces_strict_budget_and_unique_windows() {
    crate::test_store::run_on_stored_shard(|| async move {
      let _repo = create_hg_repo("w12-a1a-trailing-budget").await;
      let (w_old, w_mid, w_tip) = crate::state::with_state(|state| {
        crate::vcs_store::within_budget(state, 1 << 20, |stores| {
          let content = stores.content_mut().expect("content");
          let w_old = content.put_object(&[b'a'; 600]).expect("old");
          let w_mid = content.put_object(&[b'b'; 800]).expect("mid");
          let w_tip = content.put_object(&[b'c'; 1000]).expect("tip");
          (w_old, w_mid, w_tip)
        })
      })
      .expect("put manifests");
      let entry = |node_byte: u8, bytes: slates_vcs::ContentId| slates_hg::filerev::FileContents {
        path: slates_hg::push::intake::MANIFEST_PATH.to_vec(),
        node: [node_byte; 20],
        bytes,
        block: None,
      };
      // Contents: old (600B), mid (800B), dup-tip (shares w_tip, 0 new bytes), tip (1000B).
      let contents = vec![
        entry(1, w_old),
        entry(2, w_mid),
        entry(3, w_tip),
        entry(4, w_tip),
      ];
      crate::state::with_state(|state| {
        crate::vcs_store::lent_state(state, |state| {
          let content = state.vcs_stores.content().expect("content");
          // Budget < tip (500B < 1000B): strict cap retains nothing (no retained_bytes == 0 bypass!).
          let too_small = super::select_trailing_manifest_windows(content, &contents, 500);
          assert!(
            too_small.is_empty(),
            "oversized trailing manifest must not bypass keep_budget"
          );
          // Budget = 1000B: retains tip + dup-tip (0 additional unique bytes), breaks at mid (800B)
          // without skipping past mid to grab old (600B).
          let exact_tip = super::select_trailing_manifest_windows(content, &contents, 1000);
          assert_eq!(exact_tip.len(), 1);
          assert!(exact_tip.contains(&w_tip));
          assert!(!exact_tip.contains(&w_mid));
          assert!(!exact_tip.contains(&w_old));
          // Budget = 1800B: retains tip (1000B) + dup-tip (+0B) + mid (+800B) = 1800B, breaks at old.
          let tip_and_mid = super::select_trailing_manifest_windows(content, &contents, 1800);
          assert_eq!(tip_and_mid.len(), 2);
          assert!(tip_and_mid.contains(&w_tip));
          assert!(tip_and_mid.contains(&w_mid));
          assert!(!tip_and_mid.contains(&w_old));
        });
      })
      .expect("verify trailing budget");
    });
  }
}

#[cfg(test)]
mod segment_landing_tests {
  use slates_anchor::AnchorSegment;
  use slates_db::catalog::{Principal, RepositoryId};
  use slates_hg::import::record::{self, HomedRun, SegmentEntry};
  use slates_hg::index::Log;
  use slates_ipc::protocol::{ObjectFormat, VcsTool};
  use slates_store::owner::{MadeTexts, StoreHandle};
  use slates_store::store::PIECE_BYTES;

  use super::super::hg_run;
  use super::tests::{Commit, Made, changegroup, history_of, pushed_changegroup};
  use super::{InFlightSegment, LandingPipe};
  use crate::repository::svn_commit::tests::on;
  use crate::test_store::run_on_first;

  /// Shape: how long one daemon's part of a test may run: far past a debug build's, so only one that never ends
  /// reaches it.
  const PATIENCE: std::time::Duration = std::time::Duration::from_secs(120);

  fn owner() -> Principal {
    Principal::Uid {
      host: slates_db::HostId(0),
      uid: 1234,
    }
  }

  async fn created(name: &'static str) -> RepositoryId {
    let asked = (
      name,
      VcsTool::Mercurial,
      ObjectFormat::Sha1,
      "branch:default:0",
    );
    crate::test_store::created(&owner(), asked).await.0
  }

  fn counted(name: &str) -> u64 {
    on(|state| state.refusals.get(name).copied().unwrap_or(0))
  }

  fn disk() -> StoreHandle {
    on(|state| state.vcs_disk.clone()).expect("a stored daemon")
  }

  fn changesets_held(repository: RepositoryId) -> u32 {
    on(|state| {
      state
        .vcs_stores
        .mercurial_ref(repository)
        .map_or(0, |(content, store)| {
          store.index.len(content, Log::Changelog)
        })
    })
  }

  /// The runs `repository`'s records name, oldest first.
  fn runs_named(repository: RepositoryId) -> Vec<HomedRun> {
    on(|state| {
      let records = state.db.partition().repositories();
      (0..)
        .map_while(|index| records.object_record(repository, index))
        .filter_map(record::homed_run_of)
        .collect()
    })
  }

  /// The segments `run` names, its list read back from `disk` by identity.
  async fn segments_of(disk: &StoreHandle, run: &HomedRun) -> Vec<SegmentEntry> {
    let list = crate::vcs_store::keyed_bytes(disk, run.list, run.len)
      .await
      .expect("the run's list by its identity");
    record::segment_list_of(&list).expect("a segment list")
  }

  /// A linear history of `count` changesets, each adding one file of `body(at)`.
  fn linear(count: usize, body: impl Fn(usize) -> Vec<u8>) -> Vec<Made> {
    let commits: Vec<Commit> = (0..count)
      .map(|at| {
        let name: &'static str = Box::leak(format!("file-{at:03}.bin").into_boxed_str());
        let bytes: &'static [u8] = Box::leak(body(at).into_boxed_slice());
        (name, name, bytes, at.checked_sub(1), "default")
      })
      .collect();
    history_of(&commits)
  }

  /// `len` bytes zstd cannot shorten, the same for the same `seed`.
  fn incompressible(seed: usize, len: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; len];
    blake3::Hasher::new()
      .update(&seed.to_le_bytes())
      .finalize_xof()
      .fill(&mut bytes);
    bytes
  }

  /// A node whose anchor segment and changeset store outlive its daemons.
  struct Node {
    profile: slates_machine::MachineProfile,
    config: crate::DaemonConfig,
    segment: AnchorSegment,
    rendezvous: slates_ipc::HeldRendezvous,
    _store: crate::test_store::TestStore,
  }

  impl Node {
    fn new(name: &str) -> Node {
      let profile = crate::daemon::test_profile();
      let instance = format!("{name}-{}", std::process::id());
      let store = crate::test_store::TestStore::start(name);
      let mut config = crate::DaemonConfig::derive(&profile, &instance, Some(2));
      config.vcs_disk = Some(store.handle());
      let segment = AnchorSegment::create(&instance, &profile.facts.identity, config.geometry)
        .expect("an anchor segment")
        .with_content(&format!("{instance}-con"), config.content_bytes())
        .expect("its content");
      Node {
        profile,
        config,
        segment,
        rendezvous: slates_ipc::HeldRendezvous::hold(&instance).expect("a rendezvous"),
        _store: store,
      }
    }

    /// Starts a daemon over what the one before it left, as its successor after a kill.
    fn start(&self) -> crate::Daemon {
      let (handoff, len) = self.segment.handoff().expect("the segment");
      let source = crate::daemon::SegmentSource::Handoff {
        handoff,
        len,
        content: self.segment.content_handoff().expect("the content"),
        rendezvous: self.rendezvous.adoption(),
      };
      crate::Daemon::start(&self.profile, self.config.clone(), source).expect("a daemon")
    }
  }

  /// Waits until this shard's recovery has made `repository` again.
  async fn recovered(repository: RepositoryId) {
    loop {
      let done = on(|state| {
        state.vcs_stores.unrecovered(repository).is_none()
          && !state.vcs_stores.rebuilding(repository)
          && state.vcs_stores.holds(repository)
      });
      if done {
        return;
      }
      slates_rt::futures::yield_now().await;
    }
  }

  /// A-987 on Mercurial's segments, and where it cannot run. Do: push files zstd cannot shorten, more of them than one
  /// pre-digested slab holds, so their segment's payload is landed over several; push others as long to a second
  /// repository with every bulk helper taken away; stop the daemon with nothing more published and start its successor
  /// over the same anchor segment and store. Expect: each push one segment, its three sections homed side by side; every
  /// slab of the first's payload digested off the store's owner (`vcs.hg.push.predigested_segment_slabs`), none of the
  /// second's; on the successor every changeset of both held, no replay refused, each section read back whole by its
  /// identity, and every file's text made from the store the bytes pushed. (No room for the slabs:
  /// `hg_run`'s `a_segments_long_payload_lands_whole_without_a_helper_or_room`.)
  #[test]
  fn hg_push_predigested_segment_recovery_and_verify() {
    const FILES: usize = 5;
    let slab = slates_store::digest::predigest_slab_cap().get();
    let body = move |at: usize| incompressible(at, slab / 2 + 4321);
    let node = Node::new("hg-predigested");
    let first = node.start();
    first.bootstrap(true).expect("the first daemon bootstraps");
    let pushes = [0, FILES].map(|from| {
      let made = linear(FILES, |at| body(from + at));
      changegroup(&made, &(0..FILES).collect::<Vec<_>>())
    });
    let [with_helpers, without] = run_on_first(
      &first,
      move || async move {
        let [with_helpers, without] = pushes;
        let measured = || {
          [
            hg_run::SEGMENTS_LANDED,
            hg_run::PREDIGESTED_SEGMENT_SLABS,
            hg_run::CONCURRENT_SECTION_HOMES,
          ]
          .map(counted)
        };
        let mut ended = Vec::new();
        for (name, part) in [("hg-predigested", with_helpers), ("hg-undigested", without)] {
          let repository = created(name).await;
          let before = measured();
          let inline = (name == "hg-undigested").then(crate::bulk_pool::TestInlineGuard::disable);
          pushed_changegroup(repository, part).await;
          drop(inline);
          let after = measured();
          let [segments, slabs, together] = [0, 1, 2].map(|at| after[at] - before[at]);
          ended.push((repository, segments, slabs, together));
        }
        <[_; 2]>::try_from(ended).expect("two pushes")
      },
      PATIENCE,
    );
    first.stop();
    let payload_slabs = u64::try_from((FILES * (slab / 2 + 4321)).div_ceil(slab)).expect("a count");
    let (_, segments, slabs, together) = with_helpers;
    assert_eq!((segments, without.1), (1, 1), "each push one segment");
    assert!(
      slabs >= payload_slabs,
      "{slabs} slabs digested off the owner of at least {payload_slabs}"
    );
    assert_eq!(without.2, 0, "slabs digested with no helper");
    assert!(together.min(without.3) >= 3, "homed beside another");

    let second = node.start();
    for (repository, from) in [(with_helpers.0, 0), (without.0, FILES)] {
      let found = recovered_push(
        &second,
        repository,
        (from..from + FILES).map(body).collect(),
      );
      assert_eq!(found, Some((5, 0, vec![Some(true); 3])));
    }
    second.stop();
  }

  /// What `daemon`, its segment recovered, holds of `repository`'s one push, whose files were `bodies`: the changesets in
  /// its index, the replays refused, and whether each section of its segment reads back as its identity. None where a
  /// file's text is not made from the store as it was pushed.
  fn recovered_push(
    daemon: &crate::Daemon,
    repository: RepositoryId,
    bodies: Vec<Vec<u8>>,
  ) -> Option<(u32, u64, Vec<Option<bool>>)> {
    let asked: Vec<[u8; 32]> = bodies
      .iter()
      .map(|body| *blake3::hash(body).as_bytes())
      .collect();
    let (held, refused, sections, texts) = run_on_first(
      daemon,
      move || async move {
        recovered(repository).await;
        let disk = disk();
        let run = runs_named(repository).pop().expect("the push's run");
        let mut sections = Vec::new();
        for entry in segments_of(&disk, &run).await {
          for (identity, len) in [entry.record, entry.payload, entry.texts] {
            sections.push(
              crate::vcs_store::keyed_bytes(&disk, identity, len)
                .await
                .map(|bytes| *blake3::hash(&bytes).as_bytes() == identity),
            );
          }
        }
        let texts = disk
          .texts(u128::from_be_bytes(repository.bytes), asked, u64::MAX)
          .await
          .expect("the store answers");
        (
          changesets_held(repository),
          counted(crate::vcs_store::REPLAY_REFUSED),
          sections,
          texts,
        )
      },
      PATIENCE,
    );
    (texts == MadeTexts::Made(bodies)).then_some((held, refused, sections))
  }

  /// W13.2-F's segment sizing. Do: scale an import's bounds by rooms from none to plenty; push a history of half a coarse
  /// segment's changegroup, then the same history cut at a test's bound; ask a landing pipe for room beside segments in
  /// flight. Expect: the bounds grow with the room to [`hg_run::SEGMENT_COARSENING`] times an import's and
  /// no further, never below an import's, four segments' texts within the room wherever they grew; one segment where an
  /// import's bound would cut several; the test's bound taken as it is; and no more than one segment's texts in flight.
  #[test]
  fn hg_push_coarser_segments_preserve_test_segment_bytes_and_rss_cap() {
    crate::test_store::run_on_stored_shard(|| async move {
      let (slice, resident) = on(|state| {
        (
          hg_run::segment_bytes(state),
          hg_run::segment_resident_bytes(state),
        )
      });
      let coarsest = u64::try_from(hg_run::SEGMENT_COARSENING).expect("a factor");
      for (room, scale) in [
        (0, 1),
        (4 * resident, 1),
        (8 * resident, 2),
        (8 * resident + resident, 2),
        (4 * coarsest * resident, coarsest),
        (u64::MAX, coarsest),
      ] {
        let bounds = on(|state| hg_run::push_segment_bounds(state, room));
        assert_eq!(
          (bounds.slice, bounds.resident),
          (scale * slice, scale * resident),
          "in a room of {room}"
        );
        assert!(scale == 1 || 4 * bounds.resident <= room);
      }

      const FILE_BYTES: usize = 1 << 20;
      let half_coarse = usize::try_from(coarsest * slice / 2).expect("a length");
      let files = half_coarse / FILE_BYTES;
      let made = linear(files, |at| {
        vec![b'a' + u8::try_from(at % 26).expect("a letter"); FILE_BYTES]
      });
      let all: Vec<usize> = (0..files).collect();
      let before = counted(hg_run::SEGMENTS_LANDED);
      let coarse = created("hg-coarse").await;
      pushed_changegroup(coarse, changegroup(&made, &all)).await;
      let coarse_segments = counted(hg_run::SEGMENTS_LANDED) - before;
      assert!(
        half_coarse / usize::try_from(slice).expect("a length") >= 4,
        "an import's bound of {slice} bytes would cut several"
      );
      assert_eq!(coarse_segments, 1, "{files} texts of 1 MiB, sent whole");

      let bound = u64::try_from(2 * FILE_BYTES).expect("a bound");
      hg_run::TEST_SEGMENT_BYTES.with(|set| set.set(bound));
      let bounds = on(|state| hg_run::push_segment_bounds(state, u64::MAX));
      assert_eq!((bounds.slice, bounds.resident), (bound, bound));
      let before = counted(hg_run::SEGMENTS_LANDED);
      let fine = created("hg-fine").await;
      pushed_changegroup(fine, changegroup(&made, &all)).await;
      hg_run::TEST_SEGMENT_BYTES.with(|set| set.set(0));
      let fine_segments = counted(hg_run::SEGMENTS_LANDED) - before;
      assert!(
        fine_segments >= u64::try_from(files / 2).expect("a count"),
        "{fine_segments} segments of {files} files cut at two files' texts"
      );
      assert_eq!(
        (changesets_held(coarse), changesets_held(fine)),
        (
          u32::try_from(files).expect("a count"),
          u32::try_from(files).expect("a count")
        )
      );

      let mut pipe = LandingPipe {
        bounds: Some(bounds),
        ..LandingPipe::default()
      };
      assert!(
        !pipe.past_resident_bound(bound),
        "a whole segment lands beside none"
      );
      pipe.queue.pending.push_back(InFlightSegment {
        contents: Vec::new(),
        charged: 0,
        section_charged: 0,
        resident: bound / 2,
      });
      assert!(!pipe.past_resident_bound(bound / 2));
      assert!(pipe.past_resident_bound(bound / 2 + 1));
      pipe.queue.pending.clear();
    });
  }

  /// "One changeset for a small push" (`hg_run`'s module docs). Do: push a seed and then one changeset on it, each within
  /// a piece, and stop the daemon with nothing more published; on its successor push a third, then make each push's run
  /// whole on a second, empty store as a holder's rebuild does, twice. Expect: each push one changeset on the store, its
  /// segment and its list in it, no bulk helper woken and no slab digested apart; the successor holding both changesets,
  /// no replay refused, and taking the third; the holder fetching each push's list and segment once and, asked again,
  /// nothing, its sections the owner's bytes by identity.
  #[test]
  fn hg_push_inc_single_changeset_path_and_replay() {
    let node = Node::new("hg-inc");
    let holder = crate::test_store::TestStore::start("hg-inc-holder");
    let theirs = holder.handle();
    let made = linear(3, |at| format!("revision {at}\n").into_bytes());
    let parts: Vec<_> = (0..3).map(|at| changegroup(&made, &[at])).collect();
    assert!(parts.iter().all(|part| part.payload.len() <= PIECE_BYTES));
    let [seed, increment, third] = <[_; 3]>::try_from(parts).expect("three pushes");

    let first = node.start();
    first.bootstrap(true).expect("the first daemon bootstraps");
    let (repository, landed, counters) = run_on_first(
      &first,
      move || async move {
        let repository = created("hg-inc").await;
        let key = u128::from_be_bytes(repository.bytes);
        let store = disk();
        let sequences = async || -> Vec<u64> {
          let rows = store.changesets(key, 0, 16).await;
          rows
            .expect("the store answers")
            .iter()
            .map(|row| row.sequence)
            .collect()
        };
        let mut landed = vec![sequences().await];
        for part in [seed, increment] {
          pushed_changegroup(repository, part).await;
          landed.push(sequences().await);
        }
        let counters = [
          hg_run::SINGLE_CHANGESET_INC_PUSHES,
          hg_run::SEGMENTS_LANDED,
          hg_run::PREDIGESTED_SEGMENT_SLABS,
          super::HG_PUSH_BULK_POOL_ZSTD_WAVES,
        ]
        .map(counted);
        (repository, landed, counters)
      },
      PATIENCE,
    );
    first.stop();
    assert_eq!(counters, [2, 2, 0, 0]);
    let grown: Vec<usize> = landed.iter().map(Vec::len).collect();
    assert_eq!(
      grown,
      vec![grown[0], grown[0] + 1, grown[0] + 2],
      "each push lands one changeset: {landed:?}"
    );

    let second = node.start();
    let (recovered_to, refused, after, fetched, differing) = run_on_first(
      &second,
      move || async move {
        recovered(repository).await;
        let recovered_to = changesets_held(repository);
        let refused = counted(crate::vcs_store::REPLAY_REFUSED);
        pushed_changegroup(repository, third).await;
        let ours = disk();
        let mut fetched = Vec::new();
        let mut differing = Vec::new();
        for run in runs_named(repository) {
          for _ in 0..2 {
            let before = counted(crate::vcs_store::HG_RUN_FETCHED);
            let whole = crate::vcs_store::homed_run_on_store(&theirs, repository, run).await;
            let now = counted(crate::vcs_store::HG_RUN_FETCHED);
            fetched.push((whole.is_some(), now - before));
          }
          for entry in segments_of(&ours, &run).await {
            for (identity, len) in [entry.record, entry.payload, entry.texts] {
              let owners = crate::vcs_store::keyed_bytes(&ours, identity, len).await;
              let holders = crate::vcs_store::keyed_bytes(&theirs, identity, len).await;
              if owners.is_none() || owners != holders {
                differing.push((entry.sequence, identity));
              }
            }
          }
        }
        (
          recovered_to,
          refused,
          changesets_held(repository),
          fetched,
          differing,
        )
      },
      PATIENCE,
    );
    second.stop();
    drop(holder);
    assert_eq!((recovered_to, refused, after), (2, 0, 3));
    assert_eq!(
      fetched,
      [(true, 2), (true, 0)].repeat(3),
      "a holder fetches each push's list and segment once"
    );
    assert!(differing.is_empty(), "{differing:?}");
  }
}
