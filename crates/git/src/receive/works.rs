//! receive-pack's part 2 (A-620; §4.17.1 "A push is a work" items 1 to 5 and the namespace's items
//! 4 to 6; §4.17.2 "A push" items 6 and 7; A-642, A-645): each command's update made a work
//! through A-618's [`build`], read through the store's view of the push (A-638's `PushedObjects`),
//! and appended to its green's own log through [`Appends`].
//!
//! **The verdict reads, and moves nothing** ([`Verdicts`]; [`Works`] pairs them with the appends
//! as receive-pack's [`Judge`], and a server whose greens and appends are one shard's state judges
//! through them between its own appends, A-654). Each green is read as the push found it
//! ([`Greens`]), its state immutable at that position, so its work can be computed anywhere (A-645:
//! merges computed anywhere, committed by position):
//! - an update's base is the version whose head is the command's old value (§4.17.1 item 1); a
//!   value no version of the green held is answered as git answers a ref that moved, before any
//!   work is built;
//! - its work is A-618's: the whole-file operations between that version's tree and the tree the
//!   new value names, and the head operation (items 2 and 3);
//! - a create is made at the version of a green its new value heads, where one can still be branched
//!   from, its work then empty ([`Greens::holding_head`], A-753); else at the version of a green its new
//!   value's first parent heads, where one can still be branched from, else at the default branch's
//!   head ([`Greens::base_of_create`]), and
//!   its push states the whole difference against that version's tree, so the new green holds
//!   exactly the client's tree; in a repository whose default branch is unborn, over an empty
//!   green. The push is not built here: the new green owes it, based at its own version 0, and is
//!   made when first reached (P2, A-812, A-823). A create of a ref that names a green is a ref
//!   that moved, as git's lock refuses a ref that exists (A-654, main's ruling of 2026-11-19);
//! - a delete retires the green, its old value the green's head, or the ref moved.
//!
//! A ref's tree is its commit's, or the tree it names; a tag (a green too, §4.17.1 item 6) may name
//! an annotated tag, followed as git peels it to the end of a chain of tags. A ref may name any
//! object (A-836): one naming a blob, or a tag of one, holds no files, its tree git's empty tree.
//!
//! **The append moves the ref** ([`Appends`], A-642; g261's per-green append implements it once it
//! lands, with the store's commit of the push's objects, A-614's `Repository::commit`, beside it):
//! one entry on the green's own log, only while the green is still at the position the verdict
//! read; under `atomic`, every entry or none. A green that moved, or whose verdict at the append
//! meets a conflict on the head (another push came first), is git's `failed to update ref`, or
//! under `atomic` `atomic transaction failed` (§4.17.1 item 5: the words git gives a ref that
//! moved).
//!
//! **A work refused** (A-618's `PushRefused`) is answered in git's words where git has them (a ref
//! that moved, `missing necessary objects`) and in slates' own words otherwise, one reason for each
//! refusal, with a band-2 line naming the path.

use slates_merge::pace::{Pace, Slices};
use slates_merge::push::{
  Building, Built, DeferredPush, ObjectKey, Push, PushObjects, PushRefused, build,
};
use slates_merge::{ConflictWindow, Green, Increment};
use std::cell::Cell;

use crate::away::WaitOnce;

use super::{
  ATOMIC_TRANSACTION_FAILED, Command, Declined, FAILED_TO_UPDATE, Judge, MISSING_OBJECTS, Pushed,
  Reported, Repository, message,
};
use std::borrow::Cow;

use crate::Admission;
use crate::object_name::{Kind, ObjectId};
use crate::objects::commit::Commit;
use crate::objects::tag::Tag;

/// Slates' words: the reason a push naming a path slates cannot hold is given (A-618's
/// `NameNotHeld`: not UTF-8, empty, `.` or `..`, or holding `/` or NUL).
pub const NAME_NOT_HELD: &[u8] = b"path not held";

/// Slates' words: the reason a tree naming one name twice is given (A-618's `DuplicateName`).
pub const DUPLICATE_NAME: &[u8] = b"duplicate entries";

/// Slates' words: the reason a symbolic link whose target slates cannot hold is given (A-618's
/// `TargetNotHeld`).
pub const TARGET_NOT_HELD: &[u8] = b"link target not held";

/// Slates' words: the reason a path that changes between a file, a directory, a symbolic link and
/// a submodule's link is given while its composition is owed (A-618's `KindChanged`; GAPS §8f).
pub const KIND_CHANGED: &[u8] = b"path changes kind";

/// Slates' words: the reason a work past the push's room is given (A-618's `PastRoom`).
pub const PAST_ROOM: &[u8] = b"push past its room";

/// Slates' words: the reason a work naming bytes at a path the walk gave none is given (A-618's
/// `Unplaced`).
pub const UNPLACED: &[u8] = b"path without bytes";

