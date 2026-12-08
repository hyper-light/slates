//! A git record's replay a turn at a time (A-722 part 4; main's ruling of 2026-11-20: a large pack record's replay ran
//! in one turn, held its shard past the watchdog's window and crash-looped the daemon).
//!
//! **What.** A record's pack (A-723; version 5 names it, A-767 C5) is read a chunk at a time, each turn held to a
//! deadline on the shard's clock and taking at least one unit, so a record of any size is replayed over as many turns as
//! it needs. The record is decoded once, as its replay begins: its names and moves are kept, and its pack is read from
//! the content store a window at a time by its identity. Each object is admitted as the reader resolves it, where it lies in the push's own
//! copy of the pack, as a live push admits it (B2): the replay holds the pack and what it read lately, never its objects
//! inflated, until its staging puts what lands. A pack's waiting deltas resolve a delta a unit (`Reader::resolve_turn`,
//! w-balance's resolution in turns). Once every object is in, the names the admission would record are compared with
//! the record's, as sets (the live push admitted them in the order they resolved); the push is sealed and staged a unit
//! at a time as a live push is (`slates_git::store::Staging`); then the record's moves are admitted an object a unit
//! (A-722 part 4g) and the commit follows, as [`super::replay_push`] runs them.
//!
//! **Not stepped.** An owed commit's record (refused typed, A-896), an LFS record and a record carrying no pack replay
//! whole in their turn, as before: none holds a pack's objects.
//!
//! **Given back.** A replay refused, or ended by its rebuild's end, gives back what its push held ([`GitReplay::abandon`]).

use std::borrow::Cow;

use slates_git::object_name::{Kind, ObjectFormat, ObjectId};
use slates_git::store::{Admitting, Incoming, Move, Push, PushRefused};
use slates_git::unpack::{self, Contents, Keep, NoIndex, ObjectRef, Outside, Queued, Reader};
use slates_git::{Admission, Hold};
use slates_vcs::{ContentId, ContentStore};

use crate::git_push::intake::Quarantined;

use super::record::{Record, RecordWriter, RecordedBase, RecordedMove};
use super::{
  GitRefused, GitStore, NO_INDEX, ReplayRefused, StoreBases, admit_object, based_moves,
  commit_moves, names_alike,
};

/// A clock read as no time at all: a staging turn under it takes one unit (`Repository::stage_turn` with a quantum of
/// none), the replay's own deadline bounding its turn.
struct Still;

impl slates_git::store::learn::Clock for Still {
  fn now_ns(&mut self) -> u64 {
    0
  }
}

/// A git record's replay under way (module docs).
pub(crate) struct GitReplay {
  /// The push the record's objects are admitted into.
  push: Push,
  /// The record the admission would write again, compared with the record's names at the end.
  remade: RecordWriter,
  /// The record's names: each object it brought by type, content identity and length, in admission order (a version-3
  /// record's read from their content as its replay begins, A-724 piece 8c).
  names: Vec<(Kind, ContentId, u64)>,
  /// A version-3 record's names' content, to hold for the record at its replay's first turn where nothing holds it (a3:
  /// a window restored from the shard image is held for no one until a record holds it again).
  named: Option<ContentId>,
  /// The record's moves.
  moves: Vec<RecordedMove>,
  /// Each move's recorded A-850 base, one for each of `moves` in the same order (Wave 12-C).
  bases: Vec<RecordedBase>,
  /// A version-4 record's pack: its identity and length in the content store, where it is read from.
  packed: Option<(ContentId, u64)>,
  /// Whether the record's hold on its pack is owed: the pack read from the node's store a piece at a time (C2, the
  /// content store holding none of it as the replay began), its hold taken once the staging has put it.
  pack_hold_owed: bool,
  /// What comes next.
  stage: Stage,
  /// The buffer its site's queue copies a call's objects into, kept from call to call as a live push's is
  /// (`slates_git::unpack::Queued`).
  queue_bytes: Vec<u8>,
}

