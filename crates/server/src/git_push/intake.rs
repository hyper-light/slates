//! A push's pack read straight into its quarantine (A-719 part 3; §4.17.1 "A push's intake", rule 1):
//! the session's site while it reads and checks the pack.
//!
//! **Read, then admitted.** A session call reads the repository's index and the quarantine as they
//! stand, read only, and the pack reader hands this site each object as it resolves, with the hold
//! its bytes took on the push's admission ([`Intake`]); the site queues it. Once the call returns,
//! the driver admits the queue to the quarantine on the shard's state ([`admit_queued`]) and gives
//! each hold back, so a push holds at most what one call of the client's bytes resolved, never its
//! whole pack. A delta's base is read back from the queue or from the quarantine; a thin pack's
//! from the repository's index.
//!
//! **Checked from the quarantine** ([`Quarantined`]): the pack's checks and a verdict read each object's bytes back by
//! name, where it lies in the push's pack (main's ruling B part 2: the pack is kept as the client sent it, its objects
//! never inflated beside it). A read that meets a let-go window (a thin pack's REF_DELTA against the repository's
//! object, whose window a landed pack's let-go gave back) answers none with the window noted, on the repository for the
//! push's driver to bring back and on the quarantine for its reader to stop at ([`Contents::content_away`]; goal 93
//! item 2b, precondition B1 of the landed let-go's lift, main's order of 2026-11-26).

use std::borrow::Cow;
use std::cell::Cell;

use slates_git::away::Waits;
use slates_git::object_name::{Kind, ObjectId};
use slates_git::receive::Repository;
use slates_git::store::views::IndexedObjects;
use slates_git::store::{IndexBases, Push, Repository as GitRepository, packed};
use slates_git::unpack::{self, Contents, Keep, ObjectRef, Queued};
use slates_git::{Admission, Hold};
use slates_vcs::ContentStore;

use crate::state::ShardState;
use crate::vcs_store::{GitPush, GitRefused};

/// The session's site while it reads a pack into the quarantine (the module docs).
pub(super) struct Intake<'s> {
  /// The repository's index, as a thin pack's bases and a push of deletes' checks read it.
  pub(super) indexed: IndexedObjects<'s>,
  /// The quarantine as it stood when the call began.
  pub(super) quarantined: Quarantined<'s>,
  /// The objects resolved by this call, by position, with their holds, for the driver to admit: their bytes copied into
  /// one buffer the push keeps from call to call, never a buffer an object (main 01a20182's ruling of 2026-11-28
  /// 01:23).
  pub(super) queue: Queued,
}

impl Repository for Intake<'_> {
  fn object(&self, id: &ObjectId) -> Option<(Kind, &[u8])> {
    self.indexed.object(id)
  }

  fn holds(&self, id: &ObjectId) -> bool {
    self.indexed.holds(id)
  }

  fn kind(&self, id: &ObjectId) -> Option<Kind> {
    self.indexed.kind(id)
  }

  fn away(&self) -> Option<u64> {
    Repository::away(&self.indexed)
  }
}

impl Contents for Intake<'_> {
  fn content(&self, at: usize, id: &ObjectId) -> Option<Cow<'_, [u8]>> {
    if let Some(content) = self.queue.content(at, id) {
      return Some(Cow::Borrowed(content));
    }
    self.quarantined.content(at, id)
  }

  fn content_away(&self) -> Option<u64> {
    self.quarantined.content_away()
  }

  fn pushed_meta(&self, at: usize, id: &ObjectId) -> Option<unpack::PushedMeta<'_>> {
    self.quarantined.pushed_meta(at, id)
  }
}

impl Keep for Intake<'_> {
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

/// A push's quarantine, read only: the objects admitted so far, their bytes from the store.
pub(crate) struct Quarantined<'s> {
  /// The quarantine.
  pub(crate) push: Option<&'s Push>,
  /// The store its objects are in.
  pub(crate) store: &'s ContentStore,
  /// The repository, whose index holds the objects a pack resends that the quarantine passed over (A-753).
  repository: &'s GitRepository,
  /// The let-go, by the store's number for it, of the window the last read to answer none met
  /// ([`Contents::content_away`]).
  away: Cell<Option<u64>>,
  /// Its owner's own slot for that window (a push's, `slates_git::away::Waits`); none for an owner that reads the
  /// repository's (a replay).
  notes: Option<&'s Waits>,
}

impl<'s> Quarantined<'s> {
  /// The quarantine `push` (none before its first object) over `repository`'s objects in `store`, read only, the
  /// let-go windows its reads meet noted in `notes`, its owner's own slot, where it has one, else on the repository's.
  pub(crate) fn new(
    push: Option<&'s Push>,
    store: &'s ContentStore,
    (repository, notes): (&'s GitRepository, Option<&'s Waits>),
  ) -> Self {
    Self {
      push,
      store,
      repository,
      away: Cell::new(None),
      notes,
    }
  }

  /// `waited`, the let-go window a read met, noted for its owner's driver to bring back (its own slot, else the
  /// repository's: one slot, never both) and here, by its let-go's number, for the reader to stop at.
  fn noted(&self, waited: Option<packed::Waited>) {
    if let Some(waited) = waited {
      match self.notes {
        Some(waits) => waits.note(waited),
        None => self.repository.wait_for(waited),
      }
      self.away.set(
        self
          .store
          .away_number(&waited.pack, waited.len, waited.offset),
      );
    }
  }
}