/// A green as one push reads it.
#[derive(Clone, Copy, Debug)]
pub struct GreenRead<'g> {
  /// The green.
  pub id: u64,
  /// Where its own log stood when read: the position its append must still find (A-642).
  pub position: u64,
  /// Its state at that position, which nothing changes while the push is judged (A-645).
  pub green: &'g Green,
}

/// A version of a green: its number and the tree its head names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version {
  /// The version.
  pub number: u64,
  /// The tree its head names.
  pub tree: ObjectId,
}

/// The greens a repository's refs name, as one push reads them (§4.17.1: a branch or a tag is a
/// green). A green is lent for one call at a time, as the server lends one member of a lineage at a
/// time (A-575), so each read runs its caller's step over the green and answers what it made.
pub trait Greens {
  /// Runs `with` over the green the ref `name` names, read for this push: what it made, or none
  /// for a ref that names none.
  fn read<T>(&self, name: &[u8], with: impl FnOnce(GreenRead<'_>) -> T) -> Option<T>;

  /// The version of `green` whose head is `head`, if one held it (§4.17.1 item 1: a push's base).
  fn version_of(&self, green: u64, head: &ObjectId) -> Option<Version>;

  /// Runs `with` over the green and version a create whose new value's first parent is `parent` is
  /// made at (module docs): the version whose head is `parent` where one can still be branched
  /// from; else the default branch's head. What it made, or none while the default branch is
  /// unborn.
  fn base_of_create<T>(
    &self,
    parent: Option<&ObjectId>,
    with: impl FnOnce(GreenRead<'_>, Version) -> T,
  ) -> Option<T>;

  /// Runs `with` over the green and version whose head is `head` itself, where one can still be branched from: what a
  /// create of a ref at a commit another branch holds is made at, its work empty (A-753: a hundred branches created at
  /// one commit held its whole tree a hundred times in the partition's chains, past their budget at the eightieth).
  /// None where no green holds it, the create then made as [`Greens::base_of_create`] says.
  fn holding_head<T>(
    &self,
    _head: &ObjectId,
    _with: impl FnOnce(GreenRead<'_>, Version) -> T,
  ) -> Option<T> {
    None
  }

  /// Whether `name` is the repository's unborn default branch, whose empty green already exists at
  /// version 0 and must receive a deferred update over an empty base rather than branching from
  /// another existing branch.
  fn is_unborn_default(&self, _name: &[u8]) -> bool {
    false
  }
}

/// What a command's verdict carries to its append: one entry for a green's own log (A-642).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
  /// A work on a green, appended only while the green is at `position`.
  Work {
    /// The green.
    green: u64,
    /// The position its verdict read.
    position: u64,
    /// The work.
    increment: Increment,
  },
  /// A new green the ref `name` names, made only while the name names none.
  Create {
    /// The ref.
    name: Vec<u8>,
    /// The green and version it is made at ([`Greens::base_of_create`]); none to make it empty.
    from: Option<(u64, u64)>,
    /// The push it owes as its first version, against that version or over an empty green, its work not built (P2,
    /// main's ruling of 2026-11-21: a created ref's content is derived on first read, A-647; the push the eager create
    /// built, so the green made when first reached is the one it made): git/git's 1,019 tags built their whole trees at
    /// the push, refs times tree.
    push: DeferredPush,
  },
  /// The green retired (§4.17.1: a deleted branch's chain kept for its retention), only while it
  /// is at `position`.
  Retire {
    /// The green.
    green: u64,
    /// The position its verdict read.
    position: u64,
  },
}

/// Why an entry was not appended, and which: its place among the entries given (0 for one).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unappended {
  /// Its green moved since its position was read, or a create's name came to name a green.
  Moved {
    /// The entry's place.
    at: usize,
  },
  /// The verdict at the append met a conflict: on the head, another push came first.
  Conflict {
    /// The entry's place.
    at: usize,
    /// The conflict's windows.
    windows: Vec<ConflictWindow>,
  },
  /// The append refused it for a reason of its own, given in slates' words (the shard's budget, the
  /// register's capacity, an approval the branch requires): git's words for a ref not updated, with
  /// `why` on band 2 (A-654).
  Refused {
    /// The entry's place.
    at: usize,
    /// Why, in slates' words.
    why: Vec<u8>,
  },
}

/// The appends that move refs (A-642: each green its own log; module docs).
pub trait Appends {
  /// Appends one entry on its green's own log.
  fn append(&mut self, entry: Entry) -> Result<(), Unappended>;

  /// Appends an atomic push's entries, each on its green's own log: every one or none.
  fn append_atomic(&mut self, entries: Vec<Entry>) -> Result<(), Unappended>;
}

/// What an object names, as far as a verdict peels a ref through it ([`Verdicts::settled_by`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Names {
  /// A commit's tree and first parent.
  Commit {
    /// Its tree.
    tree: ObjectId,
    /// Its first parent; none for a root commit.
    first_parent: Option<ObjectId>,
  },
  /// The object an annotated tag names.
  Tag {
    /// That object.
    target: ObjectId,
  },
  /// A tree: itself the files a ref naming it holds.
  Tree,
  /// A blob, which holds no files.
  Blob,
}

/// What names an object names where that was read before, its bytes not read again: none for an object nobody read it of
/// (`crate::store::Repository::names` on a server).
pub type Settled<'s> = dyn Fn(&ObjectId) -> Option<Names> + 's;

/// A push's own objects of any kind, as its quarantine holds them (A-719 part 3): what a verdict
/// reads a pushed commit or tag from, the session no longer holding the push's bytes.
pub trait PushedBytes {
  /// The object named `id`, its type and bytes, from the index first and then the push.
  fn pushed_object(&self, id: &ObjectId) -> Option<(Kind, Cow<'_, [u8]>)>;
}

/// receive-pack's part 2 verdicts, read only (module docs): each command's entry, judged over the
/// greens as the push read them, moving nothing. [`Works`] pairs them with an [`Appends`]; a server
/// whose greens and appends are one shard's state judges through them between its own appends
/// (A-654), each borrow of the state ending with its call.
pub struct Verdicts<'w, G: ?Sized, R: ?Sized, O> {
  /// The greens as the push reads them.
  greens: &'w G,
  /// The repository's indexed objects, for a commit or tag the push did not bring.
  repository: &'w R,
  /// The push's trees and blobs, the index first and then the push's quarantine.
  objects: &'w O,
  /// The push's name, which every work's identity begins with (A-618).
  name: [u8; 32],
  /// The room each work is built within.
  room: u64,
  /// A command's work built over the turns before its verdict ([`Verdicts::prepare`]), which its verdict takes.
  prepared: Cell<Option<Preparing>>,
  /// The let-go, by the store's number for it, of the window a command's peel last stopped for
  /// ([`Verdicts::peel_away`]), kept by the push across its turns: the same let-go met again, the window not brought
  /// back between, lets the command go on to its refusal ([`crate::away`]'s one rule).
  away_seen: WaitOnce<u64>,
  /// The works it built in one call, with no prepared build of their push to take ([`Verdicts::one_call_builds`]).
  one_call: Cell<u64>,
  /// What the objects a ref is peeled through name, where it was read as they settled; none to read each one's bytes.
  settled: Option<&'w Settled<'w>>,
  /// The annotated tags peeled from `settled` ([`Verdicts::settled_tags`]).
  settled_tags: Cell<u64>,
}

/// A command's work built a unit at a time over the turns before its verdict (A-752; §4.3's step budget): a push over
/// a head of many files builds its work over as many turns as it needs ([`Verdicts::prepare`], from a judge's
/// [`Judge::ready`]), and its verdict takes the work built ([`Verdicts::prepared`]) rather than building it in one step.
pub struct Preparing {
  /// The ref and the value it is built for.
  command: (Vec<u8>, ObjectId),
  /// The build.
  building: Building,
  /// What it built, once done.
  done: Option<Result<Built, PushRefused>>,
  /// A create's first parent, which names the green it is made at: read once, at its first turn.
  parent: Option<ObjectId>,
}

impl Preparing {
  /// The largest chain entry its work can take (`slates_merge::chain_entry::entry_bound`), once built; none before:
  /// what its judge makes the chains room for before the append, a green a turn (A-238, off the append's step).
  pub fn entry_bound(&self) -> Option<usize> {
    match &self.done {
      Some(Ok(built)) => Some(slates_merge::chain_entry::entry_bound(&built.increment)),
      _ => None,
    }
  }