impl core::fmt::Debug for GitReplay {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    let stage = match &self.stage {
      Stage::Reading { read, .. } => format!("reading at {read}"),
      Stage::Reachability { .. } => "reachability".to_owned(),
      Stage::Sealing { .. } => "sealing".to_owned(),
      Stage::Resolving { .. } => "resolving".to_owned(),
      Stage::Moving { admitted, .. } => {
        format!("moving {} of {}", admitted.len(), self.moves.len())
      }
    };
    f.debug_struct("GitReplay")
      .field("names", &self.names.len())
      .field("moves", &self.moves.len())
      .field("stage", &stage)
      .finish_non_exhaustive()
  }
}

/// A replay's stage.
enum Stage {
  /// The record's moves admitted an object a unit (A-722 part 4g: a replay's end admitted them whole, a walk of every
  /// object a push brought in one turn, and a restarted daemon recovering git/git's v2.0.0 spun past the watchdog).
  Moving {
    /// The moves admitted so far, in the record's order.
    admitted: Vec<Move>,
    /// The admission of the next under way.
    admitting: Option<Box<Admitting>>,
  },
  /// The pack whole, its waiting deltas resolved a delta a unit (`Reader::resolve_turn`), each admitted as it resolves.
  Resolving {
    /// Git's reader of the pack (boxed, as reading's is).
    reader: Box<Reader<'static, NoIndex>>,
    /// What the reading holds.
    admission: Admission,
  },
  /// Stepped 1-bit-per-object zero-indegree reachability scan over newly placed objects so replay
  /// recovers `Repository::whole_repo_reachable` deterministically from persisted `Record` v6 logs
  /// (retaining zero-indegree roots in `uncovered` across non-atomic multi-ref sibling records).
  Reachability {
    /// Scan state (boxed to keep `Stage` compact).
    scan: Box<slates_git::store::PushReachabilityScan>,
  },
  /// The push sealed and staged a unit at a time, once every object is in and the names compared.
  Sealing {
    /// The seal and stage under way (boxed: it is most of the stage's size).
    staging: Box<slates_git::store::Staging>,
  },
  /// The pack read a chunk at a time, each object admitted as it resolves where it lies in the push's own copy of the
  /// pack (B2: a replay holds the pack, not its objects inflated, until its staging puts what lands).
  Reading {
    /// Git's reader of the pack, holding the deltas still waiting (boxed: it is most of the stage's size).
    reader: Box<Reader<'static, NoIndex>>,
    /// What the reading holds, charged within the room the content store had as the replay began.
    admission: Admission,
    /// The pack's bytes read so far.
    read: usize,
  },
}

/// Where a replayed pack's objects go as they resolve, as a live push's intake site takes them (`git_push::intake`):
/// queued by their place in pack order with their holds, for the replay to admit after the reader's call; a delta's base
/// read back from the queue, else the push where it lies in its pack, else the repository; a thin pack's outside bases
/// from the repository.
struct Site<'s> {
  /// The objects this call resolved, by position, with their holds, their bytes in one buffer kept from call to call.
  queue: Queued,
  /// The push and the repository, read only.
  quarantined: Quarantined<'s>,
  /// The repository's objects as a thin pack's bases.
  outside: StoreBases<'s>,
}

impl Contents for Site<'_> {
  fn content(&self, at: usize, id: &ObjectId) -> Option<Cow<'_, [u8]>> {
    if let Some(content) = self.queue.content(at, id) {
      return Some(Cow::Borrowed(content));
    }
    self.quarantined.content(at, id)
  }
}