impl Contents for Quarantined<'_> {
  fn content(&self, _at: usize, id: &ObjectId) -> Option<Cow<'_, [u8]>> {
    self.away.set(None);
    // The push's object is read where it is: in the store, lent with no copy where it is one window there (A-727 a1), or
    // where it lies in the push's pack (`Push::pack_bytes`, main's ruling B part 2, covering objects passed over by the
    // quarantine because the repository already indexed them so in-RAM pack/recent reads never hit let-go seed windows),
    // a REF_DELTA's base outside the push read from the index.
    if let Some(push) = self.push {
      let outside = IndexBases {
        repository: self.repository,
        store: self.store,
      };
      if let Some(read) = push.pack_bytes(self.store, &outside, id) {
        return read.map_err(|refused| self.noted(refused.waited())).ok();
      }
    }
    // An object the repository indexed already and not carried in this push's pack is read back from the index (A-753).
    let (_, stored, len) = self.repository.stored(self.store, id)?;
    self
      .repository
      .read_stored_waited(self.store, &stored, len)
      .map_err(|waited| self.noted(waited))
      .ok()
  }

  fn content_away(&self) -> Option<u64> {
    self.away.get()
  }

  fn pushed_meta(&self, _at: usize, id: &ObjectId) -> Option<unpack::PushedMeta<'_>> {
    self.push.and_then(|push| push.pushed_meta(id))
  }
}

/// Admits `settled`, pre-verified objects settled from a multi-shard compute batch, to
/// `quarantine` without re-hashing on the owner shard, then releases every hold back to `admission`.
pub(super) fn admit_settled(
  state: &mut ShardState,
  quarantine: &mut GitPush,
  settled: Vec<slates_git::receive::SettledObject>,
  admission: &mut Admission,
) -> Result<(), GitRefused> {
  let mut objects = Vec::with_capacity(settled.len());
  let mut holds = Vec::with_capacity(settled.len());
  for item in settled {
    objects.push((item.placed, item.content));
    holds.push(item.hold);
  }
  let admitted = quarantine.admit_precomputed_all(state, objects);
  for hold in holds {
    admission.release(hold);
  }
  admitted
}

/// Admits `queue`, the objects a session call resolved, to `quarantine` on the shard's state, each held where it lies in
/// the push's pack ([`GitPush::admit_placed_all`]), then gives each one's hold back to `admission` (the module docs):
/// what it came to, and the queue's buffer, for the push's next call. Refused at the first object the store does not
/// admit; every hold is given back whatever the outcome.
pub(super) fn admit_queued(
  state: &mut ShardState,
  quarantine: &mut GitPush,
  queue: Queued,
  admission: &mut Admission,
) -> (Result<(), GitRefused>, Vec<u8>) {
  let (objects, bytes) = queue.into_parts();
  let admitted = quarantine.admit_placed_all(state, (&objects, &bytes));
  for (_, hold) in objects {
    admission.release(hold);
  }
  // What the push's reads keep lately widened for the chains it carries now, within what the shard grants.
  quarantine.widen_reading(state);
  (admitted, bytes)
}

/// Gives back every hold `queue` keeps, its objects not admitted: its buffer, for the push's next call.
pub(super) fn released(queue: Queued, admission: &mut Admission) -> Vec<u8> {
  let (objects, bytes) = queue.into_parts();
  for (_, hold) in objects {
    admission.release(hold);
  }
  bytes
}

#[cfg(test)]
mod tests {
  use super::*;
  use slates_git::object_name::ObjectFormat;
  use slates_git::store::packed::Waited;
  use slates_vcs::ContentId;

  /// Shape: small in-memory content store budget for intake unit tests.
  const TEST_BUDGET: u64 = 1 << 20;
  /// Shape: small window size for intake unit tests.
  const TEST_WINDOW: usize = 4096;
  /// Shape: synthetic pack length for stale wait tests.
  const STALE_PACK_LEN: u64 = 128;
  /// Shape: synthetic byte offset for stale wait tests.
  const STALE_WAIT_OFFSET: u64 = 16;
  /// Format: synthetic 20-byte SHA-1 object id absent from the empty test repository.
  const MISSING_SHA1_BYTES: [u8; 20] = [0x5a; 20];

  /// Plants a stale let-go window wait on `repository`.
  fn plant_stale_wait(repository: &GitRepository) {
    repository.wait_for(Waited {
      pack: ContentId::of(b"stale-pack"),
      len: STALE_PACK_LEN,
      offset: STALE_WAIT_OFFSET,
    });
  }

  /// §4.17.2 (push intake let-go wait hygiene): do plant a stale let-go window wait on the
  /// repository and call `IndexedObjects::kind`, `Intake::kind`, and `IndexedObjects::object` for
  /// a missing object. Expect: each lookup reports `Repository::away == None` instead of
  /// inheriting an earlier repository-level wait.
  #[test]
  fn kind_and_object_clear_stale_waiting_window() {
    let store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let repository = GitRepository::new(ObjectFormat::Sha1);
    let missing = ObjectId::from_bytes(ObjectFormat::Sha1, &MISSING_SHA1_BYTES).unwrap();
    let waits = Waits::default();

    let indexed = IndexedObjects::new(&repository, &store, u64::MAX).noting(&waits);
    plant_stale_wait(&repository);
    assert_eq!(
      (indexed.kind(&missing), Repository::away(&indexed)),
      (None, None)
    );
    assert_eq!(
      (indexed.object(&missing), Repository::away(&indexed)),
      (None, None)
    );
    assert_eq!(waits.take(), None);

    let intake = Intake {
      indexed: IndexedObjects::new(&repository, &store, u64::MAX).noting(&waits),
      quarantined: Quarantined::new(None, &store, (&repository, Some(&waits))),
      queue: Queued::default(),
    };
    plant_stale_wait(&repository);
    assert_eq!(
      (intake.kind(&missing), Repository::away(&intake)),
      (None, None)
    );
    assert_eq!(waits.take(), None);
  }
}