  /// Whether it is `command`'s build (its ref and new value), and whether that build is done (built, or refused): its
  /// next turn runs no unit (A-752 part 3).
  pub fn of(&self, command: &Command) -> (bool, bool) {
    let ours = self.command.0 == command.name && self.command.1 == command.new;
    (ours, ours && self.done.is_some())
  }

  /// Its work, once built for `command` (A-752 part 3c Unit B, B1): what its judge judges ahead of the verdict, which
  /// then takes this same work ([`Verdicts::prepared`]); none before it is built, where its build refused, or for
  /// another command.
  pub fn built_mut(&mut self, command: &Command) -> Option<&mut Increment> {
    if !self.of(command).0 {
      return None;
    }
    match &mut self.done {
      Some(Ok(built)) => Some(&mut built.increment),
      _ => None,
    }
  }

  /// Its build's longest unit so far, nanoseconds on its owner's clock (A-752).
  pub fn longest_unit_ns(&self) -> u64 {
    self.building.pace().longest_unit_ns()
  }

  /// What its last turn's step did (A-783): the quanta it took and how it stopped.
  pub fn step_report(&self) -> Option<slates_pace::Report> {
    self.building.pace().step_report()
  }

  /// Its last turn's opening, nanoseconds on its owner's clock: what the turn did before its first unit.
  pub fn opening_ns(&self) -> u64 {
    self.building.pace().opening_ns()
  }