impl Keep for Site<'_> {
  fn keep(
    &mut self,
    at: usize,
    object: ObjectRef<'_>,
    hold: Hold,
    admission: &mut Admission,
  ) -> Result<(), unpack::Refusal> {
    self
      .queue
      .keep(at, object, hold)
      .map_err(|(refused, hold)| {
        admission.release(hold);
        refused
      })
  }

  fn release(&mut self, hold: Hold, admission: &mut Admission) {
    admission.release(hold);
  }
}

impl Outside for Site<'_> {
  fn object(&self, id: &ObjectId) -> Option<(Kind, &[u8])> {
    self.outside.object(id)
  }
}

/// What a turn of a git record's replay left.
pub(crate) enum Stepped {
  /// More turns remain.
  More(Box<GitReplay>),
  /// The pack's bytes from this offset are not held by the pieces read from the node's store: its caller fills them
  /// (`StorePacks::fill`, awaited off the step) and steps again.
  Wants(Box<GitReplay>, u64),
  /// The record is replayed.
  Done,
}

/// What one unit of a replay left.
enum UnitDone {
  /// Another unit is due.
  Next,
  /// The push is sealed and staged: the record's moves to commit.
  Moved(Vec<Move>),
  /// The pack's bytes from this offset are wanted from the node's store ([`Stepped::Wants`]).
  Wants(u64),
}

/// How much a turn may take: its deadline on the shard's clock, and the pack's bytes one read takes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Turn {
  /// The shard's monotonic nanosecond past which the turn ends, once it has taken a unit.
  pub(crate) deadline_ns: u64,
  /// The pack's bytes a read takes at most.
  pub(crate) chunk: usize,
}

/// Whether a replay of the record `bytes` is stepped (module docs): a version-5 record naming a pack.
pub(crate) fn stepped(bytes: &[u8], format: ObjectFormat) -> bool {
  !super::owed::is_owed(bytes)
    && !super::lfs_record::is_lfs(bytes)
    && Record::decode(bytes, format).is_ok_and(|record| record.packed.is_some())
}

impl GitReplay {
  /// The replay of the record `bytes` begun (module docs): decoded once, its deepest chain carried, its pack's reader made
  /// with the room the content store has now.
  pub(crate) fn begin(
    content: &ContentStore,
    format: ObjectFormat,
    bytes: &[u8],
  ) -> Result<Box<Self>, ReplayRefused> {
    let record = Record::decode(bytes, format).map_err(ReplayRefused::Record)?;
    let (names, named) = match record.named {
      Some((identity, count)) => (
        super::record_names::names_from_content(content, &identity, count)
          .map_err(ReplayRefused::Names)?,
        Some(identity),
      ),
      None => (Vec::new(), None),
    };
    let mut push = Push::new(format);
    push.carried(record.deepest);
    // Its pack is put again as it is read, each window a landed push let go brought back, so its objects read where they
    // lie (main's order of 2026-11-26, C3).
    push.bringing_back();
    // The pack is read from the content store by its identity, a window at a time (A-722's record v4, version 5).
    Ok(Box::new(Self {
      push,
      remade: RecordWriter::default(),
      names,
      named,
      packed: record.packed,
      pack_hold_owed: false,
      queue_bytes: Vec::new(),
      moves: record.moves,
      bases: record.bases,
      stage: Stage::Reading {
        reader: Box::new(Reader::new(format, &NO_INDEX)),
        admission: Admission::new(content.room()),
        read: 0,
      },
    }))
  }

  /// One turn of the replay (module docs): a unit at least, then units until `turn`'s deadline. Refused, what the push
  /// held is given back.
  pub(crate) fn step(
    mut self: Box<Self>,
    (content, store): (&mut ContentStore, &mut GitStore),
    (turn, now): (Turn, &mut dyn FnMut() -> u64),
    pieces: Option<&super::store_packs::StorePacks>,
  ) -> Result<Stepped, ReplayRefused> {
    // A pack read from the node's store a piece at a time is named in the content store only once the staging puts it,
    // where nothing names it yet: its hold for the record is taken then ([`GitReplay::pack_hold_owed`]).
    let streamed = self
      .packed
      .filter(|(identity, _)| pieces.is_some() && !content.contains(identity));
    if streamed.is_some() {
      self.pack_hold_owed = true;
    }
    let held = self
      .named
      .take()
      .into_iter()
      .chain(self.packed.map(|(identity, _)| identity))
      .filter(|identity| streamed.is_none_or(|(pack, _)| pack != *identity));
    for identity in held.collect::<Vec<_>>() {
      // The region's own hold (this shard its home) is not the record's (`super::replay_push`'s rule).
      if content.holders(&identity) <= super::homes::region_holds_here(&identity)
        && let Err(refused) = content.hold(&identity)
      {
        return Err(ReplayRefused::Git(GitRefused::Object(
          PushRefused::Content(refused),
        )));
      }
    }
    loop {
      match self.unit((content, store), turn.chunk, pieces) {
        Ok(UnitDone::Next) => {}
        Ok(UnitDone::Moved(moves)) => {
          return self.finish(content, store, moves).map(|()| Stepped::Done);
        }
        Ok(UnitDone::Wants(offset)) => return Ok(Stepped::Wants(self, offset)),
        Err(refused) => return Err(self.abandon(content).err().unwrap_or(refused)),
      }
      if now() >= turn.deadline_ns {
        return Ok(Stepped::More(self));
      }
    }
  }