  /// When its last turn last asked for a unit, on its owner's clock: what the turn did after is its owner's.
  pub fn asked_at_ns(&self) -> u64 {
    self.building.pace().asked_at_ns()
  }
}

impl core::fmt::Debug for Preparing {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    f.debug_struct("Preparing")
      .field("command", &self.command)
      .field("done", &self.done.is_some())
      .finish_non_exhaustive()
  }
}

/// receive-pack's part 2 judge (module docs): the verdicts, appended through `appends`.
pub struct Works<'w, G: ?Sized, R: ?Sized, O, A: ?Sized> {
  /// The verdicts.
  verdicts: Verdicts<'w, G, R, O>,
  /// Where the works are appended.
  appends: &'w mut A,
}

impl<'w, G, R, O, A> Works<'w, G, R, O, A>
where
  G: Greens + ?Sized,
  R: Repository + ?Sized,
  O: PushObjects + PushedBytes,
  A: Appends + ?Sized,
{
  /// A judge of the push named `name` (two submits of one push carry one name): its greens read
  /// from `greens`, a commit it did not bring from `repository`, its trees and blobs from `objects`
  /// (A-638's `PushedObjects`), each work built within `room` bytes and appended through `appends`.
  pub fn new(
    greens: &'w G,
    repository: &'w R,
    objects: &'w O,
    appends: &'w mut A,
    name: [u8; 32],
    room: u64,
  ) -> Self {
    Self {
      verdicts: Verdicts::new(greens, repository, objects, name, room),
      appends,
    }
  }
  /// The works its verdicts built in one call ([`Verdicts::one_call_builds`]).
  pub fn one_call_builds(&self) -> u64 {
    self.verdicts.one_call_builds()
  }
}

/// A read a command's preparation made met a let-go window, to be brought back before the command is prepared again
/// ([`crate::away`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Wait;