  /// One unit: a chunk of the pack read (the pack ended into its objects once whole), one object admitted (the names
  /// compared and the seal begun after the last), or one unit of the seal. Whether the push is sealed and staged.
  fn unit(
    &mut self,
    (content, store): (&mut ContentStore, &mut GitStore),
    chunk: usize,
    pieces: Option<&super::store_packs::StorePacks>,
  ) -> Result<UnitDone, ReplayRefused> {
    let stage = core::mem::replace(
      &mut self.stage,
      Stage::Moving {
        admitted: Vec::new(),
        admitting: None,
      },
    );
    let (stage, done) = match stage {
      Stage::Reading {
        mut reader,
        mut admission,
        read,
      } => {
        // A version-4 record's pack is read a window at a time from the store, where the record names it; one the
        // content store holds none of, from the pieces read from the node's store (C2), its caller filling the next.
        let mut stored = None;
        let piece: &[u8] = match self.packed {
          Some((identity, len)) => {
            let offset = u64::try_from(read).unwrap_or(u64::MAX);
            let from_pieces = pieces.filter(|_| !content.holds_whole(&identity));
            stored = match from_pieces {
              Some(pieces) => {
                slates_git::store::packed::PackSource::piece(pieces, &identity, len, offset)
              }
              None => {
                slates_git::store::packed::PackSource::piece(&*content, &identity, len, offset)
              }
            };
            match &stored {
              Some(window) => window.get(..chunk.max(1)).unwrap_or(window),
              None if offset >= len => &[],
              None if from_pieces.is_some() => {
                drop(stored);
                self.stage = Stage::Reading {
                  reader,
                  admission,
                  read,
                };
                return Ok(UnitDone::Wants(offset));
              }
              // A pack the content store holds but not whole, a window of it let go (goal 93 item 2b), with no pieces
              // read for it: neither the node's store nor the region's homes gave it (`changeset_read_for_rebuild`,
              // `names_fetched_for_rebuild`), so the replay cannot read it. Unlanded, typed; never a pack cut short,
              // which it is not (GAPS (d): a holder's replica refused `Truncated` about 8,000 times in one fleet test).
              None if !content.holds_whole(&identity) => return Err(ReplayRefused::Unlanded),
              None => {
                return Err(ReplayRefused::Pack(unpack::Refusal::Truncated {
                  at: offset,
                }));
              }
            }
          }
          // A record that names no pack brought no object: nothing to read.
          None => &[],
        };
        let (took, queue) = {
          let reused = core::mem::take(&mut self.queue_bytes);
          let mut site = self.site((content, store), reused);
          let took = reader
            .read_into(piece, &mut admission, &mut site)
            .map_err(ReplayRefused::Pack)?;
          (took, site.queue)
        };
        // What the reader took, at most a turn's chunk, copied out before the content store is lent to the push's put.
        let taken = piece.get(..took).unwrap_or_default().to_vec();
        let piece_was_empty = piece.is_empty();
        drop(stored);
        self.push.extend_pack(content, &taken).map_err(|refused| {
          ReplayRefused::Git(GitRefused::Object(PushRefused::Content(refused)))
        })?;
        self.admit_queued((content, store), queue, &mut admission)?;
        if reader.is_whole() {
          (Stage::Resolving { reader, admission }, None)
        } else if piece_was_empty || took == 0 {
          // No more to give it: ended, a pack cut short refused by its end.
          let reused = core::mem::take(&mut self.queue_bytes);
          let mut site = self.site((content, store), reused);
          reader
            .finish_into(&mut admission, &mut site)
            .map_err(ReplayRefused::Pack)?;
          return Err(ReplayRefused::Pack(unpack::Refusal::Truncated { at: 0 }));
        } else {
          let read = read.saturating_add(took);
          (
            Stage::Reading {
              reader,
              admission,
              read,
            },
            None,
          )
        }
      }
      Stage::Resolving {
        mut reader,
        mut admission,
      } => {
        let mut still = Still;
        let quantum = slates_git::store::hook_view::Quantum {
          clock: &mut still,
          ns: 0,
        };
        let (resolved, queue) = {
          let reused = core::mem::take(&mut self.queue_bytes);
          let mut site = self.site((content, store), reused);
          let resolved = reader
            .resolve_turn(&mut admission, &mut site, quantum)
            .map_err(ReplayRefused::Pack)?;
          (resolved, site.queue)
        };
        self.admit_queued((content, store), queue, &mut admission)?;
        if !resolved {
          self.stage = Stage::Resolving { reader, admission };
          return Ok(UnitDone::Next);
        }
        let (kept, queue) = {
          let reused = core::mem::take(&mut self.queue_bytes);
          let mut site = self.site((content, store), reused);
          let kept = reader
            .finish_into(&mut admission, &mut site)
            .map_err(ReplayRefused::Pack)?;
          (kept, site.queue)
        };
        self
          .push
          .note_external_ref_deltas(kept.has_external_ref_deltas);
        self.admit_queued((content, store), queue, &mut admission)?;
        if !names_alike(content, store, &self.remade, &self.names) {
          return Err(ReplayRefused::Diverged);
        }
        if store.repository.can_be_whole_repo_reachable() && self.push.has_placed() {
          let scan = self.push.reachability_scan(content.room());
          (
            Stage::Reachability {
              scan: Box::new(scan),
            },
            None,
          )
        } else {
          (self.begin_sealing(content, store)?, None)
        }
      }
      Stage::Reachability { mut scan } => {
        let outside = slates_git::store::IndexBases {
          repository: &store.repository,
          store: content,
        };
        let next = match scan.step(&self.push, content, &outside) {
          Some(reachability) => {
            self.push.set_reachability(reachability);
            self.begin_sealing(content, store)?
          }
          None => Stage::Reachability { scan },
        };
        (next, None)
      }
      Stage::Sealing { mut staging } => {
        let mut still = Still;
        let quantum = slates_git::store::hook_view::Quantum {
          clock: &mut still,
          ns: 0,
        };
        let staged = store
          .repository
          .stage_turn(content, &mut self.push, &mut staging, quantum)
          .map_err(|refused| ReplayRefused::Git(GitRefused::Store(refused)))?;
        if staged {
          self.pack_held_for_the_record(content)?;
          (
            Stage::Moving {
              admitted: Vec::new(),
              admitting: None,
            },
            None,
          )
        } else {
          (Stage::Sealing { staging }, None)
        }
      }
      Stage::Moving {
        mut admitted,
        admitting,
      } => {
        let admitting = self.move_unit(&*content, &*store, &mut admitted, admitting)?;
        if admitting.is_none() && admitted.len() >= self.moves.len() {
          (
            Stage::Moving {
              admitted: Vec::new(),
              admitting: None,
            },
            Some(admitted),
          )
        } else {
          (
            Stage::Moving {
              admitted,
              admitting,
            },
            None,
          )
        }
      }
    };
    self.stage = stage;
    Ok(done.map_or(UnitDone::Next, UnitDone::Moved))
  }