impl<'w, G, R, O> Verdicts<'w, G, R, O>
where
  G: Greens + ?Sized,
  R: Repository + ?Sized,
  O: PushObjects + PushedBytes,
{
  /// The verdicts of the push named `name` (two submits of one push carry one name): its greens
  /// read from `greens`, a commit it did not bring from `repository`, its trees and blobs from
  /// `objects` (A-638's `PushedObjects`), each work built within `room` bytes.
  pub fn new(greens: &'w G, repository: &'w R, objects: &'w O, name: [u8; 32], room: u64) -> Self {
    Self {
      greens,
      repository,
      objects,
      name,
      room,
      prepared: Cell::new(None),
      away_seen: WaitOnce::default(),
      one_call: Cell::new(0),
      settled: None,
      settled_tags: Cell::new(0),
    }
  }

  /// These verdicts, peeling each ref through what `settled` says its objects name, an object's bytes read only where it
  /// says nothing: a push of a thousand tags read each tag and its commit from the pack again, one delta chain after
  /// another, for what their admission had parsed.
  pub fn settled_by(self, settled: &'w Settled<'w>) -> Self {
    Self {
      settled: Some(settled),
      ..self
    }
  }

  /// The annotated tags these verdicts peeled with no read of their bytes ([`Verdicts::settled_by`]).
  pub fn settled_tags(&self) -> u64 {
    self.settled_tags.get()
  }

  /// These verdicts, the let-go window a peel last stopped for `away_seen` ([`Verdicts::away_seen`]).
  pub fn peeled(self, away_seen: Option<u64>) -> Self {
    Self {
      away_seen: WaitOnce::after(away_seen),
      ..self
    }
  }

  /// The works these verdicts built in one call, with no prepared build of their push to take (B6 of the landed
  /// let-go's lift, main's ruling of 2026-11-27): a caller that prepares nothing (`Works` over memory, the protected
  /// fixtures) builds every update so; on the server it stays 0, since every update's verdict takes the build
  /// [`Verdicts::prepare`] made in the same step over the same base (an update's base is the version its old value
  /// heads, a moved green declines before any build; a create builds nothing), so no build is made whole in one step.
  pub fn one_call_builds(&self) -> u64 {
    self.one_call.get()
  }

  /// The let-go a peel stopped for, by its number, for the push to keep across its turns ([`Verdicts::peeled`]).
  pub fn away_seen(&self) -> Option<u64> {
    self.away_seen.last()
  }

  /// These verdicts, taking the work `prepared` built for its command, where it is done and still that command's.
  pub fn prepared(self, prepared: Option<Preparing>) -> Self {
    self.prepared.set(prepared);
    self
  }

  /// One turn of `command`'s work, built against the green and base its verdict will read (A-752): whether it is
  /// ready, so this step judges it (a delete, a command whose verdict refuses before any work, or a work built); not
  /// ready, the turn, begun at `began` and paced by `env` (A-783: yielding at its quantum when someone waits, to its
  /// ceiling when no one does), ended and `preparing` keeps the build for the next, each unit moving at most the owner's
  /// derived `slices`. What the turn did before its first
  /// unit is its opening ([`Preparing::opening_ns`]). A build for another command or push is begun again.
  pub fn prepare(
    &self,
    command: &Command,
    pushed: &Pushed<'_>,
    preparing: &mut Option<Preparing>,
    (began, env): (u64, slates_pace::Env),
    slices: Slices,
  ) -> bool {
    // A delete builds nothing, nor does a create, whose push its green owes until first reached (P2). A create reaches
    // the greens its verdict will read, so the owner can make any that owes its own push before the verdict reads it.
    // A delete's verdict reads the version at its old value, so where that read meets a let-go window (B2) it waits.
    if command.is_delete() {
      return self
        .greens
        .read(&command.name, |read| {
          self.base_of(read.id, &command.old).is_ok()
        })
        .unwrap_or(true);
    }
    // A-864's push readers (main 01a20182's r18: a push of a tag of a tag declined "an object it names cannot be read",
    // the tag it names read from a pack let go): a peel of the new value whose read met a let-go window is not ready,
    // so the push's driver brings the window back (`ReceivePack::bring_back_waited` via `upload::brought_back_own`) and
    // the command is prepared again, never
    // declined.
    if self.peel_away(command, pushed) {
      return false;
    }
    if command.is_create() {
      self.reach_create(command, pushed);
      return true;
    }
    let ours = preparing
      .as_ref()
      .is_some_and(|prepared| prepared.of(command).0);
    if !ours {
      *preparing = None;
    }
    if preparing
      .as_ref()
      .is_some_and(|prepared| prepared.done.is_some())
    {
      return true;
    }
    // A build under way continues over the green it began on: its push, read at its first turn, stands.
    let begun = preparing.is_some();
    let parent = match preparing.as_ref() {
      Some(prepared) => prepared.parent,
      None if command.is_create() => self.first_parent(&command.new, pushed),
      None => None,
    };
    let mut turn = |green: &Green, base: Option<Version>| -> bool {
      if !begun {
        let Ok(push) = self.push_of(command, pushed, green, base) else {
          return true;
        };
        *preparing = Some(Preparing {
          command: (command.name.clone(), command.new),
          building: Building::new(&push, self.room, Pace::new(env.clock)),
          done: None,
          parent,
        });
      }
      let Some(prepared) = preparing.as_mut() else {
        return true;
      };
      let pace = prepared.building.pace();
      pace.turn_from(began, (env, slices));
      prepared.done = prepared.building.advance(green, self.objects);
      prepared.done.is_some()
    };
    if command.is_create() {
      if self.greens.read(&command.name, |_| ()).is_some() {
        return true;
      }
      return self
        .greens
        .base_of_create(parent.as_ref(), |read, version| {
          turn(read.green, Some(version))
        })
        .unwrap_or_else(|| turn(&Green::new(), None));
    }
    self
      .greens
      .read(&command.name, |read| {
        if begun {
          return turn(read.green, None);
        }
        match self.base_of(read.id, &command.old) {
          Ok(Some(base)) => turn(read.green, Some(base)),
          Ok(None) => true,
          Err(Wait) => false,
        }
      })
      .unwrap_or(true)
  }

  /// `command`'s entry (module docs): an update's work, a create's new green, a delete's
  /// retirement, or why not, in git's words where git has them.
  pub fn judge(&self, command: &Command, pushed: &Pushed<'_>) -> Result<Entry, Declined> {
    let (create, delete) = (command.is_create(), command.is_delete());
    let judged = self
      .greens
      .read(&command.name, |read| match (create, delete) {
        (false, true) => self.retire(command, read),
        (false, false) => self.update(command, pushed, read),
        _ => Err(moved(&command.name)),
      });
    match (judged, create, delete) {
      (Some(judged), ..) => judged,
      (None, true, false) => self.create(command, pushed),
      _ => Err(moved(&command.name)),
    }
  }

  /// An update's work against the version whose head is its old value.
  fn update(
    &self,
    command: &Command,
    pushed: &Pushed<'_>,
    read: GreenRead<'_>,
  ) -> Result<Entry, Declined> {
    let base = self
      .greens
      .version_of(read.id, &command.old)
      .ok_or_else(|| moved(&command.name))?;
    let increment = self.work(command, pushed, read.green, Some(base))?;
    Ok(Entry::Work {
      green: read.id,
      position: read.position,
      increment,
    })
  }

  /// Reaches the greens a create's verdict reads (`Verdicts::create`): the ref's own, then the one it would be made at.
  fn reach_create(&self, command: &Command, pushed: &Pushed<'_>) {
    if self.greens.read(&command.name, |_| ()).is_some()
      || self.greens.is_unborn_default(&command.name)
    {
      return;
    }
    if self.greens.holding_head(&command.new, |_, _| ()).is_none() {
      let parent = self.first_parent(&command.new, pushed);
      let _ = self.greens.base_of_create(parent.as_ref(), |_, _| ());
    }
  }

  /// Prepares a create command in one pass (peeling `command.new` once to its tree and first
  /// parent, reaching its base green so any owing green surfaces, and building the deferred
  /// [`Entry::Create`] without repeating `ShardGreens` lookups or tag/commit parsing in
  /// [`Verdicts::judge`]). Returns `None` only when a let-go window was met and must be brought
  /// back before retrying.
  pub fn prepare_create(
    &self,
    command: &Command,
    pushed: &Pushed<'_>,
  ) -> Option<Result<Entry, Declined>> {
    let peeled = self.peel_target(&command.new, pushed, &command.name);
    if peeled.is_err() && self.away_seen.waits(self.repository.away()) {
      return None;
    }
    if peeled.is_ok() {
      self.away_seen.answered();
    }
    if self.greens.read(&command.name, |_| ()).is_some() {
      return Some(Err(moved(&command.name)));
    }
    let (tree, parent) = match peeled {
      Ok(peeled) => peeled,
      Err(declined) => return Some(Err(declined)),
    };
    Some(self.create_with_peeled(command, tree, parent))
  }

  /// A create's push, against the version it is made at, or over an empty green (module docs), owed and not built (P2).
  fn create(&self, command: &Command, pushed: &Pushed<'_>) -> Result<Entry, Declined> {
    let (tree, parent) = self.peel_target(&command.new, pushed, &command.name)?;
    self.create_with_peeled(command, tree, parent)
  }

  /// Builds [`Entry::Create`] from an already-peeled `(tree, first_parent)` pair so tag and commit
  /// objects are parsed once per create command.
  fn create_with_peeled(
    &self,
    command: &Command,
    tree: ObjectId,
    parent: Option<ObjectId>,
  ) -> Result<Entry, Declined> {
    // The new green holds the version it is made at as its own version 0, so its owed push is based there, as the
    // eager create's work was (`repository::push`'s `plan_create`).
    let owed = |green: &Green, base: Option<Version>| {
      self.push_of_tree(command, tree, green, base).map(|push| {
        let rebased = Push {
          base_version: 0,
          ..push
        };
        DeferredPush::of(&rebased)
      })
    };
    if self.greens.is_unborn_default(&command.name) {
      return Ok(Entry::Create {
        name: command.name.clone(),
        from: None,
        push: owed(&Green::new(), None)?,
      });
    }
    let at = |read: GreenRead<'_>, version: Version| {
      owed(read.green, Some(version)).map(|push| (Some((read.id, version.number)), push))
    };
    let made = match self.greens.holding_head(&command.new, at) {
      Some(made) => Some(made),
      None => self.greens.base_of_create(parent.as_ref(), at),
    };
    let (from, push) = match made {
      Some(made) => made?,
      None => (None, owed(&Green::new(), None)?),
    };
    Ok(Entry::Create {
      name: command.name.clone(),
      from,
      push,
    })
  }

  /// The first parent of the commit `head` names, through an annotated tag: none for a root commit,
  /// a tree, or an object neither the push nor the repository holds.
  fn first_parent(&self, head: &ObjectId, pushed: &Pushed<'_>) -> Option<ObjectId> {
    self.peel_target(head, pushed, &[]).ok()?.1
  }

  /// A delete: the green retired, its old value its head.
  fn retire(&self, command: &Command, read: GreenRead<'_>) -> Result<Entry, Declined> {
    let at_head = self
      .greens
      .version_of(read.id, &command.old)
      .is_some_and(|version| version.number == read.green.head());
    if !at_head {
      return Err(moved(&command.name));
    }
    Ok(Entry::Retire {
      green: read.id,
      position: read.position,
    })
  }

  /// A-618's work moving `green` from `base` (none for a create) to the tree `command`'s new value
  /// names, the head set to that value.
  fn work(
    &self,
    command: &Command,
    pushed: &Pushed<'_>,
    green: &Green,
    base: Option<Version>,
  ) -> Result<Increment, Declined> {
    let push = self.push_of(command, pushed, green, base)?;
    let prepared = self
      .prepared
      .take()
      .filter(|prepared| prepared.building.is_of(&push))
      .and_then(|prepared| prepared.done);
    prepared
      .unwrap_or_else(|| {
        self.one_call.set(self.one_call.get().saturating_add(1));
        build(&push, green, self.objects, self.room)
      })
      .map(|built| built.increment)
      .map_err(|refused| work_refused(&command.name, &refused))
  }

  /// The push `command` makes of `green` from `base` (none for a create over an empty green): the tree its new value
  /// names over the base's.
  fn push_of<'c>(
    &self,
    command: &'c Command,
    pushed: &Pushed<'_>,
    green: &Green,
    base: Option<Version>,
  ) -> Result<Push<'c>, Declined> {
    let tree = self.tree_of(&command.new, pushed, &command.name)?;
    self.push_of_tree(command, tree, green, base)
  }

  /// Builds [`Push`] from an already-peeled `tree` without re-reading or re-parsing `command.new`.
  fn push_of_tree<'c>(
    &self,
    command: &'c Command,
    tree: ObjectId,
    green: &Green,
    base: Option<Version>,
  ) -> Result<Push<'c>, Declined> {
    let base_tree = match base {
      Some(version) => Some(key(&version.tree, &command.name)?),
      None => None,
    };
    Ok(Push {
      name: self.name,
      base_version: base.map_or(green.head(), |version| version.number),
      base_tree,
      tree: key(&tree, &command.name)?,
      head: Some(command.new.as_bytes()),
    })
  }

  /// The version of `green` whose head is `old`, an update's or a delete's base (none where no version is: the ref
  /// moved); or [`Wait`] where its read met a let-go window the repository names ([`Repository::away`]), so the push's
  /// driver brings it back before the command is prepared again (B2, goal 93 item 2b: a green headed by an annotated
  /// tag reads the tag through the repository, and a let-go tag's miss was a version none, the ref declined as moved).
  /// The same let-go met again with nothing brought back between answers none, the ref's typed refusal
  /// ([`crate::away`]'s one rule).
  fn base_of(&self, green: u64, old: &ObjectId) -> Result<Option<Version>, Wait> {
    if let Some(version) = self.greens.version_of(green, old) {
      self.away_seen.answered();
      return Ok(Some(version));
    }
    if self.away_seen.waits(self.repository.away()) {
      return Err(Wait);
    }
    Ok(None)
  }

  /// Whether `command`'s new value cannot yet be peeled to its tree because a read of the chain met a let-go window (the
  /// repository names where, [`Repository::away`]): the window is to be brought back, not the ref declined.
  /// The same window met again with nothing brought back between is not waited for: the command goes on to its refusal,
  /// so a window that cannot be brought back ends the push typed, never holds it.
  fn peel_away(&self, command: &Command, pushed: &Pushed<'_>) -> bool {
    if self.tree_of(&command.new, pushed, &command.name).is_ok() {
      self.away_seen.answered();
      return false;
    }
    self.away_seen.waits(self.repository.away())
  }

  /// The tree the object `head` names, as git peels a ref (A-836: a ref may name any object): a commit's; a tree itself;
  /// the end of a chain of annotated tags followed to its end (a tag of a tag: git/git's `v1.0rc1` to `v1.0rc6`); and
  /// for a blob (git/git's `junio-gpg-pub`), the empty tree, so a ref naming no tree holds no files. The chain's tags are
  /// distinct objects the push or the repository holds, each named by its content, so it ends.
  fn tree_of(
    &self,
    head: &ObjectId,
    pushed: &Pushed<'_>,
    name: &[u8],
  ) -> Result<ObjectId, Declined> {
    self.peel_target(head, pushed, name).map(|(tree, _)| tree)
  }

  /// Peels `head` through any chain of annotated tags once, returning its tree and (for a commit)
  /// its first parent so callers never parse the same tag/commit chain twice.
  fn peel_target(
    &self,
    head: &ObjectId,
    pushed: &Pushed<'_>,
    name: &[u8],
  ) -> Result<(ObjectId, Option<ObjectId>), Declined> {
    let mut at = *head;
    loop {
      match self.names(&at, pushed).ok_or_else(|| missing(name))? {
        Names::Tag { target } => at = target,
        Names::Commit { tree, first_parent } => return Ok((tree, first_parent)),
        Names::Tree => return Ok((at, None)),
        Names::Blob => {
          let empty = crate::object_name::empty_tree(head.format()).ok_or_else(|| missing(name))?;
          return Ok((empty, None));
        }
      }
    }
  }

  /// What the object `id` names: as it settled ([`Verdicts::settled_by`]), else read from its bytes. None for an object
  /// neither the push nor the repository gives, or whose bytes git's parser refuses.
  fn names(&self, id: &ObjectId, pushed: &Pushed<'_>) -> Option<Names> {
    if let Some(names) = self.settled.and_then(|settled| settled(id)) {
      if matches!(names, Names::Tag { .. }) {
        self
          .settled_tags
          .set(self.settled_tags.get().saturating_add(1));
      }
      return Some(names);
    }
    let (kind, content) = self.object(id, pushed)?;
    let mut scratch = Admission::new(u64::MAX);
    match kind {
      Kind::Tag => Tag::parse(&content, &mut scratch)
        .ok()?
        .object(id.format())
        .map(|target| Names::Tag { target }),
      Kind::Commit => {
        let commit = Commit::parse(&content, &mut scratch).ok()?;
        Some(Names::Commit {
          tree: commit.tree(id.format())?,
          first_parent: commit.parents(id.format()).next(),
        })
      }
      Kind::Tree => Some(Names::Tree),
      Kind::Blob => Some(Names::Blob),
    }
  }

  /// The object named `id`: the push's, as its pushed objects lend it or as its quarantine holds it
  /// (A-719 part 3: a server keeps the push's bytes in its store, not in the session), or the
  /// repository's.
  fn object<'p>(&'p self, id: &ObjectId, pushed: &Pushed<'p>) -> Option<(Kind, Cow<'p, [u8]>)> {
    if let Some(object) = pushed.object(id) {
      return Some(object);
    }
    if let Some(object) = self.objects.pushed_object(id) {
      return Some(object);
    }
    self
      .repository
      .object(id)
      .map(|(kind, content)| (kind, Cow::Borrowed(content)))
  }
}

impl<G, R, O, A> Judge for Works<'_, G, R, O, A>
where
  G: Greens + ?Sized,
  R: Repository + ?Sized,
  O: PushObjects + PushedBytes,
  A: Appends + ?Sized,
{
  type Accepted = Entry;

  fn judge(&mut self, command: &Command, pushed: &Pushed<'_>) -> Result<Entry, Declined> {
    self.verdicts.judge(command, pushed)
  }

  fn append(&mut self, command: &Command, entry: Entry) -> Result<Vec<Reported>, Declined> {
    self
      .appends
      .append(entry)
      .map(|()| Vec::new())
      .map_err(|unappended| append_declined(&command.name, &unappended))
  }

  fn append_atomic(
    &mut self,
    accepted: Vec<(&Command, Entry)>,
  ) -> Result<Vec<Vec<Reported>>, Declined> {
    let names: Vec<&[u8]> = accepted
      .iter()
      .map(|&(command, _)| command.name.as_slice())
      .collect();
    let entries = accepted.into_iter().map(|(_, entry)| entry).collect();
    self
      .appends
      .append_atomic(entries)
      .map(|()| Vec::new())
      .map_err(|unappended| atomic_declined(&names, &unappended))
  }
}

/// The refusal of the ref `name`'s entry the append did not take, in git's words for a ref not
/// updated (`failed to update ref`), why on band 2.
pub fn append_declined(name: &[u8], unappended: &Unappended) -> Declined {
  not_appended(FAILED_TO_UPDATE, &[name], unappended)
}