  /// Begins [`Stage::Sealing`] for `self.push`.
  fn begin_sealing(
    &mut self,
    content: &mut ContentStore,
    store: &GitStore,
  ) -> Result<Stage, ReplayRefused> {
    let staging = store
      .repository
      .sealing(content, &mut self.push)
      .map_err(|refused| ReplayRefused::Git(GitRefused::Store(refused)))?;
    Ok(Stage::Sealing {
      staging: Box::new(staging),
    })
  }

  /// The record's hold on its pack where it is owed ([`GitReplay::pack_hold_owed`]): taken once the staging has put the
  /// pack read from the node's store, as a replay of a pack held takes it at its first turn.
  fn pack_held_for_the_record(&mut self, content: &mut ContentStore) -> Result<(), ReplayRefused> {
    let Some((identity, _)) = self.packed.filter(|_| self.pack_hold_owed) else {
      return Ok(());
    };
    content
      .hold(&identity)
      .map_err(|refused| ReplayRefused::Git(GitRefused::Object(PushRefused::Content(refused))))?;
    self.pack_hold_owed = false;
    Ok(())
  }

  /// The site the reader hands its objects to this call ([`Site`]): the push and the repository read only.
  fn site<'s>(
    &'s self,
    (content, store): (&'s ContentStore, &'s GitStore),
    reused: Vec<u8>,
  ) -> Site<'s> {
    Site {
      queue: Queued::reusing(reused),
      quarantined: Quarantined::new(Some(&self.push), content, (&store.repository, None)),
      outside: StoreBases(slates_git::store::views::IndexedObjects::new(
        &store.repository,
        content,
        content.room(),
      )),
    }
  }

  /// Admits `queue`, what a call of the reader resolved, each where it lies in the push's pack as a live push admits
  /// it (`admit_object` with its offset): its bytes named and checked, then kept only as read lately; each hold given
  /// back to the reading's `admission`.
  fn admit_queued(
    &mut self,
    (content, store): (&mut ContentStore, &GitStore),
    queue: Queued,
    admission: &mut Admission,
  ) -> Result<(), ReplayRefused> {
    let (objects, bytes) = queue.into_parts();
    let admitted = self.admit_each((content, store), (objects, &bytes), admission);
    self.queue_bytes = bytes;
    admitted
  }

  /// [`GitReplay::admit_queued`]'s objects, their bytes in `bytes`, each hold given back as its object is admitted.
  fn admit_each(
    &mut self,
    (content, store): (&mut ContentStore, &GitStore),
    (objects, bytes): (Vec<(slates_git::unpack::QueuedObject, Hold)>, &[u8]),
    admission: &mut Admission,
  ) -> Result<(), ReplayRefused> {
    for (queued, hold) in objects {
      let object = queued.object(bytes);
      let incoming = Incoming {
        kind: object.kind,
        claimed: Some(object.id),
        content: object.content,
        depth: object.chain.as_ref().map_or(0, |chain| chain.depth),
      };
      admit_object(
        content,
        store,
        (&mut self.push, &mut self.remade),
        (incoming, Some(object.offset), super::Named::ByReader),
      )
      .map_err(ReplayRefused::Git)?;
      self
        .push
        .keep_read_lent(object.offset, object.kind, object.content);
      admission.release(hold);
    }
    // What its reads keep lately widened for the chains it carries now, within the content store's room, as a live
    // push's is within the shard's.
    let _ = self.push.widen_reading(&mut Admission::new(content.room()));
    Ok(())
  }

  /// The replay's end once the push is sealed and staged: the moves and the commit, as [`super::replay_push`] ends;
  /// what the push held given back after.
  fn finish(
    mut self: Box<Self>,
    content: &mut ContentStore,
    store: &mut GitStore,
    moves: Vec<Move>,
  ) -> Result<(), ReplayRefused> {
    let ended = self.end(content, store, moves);
    // A committed push holds nothing, so this gives back only what a refused end held.
    let given = self.abandon(content);
    ended?;
    given?;
    Ok(())
  }

  /// One unit of the moves' admission: a unit of the admission under way, the move it admitted kept; or the next
  /// recorded move's admission begun (a delete or base-skipped create admitted at once, since
  /// [`GitReplay::end`] applies the recorded `self.bases` via [`based_moves`]).
  fn move_unit(
    &self,
    content: &ContentStore,
    store: &GitStore,
    admitted: &mut Vec<Move>,
    admitting: Option<Box<Admitting>>,
  ) -> Result<Option<Box<Admitting>>, ReplayRefused> {
    let refused = |refused| ReplayRefused::Git(GitRefused::Store(refused));
    if let Some(mut under_way) = admitting {
      let mut still = Still;
      let quantum = slates_git::store::hook_view::Quantum {
        clock: &mut still,
        ns: 0,
      };
      if !store
        .repository
        .admit_turn(content, &self.push, &mut under_way, quantum)
        .map_err(refused)?
      {
        return Ok(Some(under_way));
      }
      if let Some(admission) = under_way.admitted() {
        admitted.push(admission);
      }
      return Ok(None);
    }
    let Some(&(green, _, head)) = self.moves.get(admitted.len()) else {
      return Ok(None);
    };
    match head {
      Some(to) => {
        let mut begun = store
          .repository
          .admitting_for_replay(content, &self.push, green, to)
          .map_err(refused)?;
        if let Some(admission) = begun.admitted() {
          admitted.push(admission);
          return Ok(None);
        }
        Ok(Some(Box::new(begun)))
      }
      None => {
        let deleted = store
          .repository
          .admit(content, &self.push, green, None)
          .map_err(refused)?;
        admitted.push(deleted);
        Ok(None)
      }
    }
  }

  /// [`GitReplay::finish`]'s steps: validates and installs recorded A-850 bases (including
  /// intra-record prior moves via [`based_moves`]), then commits the admitted moves.
  fn end(
    &mut self,
    content: &mut ContentStore,
    store: &mut GitStore,
    moves: Vec<Move>,
  ) -> Result<(), ReplayRefused> {
    let moves =
      based_moves(content, store, &self.push, (moves, &self.bases)).map_err(ReplayRefused::Git)?;
    commit_moves(content, store, &mut self.push, (&moves, &self.moves)).map_err(ReplayRefused::Git)
  }

  /// Gives back what the replay's push holds.
  pub(crate) fn abandon(
    mut self: Box<Self>,
    content: &mut ContentStore,
  ) -> Result<(), ReplayRefused> {
    let stage = core::mem::replace(
      &mut self.stage,
      Stage::Moving {
        admitted: Vec::new(),
        admitting: None,
      },
    );
    let staged = match stage {
      Stage::Sealing { staging } => staging
        .abandon(content)
        .map_err(|refused| ReplayRefused::Git(GitRefused::Store(refused))),
      _ => Ok(()),
    };
    let given = self
      .push
      .abandon(content)
      .map_err(|refused| ReplayRefused::Git(GitRefused::Object(PushRefused::Content(refused))));
    staged.and(given)
  }
}