/// The refusal of an atomic push's entries the append did not take, in git's words (`atomic
/// transaction failed`) for every command, the band-2 line naming the ref refused among `names`.
pub fn atomic_declined(names: &[&[u8]], unappended: &Unappended) -> Declined {
  not_appended(ATOMIC_TRANSACTION_FAILED, names, unappended)
}

/// `id` as A-618 keys objects.
fn key(id: &ObjectId, name: &[u8]) -> Result<ObjectKey, Declined> {
  ObjectKey::new(id.as_bytes()).ok_or_else(|| missing(name))
}

/// A refusal for `reason`, its band-2 line naming the ref `name` and `detail`.
fn declined(reason: &[u8], name: &[u8], detail: &[u8]) -> Declined {
  Declined {
    reason: reason.to_vec(),
    hook: Vec::new(),
    message: Some(message(&[name, b": ", detail].concat())),
  }
}

/// The refusal of a ref that moved since the client read it, as git words it.
fn moved(name: &[u8]) -> Declined {
  declined(
    FAILED_TO_UPDATE,
    name,
    b"cannot lock ref: it is not at the value the push read",
  )
}

/// The refusal of a ref whose objects the repository cannot give, as git words it.
fn missing(name: &[u8]) -> Declined {
  declined(MISSING_OBJECTS, name, b"an object it names cannot be read")
}

/// The refusal of an append, `reason` for every command, the band-2 line naming the ref of the
/// entry refused among `names`.
fn not_appended(reason: &[u8], names: &[&[u8]], unappended: &Unappended) -> Declined {
  let (at, detail): (usize, &[u8]) = match unappended {
    Unappended::Moved { at } => (*at, b"cannot lock ref: it moved since the push read it"),
    Unappended::Conflict { at, .. } => (*at, b"cannot lock ref: another push came first"),
    Unappended::Refused { at, why } => (*at, why.as_slice()),
  };
  let name = names.get(at).copied().unwrap_or_default();
  declined(reason, name, detail)
}

/// A-618's refusal of a ref's work, in git's words where git has them and slates' otherwise.
fn work_refused(name: &[u8], refused: &PushRefused) -> Declined {
  let (reason, path): (&[u8], &[u8]) = match refused {
    PushRefused::UnknownBase { .. } | PushRefused::Compose(_) => return moved(name),
    PushRefused::Object { path, .. } => (MISSING_OBJECTS, path.as_bytes()),
    PushRefused::NameNotHeld { path } => (NAME_NOT_HELD, path.as_slice()),
    PushRefused::DuplicateName { path } => (DUPLICATE_NAME, path.as_bytes()),
    PushRefused::TargetNotHeld { path } => (TARGET_NOT_HELD, path.as_bytes()),
    PushRefused::KindChanged { path } => (KIND_CHANGED, path.as_bytes()),
    PushRefused::PastRoom { .. } => (PAST_ROOM, b"".as_slice()),
    PushRefused::Unplaced { path } => (UNPLACED, path.as_bytes()),
  };
  declined(reason, name, path)
}
