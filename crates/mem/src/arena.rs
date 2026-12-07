//! The chunk arena: buddy allocation over one shard's locked regions, addressing bytes by
//! (region, offset, length) and never by a raw pointer that leaves the owning shard's frame
//! (§4.2, `ChunkArena`).
//!
//! Regions are added as the reserve provides them (mapped, pre-faulted, locked in priority
//! order); allocation tries each region's buddy tree in order and refuses with
//! `ArenaExhausted` naming the largest free extent when none fits, so the caller can grow or
//! refuse in turn. Nothing here reaches the system allocator after the region set is built
//! (AC-0.4); a region's buddy state is allocated once when the region is added.
//!
//! **Regions by id, and growth (A-98).** A region is held under a `u16` id that an extent carries and a recovery
//! image names, so a region may be added under a chosen id ([`ChunkArena::add_region_at`]) and removed once wholly
//! free ([`ChunkArena::remove_region`]) without renaming any other block. An arena may own an [`ExtentSource`]: the
//! shared pool a shard's arena grows from when its budget would refuse ([`ChunkArena::grow`]), and returns an extent
//! to once the extent is wholly free. Allocation tries the held regions in the order they were added.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::buddy::{Block, Buddy};
use crate::error::{ExtentRefusal, MemError};
use crate::region::Region;

/// The identities handed to arenas so far in this process: an extent carries its arena's, so a free into
/// another arena is refused (AUD-29-10). Taken once per arena, on a cold path.
static ARENAS: AtomicU64 = AtomicU64::new(0);

/// An extent within a region, as the arena that allocated it issued it. Only this crate constructs one,
/// and a free is accepted only from the issuing arena for the live allocation it names (AUD-29-10).
///
/// ```compile_fail
/// let forged = slates_mem::arena::Extent { region: 0, offset: 1, len: 4095 };
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Extent {
  arena: u64,
  region: u16,
  block: Block,
}

impl Extent {
  /// The region's index within the arena.
  pub const fn region(&self) -> u16 {
    self.region
  }

  /// Byte offset within the region.
  pub const fn offset(&self) -> usize {
    self.block.offset()
  }

  /// Length in bytes (the allocated block, which may exceed what was asked).
  pub const fn len(&self) -> usize {
    self.block.len()
  }

  /// Whether the extent is empty (never: an extent holds at least one granule).
  pub const fn is_empty(&self) -> bool {
    self.block.is_empty()
  }
}

#[derive(Debug)]
struct Slot {
  /// The region's id: the extent id its blocks are named by.
  id: u16,
  region: Region,
  buddy: Buddy,
  /// The ranges freed and zeroed in place since the idle purge last ran here: resident pages no allocation holds, which
  /// the purge gives back (A-105). A scrubbing free records its block; an allocation or a claim takes its block out; the
  /// purge drains the set. So it holds only free bytes, the purge touches only what was freed, and a block given back
  /// unscrubbed (a recovery's, whose bytes may be claimed again) is never in it.
  dirty: crate::ranges::UnitSet,
  /// Each block's owner by its head's granule ([`Owner::code`], zero where no block begins), made with the region so a
  /// block's allocation and free make no system allocation (the arena's hot path makes none).
  heads: Vec<u8>,
  /// The bytes each block's owner asked for, by its head's granule.
  asked: Vec<u32>,
}

/// Zeroes the `len` bytes at `offset` of a block just returned to the free lists (A-99: zero on free, as Linux's
/// `init_on_free=1` hardening does for the page allocator). A freed block that held a file's plaintext, a deleted
/// file's or a block a seal moved out of an image, would otherwise keep it in RAM until reused. A block whose free is
/// deferred keeps its bytes until the commit that releases it: the recovery image may still read them.
/// A block released (now, or a deferred one at last): zeroed in place, and unlocked when it was locked (A-99: zero on
/// free, as Linux's `init_on_free=1` hardening does for the page allocator). A locked block is zeroed while still
/// locked, so its plaintext never reaches swap. Its pages stay resident, ready for the next allocation; an idle arena
/// gives them back ([`ChunkArena::purge`], A-105).
fn release_block(region: &mut Region, offset: usize, len: usize, locked: bool) {
  scrub(region, offset, len);
  if locked {
    region.unlock_range(offset, len);
  }
}

fn scrub(region: &mut Region, offset: usize, len: usize) {
  if let Some(bytes) = offset
    .checked_add(len)
    .and_then(|end| region.bytes_mut().get_mut(offset..end))
  {
    bytes.fill(0);
  }
}

/// Where an arena's further regions come from (A-98): a pool of extents shared with other arenas, each handed out
/// to one arena at a time under a stable id.
pub trait ExtentSource: Send {
  /// One more extent for this arena, with the id its blocks are named by, or `None` when the pool has none free.
  /// `want` is the mapping size that can supply the arena's missing capacity in one buddy region (A-848).
  /// A source with several sizes hands out the smallest mapping that covers it, or its largest available.
  fn claim(&mut self, want: usize) -> Option<(u16, Region)>;
  /// Returns extent `id`, wholly free, to the pool.
  fn release(&mut self, id: u16, region: Region);
  /// Claims the pool took but could not hand out (the OS refused to map the extent), so far: a claim refused this
  /// way is counted here rather than lost.
  fn refused(&self) -> u64;
  /// The bytes of free extents this source could still hand out now, as an arena would hold them: what an admission
  /// may count on beyond the arena's own capacity. A snapshot: another arena may claim them first.
  fn available(&self) -> usize;
  /// Lets this source hand out the extents a pressure hold has withheld, as well as free ones, while `open` (§4.2,
  /// admission.md §5.5: a takeover's recovery runs past the hold, which never revokes a committed claim). A source
  /// with no hold has nothing to open.
  fn open_hold(&mut self, _open: bool) {}
  /// Posts the bytes this arena was refused for want of free extents, 0 once it grew by what it lacked (A-853, the
  /// share cap): a source shared with other arenas tells them, so one holding more than its demand gives back. A
  /// source with no other arena has no one to tell.
  fn want(&mut self, _bytes: usize) {}
  /// The bytes of free extents this source cannot hand out yet but will once work already under way ends: an extent
  /// given back and being made again (A-789, Windows: its section closed so its commit returns, then made and held
  /// again by the anchor). Not in [`ExtentSource::available`]; an admission short of room that these would cover
  /// waits for them rather than being refused. A source whose extents are always ready has none.
  fn pending(&self) -> usize {
    0
  }
}

/// Who holds an arena's block (goal 93; main 01a20182's order of 2026-11-23 on arena-13: 373 MB of the content arena
/// allocated with no gauge naming its owner). Every allocation names one, so the owners' held bytes and the deferred
/// bytes sum to the arena's allocated bytes by construction ([`ChunkArena::owned`]): an owner missing from the gauges
/// shows as a gap, never as a wrong figure. The arena's callers, all of them: a volume's file content and a
/// repository's windows through `slates_vfs`'s chunk store, and the content hold's bytes (`slates_cluster`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Owner {
  /// A volume's file content (`slates_vfs::content::ChunkStore`, a volume's extents).
  Volume,
  /// A repository's windows (the server's `vcs_store::arena_windows`, through the same chunk store).
  VcsWindows,
  /// The content hold's bytes: inputs, replica checkpoints and manifests (`slates_cluster::content`).
  ContentHold,
}

impl Owner {
  /// Every owner, in the order [`ChunkArena::owned`] reports them.
  pub const ALL: [Owner; 3] = [Owner::Volume, Owner::VcsWindows, Owner::ContentHold];

  /// The owner's name in a gauge.
  pub fn name(self) -> &'static str {
    match self {
      Owner::Volume => "volume",
      Owner::VcsWindows => "vcs_windows",
      Owner::ContentHold => "content_hold",
    }
  }

  /// Its place in [`Owner::ALL`].
  fn index(self) -> usize {
    match self {
      Owner::Volume => 0,
      Owner::VcsWindows => 1,
      Owner::ContentHold => 2,
    }
  }

  /// Its code in a region's table of heads: its place plus one, zero meaning no block begins there.
  fn code(self) -> u8 {
    u8::try_from(self.index().saturating_add(1)).unwrap_or(u8::MAX)
  }

  /// The owner a code names.
  fn of_code(code: u8) -> Option<Owner> {
    Owner::ALL.get(usize::from(code).checked_sub(1)?).copied()
  }
}

/// What an owner holds in the arena: the bytes of its blocks, and the bytes it asked for, whose difference is what the
/// buddy's rounding to a power of two (and a trim's to a granule) costs it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Owned {
  /// The bytes of the blocks it holds.
  pub held: u64,
  /// The bytes it asked for.
  pub asked: u64,
}

/// The arena.
pub struct ChunkArena {
  /// This arena's identity, or `None` when the process has spent them (it then refuses every allocation).
  identity: Option<u64>,
  /// The held regions, dense: every walk of the regions (a publication's capture and commit, the capacity, the idle
  /// release) visits only these. Indexed by id instead, a daemon of N partitions kept up to 64 × N entries, mostly
  /// empty and each a few hundred bytes, and every barrier walked all of them: about 9 µs of a 49 µs unlink on an
  /// 18-partition Linux daemon (2026-10-06).
  slots: Vec<Slot>,
  /// Where each id's region is in [`ChunkArena::slots`]; `None` where the arena holds no region of that id. Its length
  /// is one past the highest id held.
  position: Vec<Option<usize>>,
  /// The held ids, in the order they were added: the order allocation tries them.
  order: Vec<u16>,
  granule: usize,
  allocated_bytes: usize,
  /// The pool this arena grows from, when it has one.
  source: Option<Box<dyn ExtentSource>>,
  /// The smallest free block an idle purge gives back to the OS ([`ChunkArena::discarding_from`]); `usize::MAX`, none.
  discard_from: usize,
  /// Bytes released and zeroed in place since the last complete purge: resident RAM no allocation holds.
  resident_free: usize,
  /// Growths from the pool that found its free room enough and claimed less ([`ChunkArena::make_room`]): another arena
  /// claimed an extent first, or one could not be added. Each refused its admission whole.
  room_lost: u64,
  /// Where an unfinished purge resumes: the region id and the byte within it.
  purge_cursor: Option<(u16, usize)>,
  /// Whether a recorded run may reach the discard size since the last walk began: set by a mark that made one
  /// (`UnitSet::run_reaches`), cleared as a walk begins. A purge with none owed and no walk under way walks nothing,
  /// so short runs kept recorded cost an idle shard nothing (main's ruling of 2026-11-25).
  purge_owed: bool,
  /// Allocations so far, monotone: a caller that sees it unchanged across an interval knows the arena was idle.
  allocations: u64,
  /// Bytes whose reusable mark an allocation cleared before handing them out (A-110, macOS), monotone: the counter a
  /// test of the give-back asserts moved, so a dead clearing path cannot pass as one that had nothing to clear.
  reused: u64,
  /// Whether recovery publications name this arena's blocks ([`ChunkArena::published`]): each region it adds then keeps
  /// its live heads from the start ([`Buddy::new_imaged`]), so no publication scans a region's state.
  published: bool,
  /// What each owner holds, in [`Owner::ALL`]'s order; each block's owner is in its region's table of heads.
  owned: [Owned; 3],
}

/// What one [`ChunkArena::purge`] call did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Purged {
  /// Bytes whose pages went back to the OS.
  pub bytes: usize,
  /// Whether more purge work remains: mid-walk, the next call resumes at the paused cursor; at a walk's end, a
  /// wrap-around walk from the start is owed because discardable frees arrived while the walk was paused (conservative:
  /// if those frees landed ahead of the cursor and were already given back, the wrap-around walk may revisit kept short
  /// runs once before settling).
  pub more: bool,
  /// Bytes of free runs this call left resident for being shorter than the discard size
  /// ([`ChunkArena::discarding_from`]): taken out of [`ChunkArena::resident_free_bytes`], yet in RAM until reused (the
  /// memory status's `content.purge_kept_short_bytes`, main 01a20182's ruling of 2026-11-23 on arena-12's 753 MiB).
  pub kept_short: usize,
  /// Runs this call walked: none where no recorded run reaches the discard size (main's ruling of 2026-11-25).
  pub visited: usize,
}

/// One resident free run `(first, reach)` of `slot` through the idle purge (A-105): taken out of the resident set and,
/// when it is at least `discard_from` bytes, given back to the OS. The bytes given back, and the bytes kept resident for
/// being shorter than that.
fn purge_run(
  slot: &mut Slot,
  (first, reach): (usize, usize),
  discard_from: usize,
) -> (usize, usize) {
  let len = reach.saturating_sub(first);
  // A range shorter than the discard size stays resident, keeping it costing less than faulting it back, and stays
  // recorded: a later free beside it joins it into a run a later purge gives back (goal 93, main's ruling of
  // 2026-11-25: taken out of the record, its pages were lost to every later purge and coalesce, a long-lived daemon's
  // free space left resident without bound).
  if len < discard_from {
    return (0, len);
  }
  slot.dirty.take(first, reach);
  if slot.region.discard(first, len) {
    (len, 0)
  } else {
    (0, 0)
  }
}

impl std::fmt::Debug for ChunkArena {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ChunkArena")
      .field("identity", &self.identity)
      .field("order", &self.order)
      .field("granule", &self.granule)
      .field("allocated_bytes", &self.allocated_bytes)
      .field("source", &self.source.is_some())
      .finish_non_exhaustive()
  }
}

impl ChunkArena {
  /// An arena whose blocks are multiples of `granule` bytes (the base page, from the profile).
  pub fn new(granule: usize) -> Self {
    // Checked, never wrapped: 2^64 arenas cannot be made in practice, but a spent space refuses by type.
    let identity = ARENAS
      .try_update(Ordering::Relaxed, Ordering::Relaxed, |taken| {
        taken.checked_add(1)
      })
      .ok()
      .and_then(|taken| taken.checked_add(1));
    Self {
      identity,
      slots: Vec::new(),
      position: Vec::new(),
      order: Vec::new(),
      granule: granule.max(1),
      allocated_bytes: 0,
      source: None,
      discard_from: usize::MAX,
      resident_free: 0,
      room_lost: 0,
      purge_cursor: None,
      purge_owed: false,
      allocations: 0,
      reused: 0,
      published: false,
      owned: [Owned::default(); 3],
    }
  }

  /// What `owner` holds now ([`Owner`]): its blocks' bytes and the bytes it asked for. The owners' held bytes and
  /// [`ChunkArena::deferred_bytes`] sum to [`ChunkArena::allocated_bytes`].
  pub fn owned(&self, owner: Owner) -> Owned {
    self.owned.get(owner.index()).copied().unwrap_or_default()
  }

  /// Records the block at `extent`'s head as `owner`'s, holding `held` bytes, asked for `asked`.
  fn record(&mut self, extent: Extent, owner: Owner, held: usize, asked: usize) {
    let granule = self.granule.max(1);
    if let Some(slot) = self.slot_mut(extent.region) {
      let at = extent.offset().checked_div(granule).unwrap_or(0);
      if let Some(code) = slot.heads.get_mut(at) {
        *code = owner.code();
      }
      if let Some(kept) = slot.asked.get_mut(at) {
        *kept = u32::try_from(asked).unwrap_or(u32::MAX);
      }
    }
    if let Some(total) = self.owned.get_mut(owner.index()) {
      total.held = total
        .held
        .saturating_add(u64::try_from(held).unwrap_or(u64::MAX));
      total.asked = total
        .asked
        .saturating_add(u64::try_from(asked).unwrap_or(u64::MAX));
    }
  }

  /// Takes the block whose head is at `offset` in `region`, `held` bytes, off its owner: freed or given back.
  fn forget(&mut self, region: u16, offset: usize, held: usize) {
    let granule = self.granule.max(1);
    let Some(slot) = self.slot_mut(region) else {
      return;
    };
    let at = offset.checked_div(granule).unwrap_or(0);
    let owner = slot
      .heads
      .get_mut(at)
      .and_then(|code| Owner::of_code(core::mem::take(code)));
    let asked = slot.asked.get_mut(at).map_or(0, core::mem::take);
    if let Some(owner) = owner
      && let Some(total) = self.owned.get_mut(owner.index())
    {
      total.held = total
        .held
        .saturating_sub(u64::try_from(held).unwrap_or(u64::MAX));
      total.asked = total.asked.saturating_sub(u64::from(asked));
    }
  }

  /// Marks this arena's blocks as named by recovery publications (A-64): every region added from here on keeps its live
  /// heads from the start ([`Buddy::new_imaged`]), so a publication never reads a region's state bytes to find them.
  /// Without it a region's first capture scanned every granule inside whichever verb's shard step published first
  /// (8,388,608 granules, 64.6 ms in a debug build; 2026-10-10). An arena nothing publishes from leaves it unset and
  /// keeps no bitmap.
  pub fn published(mut self) -> Self {
    self.published = true;
    self
  }

  /// Granules the regions' first captures read from their state bytes: zero for a published arena's regions.
  pub fn scanned_granules(&self) -> u64 {
    self
      .slots
      .iter()
      .map(|slot| slot.buddy.scanned_granules())
      .fold(0u64, u64::saturating_add)
  }

  /// Lets an idle purge give free blocks of at least `bytes` back to the OS
  /// (`slates_machine::profile::DerivedConstants::discard_from_bytes`). Without it, free blocks stay resident.
  pub fn discarding_from(mut self, bytes: usize) -> Self {
    self.discard_from = bytes;
    self
  }

  /// Allocations so far (monotone, saturating): unchanged across an interval means the arena allocated nothing in it.
  pub fn allocations(&self) -> u64 {
    self.allocations
  }

  /// Bytes whose reusable mark an allocation cleared before handing them out (A-110; zero where a discard leaves no
  /// mark).
  pub fn reused_bytes(&self) -> u64 {
    self.reused
  }

  /// Bytes released and zeroed since the last complete purge: resident RAM no allocation holds, which
  /// [`ChunkArena::purge`] would give back.
  pub fn resident_free_bytes(&self) -> usize {
    self.resident_free
  }

  /// Gives the pages of free blocks of at least the discard size back to the OS, at most `max_blocks` of them,
  /// resuming where the last call stopped (A-105). Decay-based, as jemalloc purges (Evans, "dirty page decay"): a
  /// block freed under load is zeroed in place and stays resident for the next allocation, which then takes no page
  /// faults (measured: alloc+touch+free of a 64 KiB block costs 0.4 µs zeroed in place against 7 µs given back and
  /// faulted in again), and an idle arena returns what it no longer uses. Nothing to do while no region records a
  /// resident free unit and no walk is under way.
  pub fn purge(&mut self, max_blocks: usize) -> Purged {
    // Nothing to do only when no walk is under way and no region records a resident free unit: the sets are what the
    // walk visits, so they answer, not the count, which a walk that stopped between calls once left at zero with
    // freed blocks still recorded (A-205's give-back on Windows, main CI 42184319025: every later purge returned here).
    if self.purge_cursor.is_none() && !self.purge_owed {
      return Purged::default();
    }
    // A walk begins: a mark from here on owes the next one, whatever this one passes.
    if self.purge_cursor.is_none() {
      self.purge_owed = false;
    }
    let discard_from = self.discard_from;
    let mut done = Purged::default();
    let mut visited = 0usize;
    let start = self.purge_cursor.take();
    let mut started = start.is_none();
    // By index, not over a copy of the order: the walk borrows each slot mutably, and a copy was an allocation a pass.
    for index in 0..self.order.len() {
      let Some(&region) = self.order.get(index) else {
        break;
      };
      let from = match start {
        Some((at_region, at)) if at_region == region => {
          started = true;
          at
        }
        _ if started => 0,
        _ => continue,
      };
      let Some(slot) = self.slot_mut(region) else {
        continue;
      };
      let mut at = from;
      let mut drained = 0usize;
      let size = slot.region.len();
      while let Some((first, reach)) = slot.dirty.next_run_from(at, size) {
        if visited >= max_blocks {
          self.resident_free = self.resident_free.saturating_sub(drained);
          self.purge_cursor = Some((region, first));
          done.more = true;
          done.visited = visited;
          return done;
        }
        visited = visited.saturating_add(1);
        let (discarded, kept_short) = purge_run(slot, (first, reach), discard_from);
        // A run kept short stays recorded, so it stays counted.
        if kept_short == 0 {
          drained = drained.saturating_add(reach.saturating_sub(first));
        }
        done.bytes = done.bytes.saturating_add(discarded);
        done.kept_short = done.kept_short.saturating_add(kept_short);
        at = reach;
      }
      self.resident_free = self.resident_free.saturating_sub(drained);
    }
    // The walk is done: what is left resident and free is what the regions' sets still record, whatever was freed behind
    // its cursor while it waited between calls (a publication releasing a delete's blocks), whatever the count drifted
    // to. Before 2026-11-07 the count became what
    // this walk had kept, so a block released behind the cursor was left resident, uncounted, and every later purge
    // returned at once: A-205's give-back counted 118,337,536 of 134,217,728 deleted bytes on Windows (main CI
    // 42184319025; `a_block_freed_behind_an_unfinished_purge_still_goes_back`).
    self.resident_free = self
      .held()
      .map(|slot| slot.dirty.recorded_bytes())
      .fold(0usize, usize::saturating_add);
    // Discardable frees arriving behind `purge_cursor` during an unfinished walk set `purge_owed`: report `more` so
    // callers (`daemon::purge_if_idle`, `staging::give_back_past`) do not treat the arena as settled until the
    // wrap-around walk visits them (the next call clears `purge_owed` as its walk begins, guaranteeing termination).
    done.more = self.purge_owed;
    done.visited = visited;
    done
  }

  /// [`ChunkArena::purge`] while more than `keep_bytes` of free blocks stay resident: a busy arena's give-back past what
  /// its work refills (goal 93, main's ruling of 2026-11-25: A-742's rule, freed memory returns to the OS, applied to the
  /// content plane while the shard is never idle; a Subversion import's let-go texts stayed resident as free pages, 204
  /// MB of a 438 MB daemon, the idle purge never reached). Nothing while within it; else one slice of `max_blocks`
  /// blocks, which may pass below `keep_bytes` by at most that slice.
  pub fn purge_past(&mut self, keep_bytes: usize, max_blocks: usize) -> Purged {
    if self.resident_free <= keep_bytes {
      return Purged::default();
    }
    self.purge(max_blocks)
  }

  /// Sets the pool this arena grows from (A-98).
  pub fn set_source(&mut self, source: Box<dyn ExtentSource>) {
    self.source = Some(source);
  }

  /// Draws extents until the arena has added `bytes` of usable capacity or the source runs out of
  /// usable regions. Returns the capacity added (A-98). Several smaller regions can supply one growth.
  pub fn grow(&mut self, bytes: usize) -> usize {
    if !self.granule.is_power_of_two() {
      return 0;
    }
    let mut added = 0usize;
    while added < bytes {
      let want = self
        .block_len(bytes.saturating_sub(added))
        .unwrap_or(usize::MAX);
      let Some(source) = self.source.as_mut() else {
        break;
      };
      let Some((id, region)) = source.claim(want) else {
        break;
      };
      if region.len() < self.granule {
        source.release(id, region);
        break;
      }
      let before = self.capacity();
      if self.add_region_at(id, region).is_err() {
        // A source that reissues a held id has broken exclusive ownership. Releasing that id would free a live region.
        break;
      }
      // A new region holds no block, so nothing of it is locked until a block is allocated there.
      added = added.saturating_add(self.capacity().saturating_sub(before));
    }
    added
  }

  /// Grows from the source by what a commitment of `bytes` lacks in `budget`, and extends `budget` by what was added
  /// (A-98): the bytes added. Nothing grows when the commitment is admittable already; the deficit counts the
  /// budget's pressure hold ([`crate::budget::ShardBudget::deficit`]).
  ///
  /// All of the deficit or nothing (§4.2: an admission is refused whole, with nothing changed). A commitment the pool
  /// cannot cover is refused by the admission that follows whatever this arena claims, so it claims nothing for it;
  /// and when another arena claims first, between the look and the claims, what this one took goes back. Before
  /// 2026-10-09 a refused create claimed every free extent on its way to the refusal, and its shard kept them until its
  /// next publication: one oversized request on an idle shard refused every other shard's admissions.
  pub fn make_room(&mut self, budget: &mut crate::budget::ShardBudget, bytes: u64) -> u64 {
    if bytes == 0 {
      return 0;
    }
    let deficit = budget.deficit(bytes);
    if deficit == 0 {
      return 0;
    }
    // Growing from the pool takes on the pressure debt the daemon's sampler left for the next shard to grow (§4.2,
    // `budget::Pressure`): the arena grows by it too, and the budget holds it once grown.
    let needed = deficit.saturating_add(budget.debt());
    let needed_bytes = usize::try_from(needed).unwrap_or(usize::MAX);
    if u64::try_from(self.claimable()).unwrap_or(u64::MAX) < needed {
      self.post_want(needed_bytes);
      return 0;
    }
    let before = self.capacity();
    let added =
      u64::try_from(self.grow(usize::try_from(needed).unwrap_or(usize::MAX))).unwrap_or(u64::MAX);
    if added < needed {
      self.room_lost = self.room_lost.saturating_add(1);
      // The claims just taken hold no block, so they are wholly free and go back first (the newest regions are
      // returned first), down to the capacity the arena had before.
      self.shrink(before);
      self.post_want(needed_bytes);
      return 0;
    }
    self.post_want(0);
    budget.extend(added);
    budget.absorb_debt();
    added
  }

  /// Posts `bytes` as this arena's want to its source ([`ExtentSource::want`]); nothing without a source.
  fn post_want(&mut self, bytes: usize) {
    if let Some(source) = self.source.as_mut() {
      source.want(bytes);
    }
  }

  /// Returns every held region that is wholly free (no live or deferred block) to the source, keeping
  /// `keep_bytes` of capacity: the capacity returned (A-98). Zero without a source.
  pub fn shrink(&mut self, keep_bytes: usize) -> usize {
    if self.source.is_none() {
      return 0;
    }
    let mut returned = 0usize;
    let idle: Vec<u16> = self
      .order
      .iter()
      .rev()
      .copied()
      .filter(|id| {
        self.slot(*id).is_some_and(|slot| {
          slot.buddy.free_bytes() == slot.buddy.region_bytes() && slot.buddy.deferred_bytes() == 0
        })
      })
      .collect();
    for id in idle {
      let capacity = self.capacity();
      let Some(len) = self.slot(id).map(|slot| slot.buddy.region_bytes()) else {
        continue;
      };
      if capacity.saturating_sub(len) < keep_bytes {
        continue;
      }
      if let Ok(region) = self.remove_region(id)
        && let Some(source) = self.source.as_mut()
      {
        source.release(id, region);
        returned = returned.saturating_add(len);
      }
    }
    returned
  }

  /// After [`ChunkArena::shrink`], trades each wholly free region kept only for `keep_bytes` for the smallest extent
  /// whose usable buddy capacity covers the shortfall (A-848). It claims that extent before returning the old region
  /// so capacity stays at or above `keep_bytes`. Returns the net capacity given back.
  ///
  /// A 256 MiB burst left the shard holding a whole 1 GiB extent for 10 MiB of operation headroom after destroy
  /// (2026-11-22, `a_bursts_extents_go_back_to_the_system_once_its_volume_is_gone`). Only the idle give-back trades.
  /// A refused growth's rollback uses [`ChunkArena::shrink`].
  pub fn shrink_trading(&mut self, keep_bytes: usize) -> usize {
    let mut returned = self.shrink(keep_bytes);
    let idle: Vec<u16> = self
      .order
      .iter()
      .rev()
      .copied()
      .filter(|id| {
        self.slot(*id).is_some_and(|slot| {
          slot.buddy.free_bytes() == slot.buddy.region_bytes() && slot.buddy.deferred_bytes() == 0
        })
      })
      .collect();
    for id in idle {
      let Some(len) = self.slot(id).map(|slot| slot.buddy.region_bytes()) else {
        continue;
      };
      let left = self.capacity().saturating_sub(len);
      let short = keep_bytes.saturating_sub(left);
      if short == 0 || short >= len {
        continue;
      }
      let Some((small, claimed)) = self.claim_smaller(short, len) else {
        continue;
      };
      // The capacity a region adds can fall under its length (whole granules alone): a smaller extent that does not
      // cover the shortfall goes back, and the region stays.
      if claimed < short {
        if let Ok(region) = self.remove_region(small)
          && let Some(source) = self.source.as_mut()
        {
          source.release(small, region);
        }
        continue;
      }
      if let Ok(region) = self.remove_region(id)
        && let Some(source) = self.source.as_mut()
      {
        source.release(id, region);
        returned = returned.saturating_add(len.saturating_sub(claimed));
      }
    }
    returned
  }

  /// Whether a publish + [`ChunkArena::shrink_trading`] can return or trade at least one wholly free
  /// (or deferred-free-only) extent back to the pool while keeping at least `keep_bytes`.
  pub fn has_releasable_extents(&self, keep_bytes: usize) -> bool {
    let total = self.capacity();
    if total <= keep_bytes {
      return false;
    }
    self.order.iter().any(|id| {
      self.slot(*id).is_some_and(|slot| {
        let len = slot.buddy.region_bytes();
        let free_after_commit = slot
          .buddy
          .free_bytes()
          .saturating_add(slot.buddy.deferred_bytes());
        if free_after_commit != len {
          return false;
        }
        let left = total.saturating_sub(len);
        left >= keep_bytes
          || self
            .block_len(keep_bytes.saturating_sub(left))
            .is_some_and(|min_len| min_len < len)
      })
    })
  }

  /// Claims a smaller extent whose buddy can supply `want` bytes and returns its id and usable capacity.
  fn claim_smaller(&mut self, want: usize, than: usize) -> Option<(u16, usize)> {
    let minimum = self.block_len(want)?;
    if minimum >= than {
      return None;
    }
    let source = self.source.as_mut()?;
    let (id, region) = source.claim(minimum)?;
    if region.len() >= than || region.len() < minimum {
      source.release(id, region);
      return None;
    }
    let before = self.capacity();
    if self.add_region_at(id, region).is_err() {
      return None;
    }
    Some((id, self.capacity().saturating_sub(before)))
  }

  /// The bytes this arena could still claim from its source ([`ExtentSource::available`]); zero without a source.
  pub fn claimable(&self) -> usize {
    self.source.as_ref().map_or(0, |source| source.available())
  }

  /// The bytes its source will be able to hand out once the work under way on its extents ends
  /// ([`ExtentSource::pending`]); zero without a source.
  pub fn pending_claimable(&self) -> usize {
    self.source.as_ref().map_or(0, |source| source.pending())
  }

  /// Opens or closes the source's pressure hold to this arena's growth ([`ExtentSource::open_hold`]); nothing without a
  /// source.
  pub fn open_hold(&mut self, open: bool) {
    if let Some(source) = self.source.as_mut() {
      source.open_hold(open);
    }
  }

  /// Growths from the pool that found its free room enough and claimed less, so far ([`ChunkArena::make_room`]).
  pub fn room_lost(&self) -> u64 {
    self.room_lost
  }

  /// Claims the source could not hand out so far ([`ExtentSource::refused`]); zero without a source.
  pub fn source_refusals(&self) -> u64 {
    self.source.as_ref().map_or(0, |source| source.refused())
  }

  fn slot(&self, id: u16) -> Option<&Slot> {
    self
      .position
      .get(usize::from(id))
      .copied()
      .flatten()
      .and_then(|at| self.slots.get(at))
  }

  fn slot_mut(&mut self, id: u16) -> Option<&mut Slot> {
    let at = self.position.get(usize::from(id)).copied().flatten()?;
    self.slots.get_mut(at)
  }

  /// The held regions' allocators.
  fn held(&self) -> impl Iterator<Item = &Slot> {
    self.slots.iter()
  }

  /// The held regions' allocators, mutably.
  fn held_mut(&mut self) -> impl Iterator<Item = &mut Slot> {
    self.slots.iter_mut()
  }

  /// The granule: every block is a power-of-two multiple of it.
  pub const fn granule(&self) -> usize {
    self.granule
  }

  /// Adds a region; its length is used up to the largest power-of-two number of granules it
  /// holds. Returns the region's index.
  pub fn add_region(&mut self, region: Region) -> Result<u16, MemError> {
    let index = u16::try_from(self.position.len()).map_err(|_| MemError::TooLarge {
      len: self.position.len(),
      max: usize::from(u16::MAX),
    })?;
    self.add_region_at(index, region)?;
    Ok(index)
  }

  /// Adds a region under id `id` (A-98: a pool extent, whose id its blocks are named by). Refused
  /// [`MemError::RegionOccupied`] when the arena holds that id, or as [`ChunkArena::add_region`] refuses.
  pub fn add_region_at(&mut self, id: u16, region: Region) -> Result<(), MemError> {
    let granules = region.len().checked_div(self.granule).unwrap_or(0);
    if granules == 0 {
      return Err(MemError::TooLarge {
        len: region.len(),
        max: self.granule,
      });
    }
    if self.slot(id).is_some() {
      return Err(MemError::RegionOccupied { region: id });
    }
    // `granules >= 1`, so it has a top bit: `ilog2` is its order.
    let max_order = granules.ilog2();
    let slot = Slot {
      id,
      dirty: crate::ranges::UnitSet::new(region.len(), self.granule),
      heads: vec![0; granules],
      asked: vec![0; granules],
      region,
      buddy: if self.published {
        Buddy::new_imaged(self.granule, max_order)?
      } else {
        Buddy::new(self.granule, max_order)?
      },
    };
    let at = usize::from(id);
    if self.position.len() <= at {
      self.position.resize(at.saturating_add(1), None);
    }
    if let Some(place) = self.position.get_mut(at) {
      *place = Some(self.slots.len());
      self.slots.push(slot);
      self.order.push(id);
    }
    Ok(())
  }

  /// Removes region `id` and hands its mapping back (A-98: an extent returned to the pool). Refused
  /// [`MemError::RegionInUse`] while it holds a live or deferred block, or `NoSuchRegion` when the arena holds no
  /// such region.
  pub fn remove_region(&mut self, id: u16) -> Result<Region, MemError> {
    let slot = self.slot(id).ok_or(MemError::ForeignExtent {
      offset: 0,
      len: 0,
      reason: ExtentRefusal::NoSuchRegion,
    })?;
    let allocated = slot
      .buddy
      .region_bytes()
      .saturating_sub(slot.buddy.free_bytes());
    if allocated > 0 || slot.buddy.deferred_bytes() > 0 {
      return Err(MemError::RegionInUse {
        region: id,
        allocated: allocated.max(slot.buddy.deferred_bytes()),
      });
    }
    let at = self
      .position
      .get_mut(usize::from(id))
      .and_then(Option::take)
      .filter(|at| *at < self.slots.len())
      .ok_or(MemError::ForeignExtent {
        offset: 0,
        len: 0,
        reason: ExtentRefusal::NoSuchRegion,
      })?;
    // The last region moves into the freed place, so its position follows it.
    let removed = self.slots.swap_remove(at);
    if let Some(moved) = self.slots.get(at).map(|slot| slot.id)
      && let Some(place) = self.position.get_mut(usize::from(moved))
    {
      *place = Some(at);
    }
    self.advance_purge_cursor_past(id);
    self.order.retain(|held| *held != id);
    while self.position.last().is_some_and(Option::is_none) {
      self.position.pop();
    }
    // Its freed blocks go with it, out of the resident free count (goal 93 P7: left counted, the count read 116.7 MB
    // against 33.6 MB mapped once its regions had gone back to the pool).
    self.resident_free = self
      .resident_free
      .saturating_sub(removed.dirty.recorded_bytes());
    Ok(removed.region)
  }

  /// Moves an active purge cursor off region `id` before `id` leaves [`ChunkArena::order`]: to the next region in
  /// `order` at offset 0 so later regions' discardable free runs are never skipped, or to `None` when `id` was the
  /// last region (leaving [`ChunkArena::purge_owed`] intact if earlier regions took frees behind the cursor).
  fn advance_purge_cursor_past(&mut self, id: u16) {
    if !matches!(self.purge_cursor, Some((at_region, _)) if at_region == id) {
      return;
    }
    let next_region = self
      .order
      .iter()
      .position(|held| *held == id)
      .and_then(|index| self.order.get(index.saturating_add(1)))
      .copied();
    self.purge_cursor = next_region.map(|region| (region, 0));
  }

  /// Regions the arena holds.
  pub fn regions(&self) -> usize {
    self.order.len()
  }

  /// The held region ids, in the order allocation tries them.
  pub fn region_ids(&self) -> &[u16] {
    &self.order
  }

  /// Bytes currently allocated, deferred frees included (A-64: they stay allocated until a publication commits).
  pub const fn allocated_bytes(&self) -> usize {
    self.allocated_bytes
  }

  /// Free bytes across regions.
  pub fn free_bytes(&self) -> usize {
    self.held().map(|s| s.buddy.free_bytes()).sum()
  }

  /// The usable (buddy-allocatable) capacity across regions: the bytes that can actually be
  /// handed out, which is each region's largest power-of-two number of granules — not its mapping
  /// length. Admission must reserve against this, never the mapping, or it over-promises quota the
  /// arena cannot physically back (§4.2, BUG-2). Constant for the life of the arena's regions.
  pub fn capacity(&self) -> usize {
    self.held().map(|s| s.buddy.region_bytes()).sum()
  }

  /// Locks the live `extent` in RAM (§4.2 D-12): a strict volume's content never swaps. A block is a page multiple
  /// on a page boundary, so its pages are its own. Idempotent; refused [`MemError::LockRefused`] by the OS (its
  /// locked-memory limit), the block then unlocked and usable, or [`MemError::ForeignExtent`] for one this arena did
  /// not issue.
  pub fn lock_extent(&mut self, extent: Extent) -> Result<(), MemError> {
    let foreign = |reason| MemError::ForeignExtent {
      offset: extent.offset(),
      len: extent.len(),
      reason,
    };
    if self.identity != Some(extent.arena) {
      return Err(foreign(ExtentRefusal::OtherArena));
    }
    let slot = self
      .slot_mut(extent.region)
      .ok_or_else(|| foreign(ExtentRefusal::NoSuchRegion))?;
    if slot.buddy.is_locked(extent.block) {
      return Ok(());
    }
    slot.region.lock_range(extent.offset(), extent.len())?;
    if let Err(e) = slot.buddy.lock_block(extent.block) {
      slot.region.unlock_range(extent.offset(), extent.len());
      return Err(e);
    }
    Ok(())
  }

  /// Whether the live `extent` is locked in RAM.
  pub fn is_locked(&self, extent: Extent) -> bool {
    self.identity == Some(extent.arena)
      && self
        .slot(extent.region)
        .is_some_and(|slot| slot.buddy.is_locked(extent.block))
  }

  /// The bytes of the blocks locked in RAM: a strict volume's content, never the address space mapped (a whole-arena
  /// lock wired a shard's 16 GiB for one 4 MiB strict volume on macOS, measured 2026-10-06;
  /// `docs/bugs/2026-10-06-a-locked-volume-wired-its-shards-whole-arena.md`).
  pub fn locked_bytes(&self) -> usize {
    self.held().map(|slot| slot.buddy.locked_bytes()).sum()
  }

  /// The block an allocation of `len` bytes takes — the smallest power-of-two number of granules holding
  /// it, the buddy's rounding (`Buddy::order_for`) — so a caller charges exactly what [`alloc`](Self::alloc)
  /// will take before it allocates (§4.2 "allocator rounding"). `None` when the block is not representable.
  pub fn block_len(&self, len: usize) -> Option<usize> {
    len
      .max(1)
      .div_ceil(self.granule)
      .checked_next_power_of_two()?
      .checked_mul(self.granule)
  }

  /// Allocates at least `len` bytes from the first region that can serve it.
  pub fn alloc(&mut self, len: usize, owner: Owner) -> Result<Extent, MemError> {
    self.alloc_asking(len, len, owner)
  }

  /// [`ChunkArena::alloc`] of a block of `len` bytes for a caller that needs only `asked` of them (a window of 1 KB in a
  /// page-rounded block): the owner's asked bytes count `asked`, so its asked against its held names the rounding.
  pub fn alloc_asking(
    &mut self,
    len: usize,
    asked: usize,
    owner: Owner,
  ) -> Result<Extent, MemError> {
    let extent = self.alloc_block(len)?;
    self.record(extent, owner, extent.len(), asked.min(extent.len()));
    Ok(extent)
  }

  /// Sets the bytes the block whose head is `head` is asked for to `asked`, at most the head's length, and its owner's
  /// asked bytes with it: a block several callers share (a slab of repository windows, goal 93) asks what its live
  /// callers need, so its owner's asked against its held names the slots let go as well as the rounding. A head no
  /// owner holds changes nothing.
  pub fn reask(&mut self, head: Extent, asked: usize) {
    let granule = self.granule.max(1);
    let asked = u32::try_from(asked.min(head.len())).unwrap_or(u32::MAX);
    let Some(slot) = self.slot_mut(head.region) else {
      return;
    };
    let at = head.offset().checked_div(granule).unwrap_or(0);
    let Some(owner) = slot.heads.get(at).copied().and_then(Owner::of_code) else {
      return;
    };
    let Some(kept) = slot.asked.get_mut(at) else {
      return;
    };
    let was = core::mem::replace(kept, asked);
    if let Some(total) = self.owned.get_mut(owner.index()) {
      total.asked = total
        .asked
        .saturating_sub(u64::from(was))
        .saturating_add(u64::from(asked));
    }
  }

  /// [`ChunkArena::alloc`] before the block is recorded as its owner's.
  fn alloc_block(&mut self, len: usize) -> Result<Extent, MemError> {
    self.allocations = self.allocations.saturating_add(1);
    let arena = self
      .identity
      .ok_or(MemError::GenerationExhausted { index: u32::MAX })?;
    let mut largest = 0;
    let Self {
      order,
      slots,
      position,
      allocated_bytes,
      reused,
      resident_free,
      ..
    } = self;
    for &region in order.iter() {
      let at = position.get(usize::from(region)).copied().flatten();
      let Some(slot) = at.and_then(|at| slots.get_mut(at)) else {
        continue;
      };
      match slot.buddy.alloc(len) {
        Ok(block) => {
          // A block that may carry the OS's reusable mark is cleared before it is handed out, or the kernel could take
          // its pages while they hold data (A-110). One the OS will not clear goes back to the free lists unused.
          match slot.region.prepare(block.offset(), block.len()) {
            Ok(cleared) => {
              *reused = reused.saturating_add(u64::try_from(cleared).unwrap_or(u64::MAX));
              let taken = slot
                .dirty
                .take(block.offset(), block.offset().saturating_add(block.len()));
              *resident_free = resident_free.saturating_sub(taken);
            }
            Err(refused) => {
              slot.buddy.free(block)?;
              return Err(refused);
            }
          }
          *allocated_bytes = allocated_bytes.saturating_add(block.len());
          return Ok(Extent {
            arena,
            region,
            block,
          });
        }
        Err(MemError::ArenaExhausted { largest_free, .. }) => largest = largest.max(largest_free),
        Err(MemError::TooLarge { .. }) => largest = largest.max(slot.buddy.largest_free()),
        Err(e) => return Err(e),
      }
    }
    Err(self.exhausted(len, largest))
  }

  /// [`ChunkArena::alloc`], locked in RAM before it is handed out (a strict volume's new content). One the OS will not
  /// lock goes back, and the refusal is the lock's.
  pub fn alloc_locked(&mut self, len: usize, owner: Owner) -> Result<Extent, MemError> {
    self.alloc_locked_asking(len, len, owner)
  }

  /// [`ChunkArena::alloc_locked`] asking for `asked` of the block's bytes, as [`ChunkArena::alloc_asking`].
  pub fn alloc_locked_asking(
    &mut self,
    len: usize,
    asked: usize,
    owner: Owner,
  ) -> Result<Extent, MemError> {
    let extent = self.alloc_asking(len, asked, owner)?;
    if let Err(e) = self.lock_extent(extent) {
      self.free(extent)?;
      return Err(e);
    }
    Ok(extent)
  }

  /// The refusal when no region served `len`: too large for any region, or exhausted.
  fn exhausted(&self, len: usize, largest: usize) -> MemError {
    let max = self
      .held()
      .map(|s| s.buddy.region_bytes())
      .max()
      .unwrap_or(0);
    if len > max && max > 0 {
      MemError::TooLarge { len, max }
    } else {
      MemError::ArenaExhausted {
        requested: len,
        largest_free: largest,
      }
    }
  }

  /// Frees an extent this arena issued for a live allocation; anything else is refused
  /// ([`MemError::ForeignExtent`]) with every total unchanged.
  pub fn free(&mut self, extent: Extent) -> Result<(), MemError> {
    self.release_extent(extent, true)
  }

  /// Gives back a block a recovery claimed and could not use (A-64), its bytes untouched: a give-back returns the arena
  /// to how it was before the claim, and those bytes are content that survived the restart, which a later recovery of
  /// the same image may still claim. [`ChunkArena::free`] scrubs instead, for bytes no one will read again.
  pub fn give_back(&mut self, extent: Extent) -> Result<(), MemError> {
    self.release_extent(extent, false)
  }

  /// [`ChunkArena::free`] or [`ChunkArena::give_back`]: the block released, zeroed when `scrubbed` and released now.
  fn release_extent(&mut self, extent: Extent, scrubbed: bool) -> Result<(), MemError> {
    let foreign = |reason| MemError::ForeignExtent {
      offset: extent.offset(),
      len: extent.len(),
      reason,
    };
    if self.identity != Some(extent.arena) {
      return Err(foreign(ExtentRefusal::OtherArena));
    }
    let mut self_resident = 0usize;
    let discard_from = self.discard_from;
    let mut owed = false;
    let slot = self
      .slot_mut(extent.region)
      .ok_or_else(|| foreign(ExtentRefusal::NoSuchRegion))?;
    let before = slot.buddy.free_bytes();
    let locked = slot.buddy.is_locked(extent.block);
    let deferred = slot.buddy.free_or_defer(extent.block)?;
    if !deferred {
      if scrubbed {
        release_block(&mut slot.region, extent.offset(), extent.len(), locked);
        let end = extent.offset().saturating_add(extent.len());
        slot.dirty.mark(extent.offset(), end);
        owed = slot.dirty.run_reaches(extent.offset(), end, discard_from);
        self_resident = extent.len();
      } else if locked {
        slot.region.unlock_range(extent.offset(), extent.len());
      }
    }
    let released = slot.buddy.free_bytes().saturating_sub(before);
    self.purge_owed |= owed;
    self.allocated_bytes = self.allocated_bytes.saturating_sub(released);
    self.resident_free = self.resident_free.saturating_add(self_resident);
    self.forget(extent.region, extent.offset(), extent.len());
    Ok(())
  }

  /// Trims `extent` to its first `keep` bytes, rounded up to a granule (A-118; [`crate::buddy::Buddy::trim`]): the rest
  /// goes back to the free lists, and the head of the kept prefix is returned. Every byte of the block past `dirty` is
  /// zero (the caller's record of what was ever written), so only the freed tail's bytes before `dirty` are scrubbed: a
  /// tail page nothing wrote is never touched, and no written byte is left in free memory (A-99). The tail is recorded
  /// for the idle purge like any freed range. `None`, nothing changed, where the buddy declines (the prefix is the whole
  /// block, the block is locked, or an image may name it).
  pub fn trim(
    &mut self,
    extent: Extent,
    keep: usize,
    dirty: usize,
  ) -> Result<Option<Extent>, MemError> {
    if self.identity != Some(extent.arena) {
      return Err(MemError::ForeignExtent {
        offset: extent.offset(),
        len: extent.len(),
        reason: ExtentRefusal::OtherArena,
      });
    }
    let granule = self.granule.max(1);
    let discard_from = self.discard_from;
    let Some(slot) = self.slot_mut(extent.region) else {
      return Err(MemError::ForeignExtent {
        offset: extent.offset(),
        len: extent.len(),
        reason: ExtentRefusal::NoSuchRegion,
      });
    };
    let before = slot.buddy.free_bytes();
    let Some(pieces) = slot.buddy.trim(extent.block, keep)? else {
      return Ok(None);
    };
    let kept: usize = pieces.iter().map(|piece| piece.len()).sum();
    let tail_from = extent.offset().saturating_add(kept);
    let end = extent.offset().saturating_add(extent.len());
    let written_to = extent.offset().saturating_add(dirty).min(end);
    if written_to > tail_from {
      scrub(
        &mut slot.region,
        tail_from,
        written_to.saturating_sub(tail_from),
      );
    }
    slot.dirty.mark(tail_from, end);
    let owed = slot.dirty.run_reaches(tail_from, end, discard_from);
    // The head's owner, and what of its ask the trim cut: the kept prefix is all it holds now.
    let at = extent.offset().checked_div(granule).unwrap_or(0);
    let owner = slot.heads.get(at).copied().and_then(Owner::of_code);
    let trimmed_asked = slot.asked.get_mut(at).map_or(0, |asked| {
      let before = *asked;
      *asked = before.min(u32::try_from(kept).unwrap_or(u32::MAX));
      before.saturating_sub(*asked)
    });
    let released = slot.buddy.free_bytes().saturating_sub(before);
    self.purge_owed |= owed;
    self.allocated_bytes = self.allocated_bytes.saturating_sub(released);
    self.resident_free = self.resident_free.saturating_add(released);
    if let Some(owner) = owner
      && let Some(total) = self.owned.get_mut(owner.index())
    {
      total.held = total
        .held
        .saturating_sub(u64::try_from(released).unwrap_or(u64::MAX));
      total.asked = total.asked.saturating_sub(u64::from(trimmed_asked));
    }
    Ok(pieces.first().map(|head| Extent {
      arena: extent.arena,
      region: extent.region,
      block: *head,
    }))
  }

  /// Frees a block [`ChunkArena::trim`] cut to `keep` bytes, named by its head (A-118), scrubbing the kept bytes as
  /// [`ChunkArena::free`] does; refused, nothing changed, as [`crate::buddy::Buddy::free_or_defer_trimmed`] refuses.
  pub fn free_trimmed(&mut self, head: Extent, keep: usize) -> Result<(), MemError> {
    self.release_trimmed(head, keep, true)
  }

  /// [`ChunkArena::free_trimmed`] with the bytes untouched, as [`ChunkArena::give_back`] is to [`ChunkArena::free`].
  pub fn give_back_trimmed(&mut self, head: Extent, keep: usize) -> Result<(), MemError> {
    self.release_trimmed(head, keep, false)
  }

  fn release_trimmed(&mut self, head: Extent, keep: usize, scrubbed: bool) -> Result<(), MemError> {
    let foreign = |reason| MemError::ForeignExtent {
      offset: head.offset(),
      len: head.len(),
      reason,
    };
    if self.identity != Some(head.arena) {
      return Err(foreign(ExtentRefusal::OtherArena));
    }
    let granule = self.granule;
    let slot = self
      .slot_mut(head.region)
      .ok_or_else(|| foreign(ExtentRefusal::NoSuchRegion))?;
    let before = slot.buddy.free_bytes();
    let deferred = slot.buddy.free_or_defer_trimmed(head.block, keep)?;
    let span = keep.max(1).div_ceil(granule).saturating_mul(granule);
    let mut self_resident = 0usize;
    if !deferred && scrubbed {
      // A trimmed block is never locked (the buddy declines to trim one), so only the scrub is owed.
      scrub(&mut slot.region, head.offset(), span);
      slot
        .dirty
        .mark(head.offset(), head.offset().saturating_add(span));
      self_resident = span;
    }
    let released = slot.buddy.free_bytes().saturating_sub(before);
    self.allocated_bytes = self.allocated_bytes.saturating_sub(released);
    self.resident_free = self.resident_free.saturating_add(self_resident);
    self.forget(head.region, head.offset(), span);
    Ok(())
  }

  /// Whether `head` names a live block of this arena trimmed to `keep` bytes, every piece allocated (A-118).
  pub fn holds_trimmed(&self, head: Extent, keep: usize) -> bool {
    self.identity == Some(head.arena)
      && self
        .slot(head.region)
        .is_some_and(|slot| slot.buddy.holds_trimmed(head.block, keep))
  }

  /// The `len` bytes from the start of `head`, which may run past the head into the rest of a trimmed block's pieces
  /// (A-118: they are contiguous); `None` past the region.
  pub fn span(&self, head: Extent, len: usize) -> Option<&[u8]> {
    let slot = self.slot(head.region)?;
    slot
      .region
      .bytes()
      .get(head.offset()..head.offset().checked_add(len)?)
  }

  /// Claims every piece of a block trimmed to `keep` bytes whose head sits at `offset` in region `region` (A-64, A-118:
  /// a recovery rebuilding a trimmed chunk's blocks), returning the head. All or nothing: a refused piece gives back
  /// the pieces already claimed, and the refusal is returned.
  pub fn claim_trimmed(
    &mut self,
    region: u16,
    offset: usize,
    keep: usize,
    owner: Owner,
  ) -> Result<Extent, MemError> {
    let granule = self.granule;
    let granules = keep.max(1).div_ceil(granule);
    let mut claimed: Vec<Extent> = Vec::new();
    let mut at = offset;
    for order in (0..usize::BITS).rev() {
      let piece = 1usize.checked_shl(order).unwrap_or(0);
      if piece == 0 || granules & piece == 0 {
        continue;
      }
      let len = piece.saturating_mul(granule);
      match self.claim_block(region, at, len) {
        Ok(extent) => claimed.push(extent),
        Err(refusal) => {
          // A piece just claimed always goes back; should one not, that refusal is the one reported.
          for extent in claimed {
            self.give_back(extent)?;
          }
          return Err(refusal);
        }
      }
      at = at.saturating_add(len);
    }
    let head = claimed.first().copied().ok_or(MemError::ForeignExtent {
      offset,
      len: keep,
      reason: ExtentRefusal::WrongLength,
    })?;
    let held = claimed.iter().map(Extent::len).sum();
    self.record(head, owner, held, keep);
    Ok(head)
  }

  /// Allocates exactly the block of `len` bytes at `offset` in region `region` (A-64: a recovery rebuilding  /// Allocates exactly the block of `len` bytes at `offset` in region `region` (A-64: a recovery rebuilding
  /// the blocks its image names). Refused as [`crate::buddy::Buddy::claim`] refuses, or `NoSuchRegion`.
  pub fn claim(
    &mut self,
    region: u16,
    offset: usize,
    len: usize,
    owner: Owner,
  ) -> Result<Extent, MemError> {
    let extent = self.claim_block(region, offset, len)?;
    self.record(extent, owner, extent.len(), len);
    Ok(extent)
  }

  /// [`ChunkArena::claim`] before the block is recorded as its owner's.
  fn claim_block(&mut self, region: u16, offset: usize, len: usize) -> Result<Extent, MemError> {
    let arena = self
      .identity
      .ok_or(MemError::GenerationExhausted { index: u32::MAX })?;
    let slot = self.slot_mut(region).ok_or(MemError::ForeignExtent {
      offset,
      len,
      reason: ExtentRefusal::NoSuchRegion,
    })?;
    let block = slot.buddy.claim(offset, len)?;
    slot.region.forget_marks(block.offset(), block.len());
    let taken = slot
      .dirty
      .take(block.offset(), block.offset().saturating_add(block.len()));
    self.resident_free = self.resident_free.saturating_sub(taken);
    self.allocated_bytes = self.allocated_bytes.saturating_add(block.len());
    Ok(Extent {
      arena,
      region,
      block,
    })
  }

  /// Whether `count` blocks of `len` bytes can be allocated now, across the regions (T-1.1: a whole-value write is
  /// checked before anything changes).
  pub fn can_allocate(&self, count: usize, len: usize) -> bool {
    let mut left = count;
    for slot in self.held() {
      left = left.saturating_sub(slot.buddy.allocatable(left, len));
    }
    left == 0
  }

  /// Whether `extent` names a live block of this arena that is not waiting on a deferred free (A-64: the
  /// recovery sweep frees a claimed block only once).
  pub fn holds(&self, extent: Extent) -> bool {
    self.identity == Some(extent.arena)
      && self
        .slot(extent.region)
        .is_some_and(|slot| slot.buddy.holds(extent.block))
  }

  /// Whether a recovery image may name `extent` (A-64), so its bytes must not change meaning before the next commit: a
  /// seal then writes the chunk elsewhere and defers the old block's free (A-99).
  pub fn imaged(&self, extent: Extent) -> bool {
    self.identity == Some(extent.arena)
      && self
        .slot(extent.region)
        .is_some_and(|slot| slot.buddy.imaged(extent.block))
  }

  /// Bytes freed but held until the next publication commits, because the committed recovery image may name
  /// them (A-64). An allocation refused while this is not zero can succeed after a publication.
  pub fn deferred_bytes(&self) -> usize {
    self.held().map(|s| s.buddy.deferred_bytes()).sum()
  }

  /// A recovery publication starts: every live block it may name is recorded, and a free of one is deferred
  /// until the publication commits or is abandoned (A-64).
  pub fn capture(&mut self) {
    self.held_mut().for_each(|s| s.buddy.capture());
  }

  /// The publication being captured keeps a volume's older record, which may name blocks freed since (A-430): every
  /// deferred block joins the capture, so the commit keeps it ([`Buddy::capture_deferred`]).
  pub fn capture_deferred(&mut self) {
    self.held_mut().for_each(|s| s.buddy.capture_deferred());
  }

  /// The publication of the last [`ChunkArena::capture`] committed: frees every deferred block the new image
  /// cannot name.
  pub fn commit_capture(&mut self) {
    let mut released_total = 0usize;
    let discard_from = self.discard_from;
    let mut owed = false;
    for slot in self.slots.iter_mut() {
      let before = slot.buddy.free_bytes();
      let Slot {
        region,
        buddy,
        dirty,
        ..
      } = slot;
      buddy.commit_capture_releasing(|offset, len, locked| {
        release_block(region, offset, len, locked);
        dirty.mark(offset, offset.saturating_add(len));
        owed |= dirty.run_reaches(offset, offset.saturating_add(len), discard_from);
      });
      released_total =
        released_total.saturating_add(slot.buddy.free_bytes().saturating_sub(before));
    }
    self.purge_owed |= owed;
    self.allocated_bytes = self.allocated_bytes.saturating_sub(released_total);
    self.resident_free = self.resident_free.saturating_add(released_total);
  }

  /// The publication of the last [`ChunkArena::capture`] did not commit: frees what only it could have named.
  pub fn abandon_capture(&mut self) {
    let mut released_total = 0usize;
    let discard_from = self.discard_from;
    let mut owed = false;
    for slot in self.slots.iter_mut() {
      let before = slot.buddy.free_bytes();
      let Slot {
        region,
        buddy,
        dirty,
        ..
      } = slot;
      buddy.abandon_capture_releasing(|offset, len, locked| {
        release_block(region, offset, len, locked);
        dirty.mark(offset, offset.saturating_add(len));
        owed |= dirty.run_reaches(offset, offset.saturating_add(len), discard_from);
      });
      released_total =
        released_total.saturating_add(slot.buddy.free_bytes().saturating_sub(before));
    }
    self.purge_owed |= owed;
    self.allocated_bytes = self.allocated_bytes.saturating_sub(released_total);
    self.resident_free = self.resident_free.saturating_add(released_total);
  }

  /// Every live block is named by the committed image: the state after a recovery claimed its image's blocks.
  pub fn commit_live(&mut self) {
    self.settle(Buddy::commit_live);
  }

  /// Runs `step` on every region's allocator and takes the bytes it released off the allocated total. Those blocks go
  /// back unscrubbed, so no region records them as freed and resident, and the resident free count does not count them
  /// (goal 93 P7: it did, bytes no purge walks).
  fn settle(&mut self, step: fn(&mut Buddy)) {
    let mut released_total = 0usize;
    for slot in self.slots.iter_mut() {
      let before = slot.buddy.free_bytes();
      step(&mut slot.buddy);
      released_total =
        released_total.saturating_add(slot.buddy.free_bytes().saturating_sub(before));
    }
    self.allocated_bytes = self.allocated_bytes.saturating_sub(released_total);
  }

  /// What of the arena's regions is in RAM and the process's still: each read from the kernel's page table
  /// ([`crate::resident::of_range`], the reader the large path's `mapped_resident` uses), no byte touched, less the pages
  /// the region holds marked reusable (macOS: `mincore` counts them until the kernel takes them, though they left the
  /// process's footprint; [`Region::residency_in_use`], goal 93 P7). The memory status's
  /// `mem.gauge.content.object_resident_bytes` (main 01a20182's ruling of 2026-11-23). A walk of every region's pages, so
  /// only a memory status asks; a region the OS refuses to read is left out.
  pub fn residency(&self) -> crate::resident::Residency {
    let mut found = crate::resident::Residency::default();
    for slot in self.held() {
      if let Ok(residency) = slot.region.residency_in_use() {
        found = found.plus(residency);
      }
    }
    found
  }

  /// The bytes the arena's regions map — the address space taken, which the buddy's usable
  /// [`ChunkArena::capacity`] is at most (§4.2 "segment, slab and buddy geometry report usable
  /// capacity, not mapping length": both are reported, so the difference is visible).
  pub fn mapped_bytes(&self) -> usize {
    self.held().map(|s| s.region.len()).sum()
  }

  /// The bytes of an extent.
  pub fn bytes(&self, extent: Extent) -> Option<&[u8]> {
    let slot = self.slot(extent.region)?;
    slot
      .region
      .bytes()
      .get(extent.offset()..extent.offset().checked_add(extent.len())?)
  }

  /// The bytes of an extent, mutably.
  pub fn bytes_mut(&mut self, extent: Extent) -> Option<&mut [u8]> {
    let slot = self.slot_mut(extent.region)?;
    slot
      .region
      .bytes_mut()
      .get_mut(extent.offset()..extent.offset().checked_add(extent.len())?)
  }

  /// The bytes the arena's allocations hold, region by region, as `(region id, offset, len)` runs in address order,
  /// adjacent blocks joined into one run: the only bytes of a region whose pages an allocation keeps (A-744's split, the
  /// memory report's arenas; main's ruling of 2026-11-20 on w-sizing's option (a)). A freed block's pages stay resident
  /// until the idle purge gives them back ([`ChunkArena::resident_free_bytes`]); these runs leave them out. A cold path:
  /// a walk of the block heads ([`Buddy::allocated`]), costing the blocks and free blocks, not the granules inside them.
  pub fn held_runs(&self) -> Vec<(u16, usize, usize)> {
    let mut runs: Vec<(u16, usize, usize)> = Vec::new();
    for slot in self.held() {
      for (offset, len) in slot.buddy.allocated() {
        match runs.last_mut() {
          Some((id, start, run)) if *id == slot.id && start.saturating_add(*run) == offset => {
            *run = run.saturating_add(len);
          }
          _ => runs.push((slot.id, offset, len)),
        }
      }
    }
    runs
  }

  /// A region, read-only.
  pub fn region(&self, index: u16) -> Option<&Region> {
    self.slot(index).map(|s| &s.region)
  }

  /// A region, for the locking sequence and the pre-fault scheduler.
  pub fn region_mut(&mut self, index: u16) -> Option<&mut Region> {
    self.slot_mut(index).map(|s| &mut s.region)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn page() -> usize {
    if cfg!(miri) {
      // Miri cannot call sysctl; a common base page is enough for the arithmetic under test.
      return 4096;
    }
    usize::try_from(slates_machine::facts::Facts::query().page.base).unwrap()
  }

  /// The owners' sum the model keeps: each owner's live blocks' bytes, and whether a capture defers frees.
  fn owners_balance(arena: &ChunkArena) -> u64 {
    Owner::ALL
      .iter()
      .map(|owner| arena.owned(*owner).held)
      .sum::<u64>()
      .saturating_add(u64::try_from(arena.deferred_bytes()).unwrap())
  }

  /// The model [`every_block_has_an_owner_and_the_owners_sum_to_what_is_allocated`] keeps: each live block with its
  /// owner and its held bytes, and how many frees were deferred and blocks trimmed.
  #[derive(Default)]
  struct OwnersModel {
    /// Each live block, its owner and its held bytes.
    live: Vec<(Extent, Owner, usize)>,
    /// The frees a capture deferred.
    deferred_seen: u32,
    /// The blocks trimmed to their first page.
    trimmed: u32,
  }

  /// One step of the owners' mix at `step`, drawn from `pick` over blocks of `page_bytes` pages: allocate one to five
  /// pages for one of the owners, free a block, trim one to its first page, or free one under a capture.
  fn owners_step(
    arena: &mut ChunkArena,
    model: &mut OwnersModel,
    (pick, page_bytes, step): (u64, usize, u32),
  ) {
    match pick % 5 {
      0 | 1 => {
        let owner = Owner::ALL[usize::try_from(pick / 5 % 3).unwrap()];
        let len = page_bytes * usize::try_from(1 + pick / 15 % 5).unwrap();
        if let Ok(extent) = arena.alloc(len, owner) {
          model.live.push((extent, owner, extent.len()));
        }
      }
      2 if !model.live.is_empty() => {
        let (extent, _, _) = model
          .live
          .swap_remove(usize::try_from(pick / 5).unwrap() % model.live.len());
        arena.free(extent).unwrap();
      }
      3 if !model.live.is_empty() => trim_one_to_a_page(arena, model, (pick, page_bytes, step)),
      4 if !model.live.is_empty() => free_one_under_a_capture(arena, model, (pick, step)),
      _ => {}
    }
  }

  /// The mix's trim ([`owners_step`]): a live block of more than a page that was never trimmed is trimmed to its first
  /// page, its owner then holding its other blocks and that page, and the block is freed whole by its head.
  fn trim_one_to_a_page(
    arena: &mut ChunkArena,
    model: &mut OwnersModel,
    (pick, page_bytes, step): (u64, usize, u32),
  ) {
    let live = &mut model.live;
    let at = usize::try_from(pick / 5).unwrap() % live.len();
    let (extent, owner, held) = live[at];
    if held > page_bytes
      && extent.len() == held
      && let Some(head) = arena.trim(extent, page_bytes, extent.len()).unwrap()
    {
      // A trimmed block is named by its head and freed whole by `free_trimmed`; the model keeps its prefix.
      let others: usize = live
        .iter()
        .enumerate()
        .filter(|(i, (_, o, _))| *i != at && *o == owner)
        .map(|(_, (_, _, held))| held)
        .sum();
      assert_eq!(
        arena.owned(owner).held,
        u64::try_from(others + page_bytes).unwrap(),
        "step {step}: {owner:?}'s held after a trim to a page"
      );
      arena.free_trimmed(head, page_bytes).unwrap();
      live.swap_remove(at);
      model.trimmed += 1;
    }
  }

  /// The mix's deferred free ([`owners_step`]): a live block freed under a capture, the owners and the deferred then
  /// summing to the allocated, and the capture committed.
  fn free_one_under_a_capture(
    arena: &mut ChunkArena,
    model: &mut OwnersModel,
    (pick, step): (u64, u32),
  ) {
    arena.capture();
    let (extent, _, _) = model
      .live
      .swap_remove(usize::try_from(pick / 5).unwrap() % model.live.len());
    arena.free(extent).unwrap();
    if arena.deferred_bytes() > 0 {
      model.deferred_seen += 1;
    }
    assert_eq!(
      owners_balance(arena),
      u64::try_from(arena.allocated_bytes()).unwrap(),
      "step {step}: deferred"
    );
    arena.commit_capture();
  }

  /// The checks after each step of the mix: each owner's held bytes those of its `live` blocks, its asked bytes never
  /// past them, and the owners' held bytes and the deferred bytes summing to the arena's allocated bytes.
  fn assert_the_owners_match_the_model(
    arena: &ChunkArena,
    live: &[(Extent, Owner, usize)],
    step: u32,
  ) {
    for owner in Owner::ALL {
      let model: usize = live
        .iter()
        .filter(|(_, o, _)| *o == owner)
        .map(|(_, _, held)| held)
        .sum();
      let owned = arena.owned(owner);
      assert_eq!(
        owned.held,
        u64::try_from(model).unwrap(),
        "step {step}: {owner:?}'s held"
      );
      assert!(
        owned.asked <= owned.held,
        "step {step}: {owner:?} asked past its held"
      );
    }
    assert_eq!(
      owners_balance(arena),
      u64::try_from(arena.allocated_bytes()).unwrap(),
      "step {step}: the owners and the deferred against the allocated"
    );
  }

  /// Goal 93 (main 01a20182's order of 2026-11-23 on arena-13's unnamed 373 MB): every block has an owner by
  /// construction. Do: on an arena of two regions, take a seeded mix of steps: allocate a block for one of the three
  /// owners at one to five pages, free one, trim one to its first page, and, every so often, free under a capture (so
  /// the free is deferred) and commit it. After each step, compare with a model: each owner's live blocks and their
  /// lengths. Expect: each owner's held bytes equal to the model's; the owners' held bytes and the deferred bytes equal
  /// to the arena's allocated bytes; the asked bytes never past the held; and, at the end, every block freed, every owner
  /// at zero.
  #[test]
  fn every_block_has_an_owner_and_the_owners_sum_to_what_is_allocated() {
    let p = page();
    let mut arena = ChunkArena::new(p);
    for _ in 0..2 {
      arena
        .add_region(Region::map(p * 64, p, false).unwrap())
        .unwrap();
    }
    arena.published = true;
    let mut model = OwnersModel::default();
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = || {
      state ^= state << 13;
      state ^= state >> 7;
      state ^= state << 17;
      state
    };
    for step in 0..2_000u32 {
      owners_step(&mut arena, &mut model, (next(), p, step));
      assert_the_owners_match_the_model(&arena, &model.live, step);
    }
    let OwnersModel {
      mut live,
      deferred_seen,
      trimmed,
    } = model;
    assert!(
      deferred_seen > 0 && trimmed > 0,
      "the mix deferred frees ({deferred_seen}) and trimmed ({trimmed})"
    );
    for (extent, _, _) in live.drain(..) {
      arena.free(extent).unwrap();
    }
    for owner in Owner::ALL {
      assert_eq!(arena.owned(owner), Owned::default(), "{owner:?} at zero");
    }
  }

  fn two_regions(p: usize) -> ChunkArena {
    let mut arena = ChunkArena::new(p);
    arena
      .add_region(Region::map(p * 4, p, false).unwrap())
      .unwrap();
    arena
      .add_region(Region::map(p * 4, p, false).unwrap())
      .unwrap();
    arena
  }

  /// A-105, the idle purge: do allocate four one-page blocks in one region, write each, free the first and third, and
  /// purge one block per call until the arena says it is done. Expect the freed bytes counted resident until the
  /// purge completes and none after; the purge resuming across calls (more than one call for more than one free
  /// block); every freed byte reading zero (A-99's scrub holds whether or not the OS took the pages); the live blocks
  /// untouched; and a purge with nothing released since doing nothing.
  /// Purges one block per call until the arena says it is done; the calls it took.
  fn purge_to_the_end(arena: &mut ChunkArena) -> usize {
    let mut calls = 0;
    while arena.purge(1).more {
      calls += 1;
      assert!(calls < 8, "the purge ends");
    }
    calls + 1
  }

  /// Purges one block per call until the purge reports nothing more: the bytes given back.
  fn purge_to_the_end_given(arena: &mut ChunkArena) -> usize {
    let mut given = 0;
    loop {
      let step = arena.purge(1);
      given += step.bytes;
      if !step.more {
        return given;
      }
    }
  }

  /// A-744's split by held extents (main's ruling on w-sizing's option (a), 2026-11-21). Do: in two regions of four
  /// pages, allocate three one-page blocks in the first and one in the second, then free the middle one of the first's.
  /// Expect the held runs to be each allocation's bytes only, by region, adjacent blocks joined: the first region's
  /// first block alone (its neighbour freed), its third, and the second region's one; no run for the free pages.
  #[test]
  fn the_held_runs_are_the_allocated_blocks_by_region_joined_where_adjacent() {
    let p = page();
    let mut arena = two_regions(p);
    let first = arena.alloc(p, Owner::Volume).unwrap();
    let middle = arena.alloc(p, Owner::Volume).unwrap();
    let third = arena.alloc(p, Owner::Volume).unwrap();
    let fourth = arena.alloc(p, Owner::Volume).unwrap();
    let held = |extent: Extent| (extent.region, extent.offset(), extent.len());
    let mut before = vec![held(first), held(middle), held(third), held(fourth)];
    before.sort_unstable();
    let joined = arena.held_runs();
    assert_eq!(
      joined.iter().map(|run| run.2).sum::<usize>(),
      4 * p,
      "every allocated byte held: {joined:?} from {before:?}"
    );
    assert!(
      joined.len() < before.len(),
      "adjacent blocks joined: {joined:?} from {before:?}"
    );
    arena.free(middle).unwrap();
    let runs = arena.held_runs();
    assert_eq!(
      runs.iter().map(|run| run.2).sum::<usize>(),
      3 * p,
      "the freed block's bytes left out: {runs:?}"
    );
    for extent in [first, third, fourth] {
      assert!(
        runs.iter().any(|(id, offset, len)| *id == extent.region
          && *offset <= extent.offset()
          && extent.offset() + extent.len() <= offset + len),
        "{:?} within a run: {runs:?}",
        held(extent)
      );
    }
    assert!(
      !runs.iter().any(|(id, offset, len)| *id == middle.region
        && *offset <= middle.offset()
        && middle.offset() < offset + len),
      "no run over the freed block: {runs:?}"
    );
  }

  /// Whether every byte of the `len` bytes at `at` of `bytes` is `value`.
  fn all_are(bytes: &[u8], at: usize, len: usize, value: u8) -> bool {
    bytes[at..at + len].iter().all(|b| *b == value)
  }

  /// A-110 (macOS). Do: allocate, fill and free a 64 MiB block, purge it, allocate it again and fill it. Expect: the
  /// purge takes the footprint down by most of the block; the second allocation clears the block's mark first (the
  /// reuse counter moves by the block); and filling it brings the footprint back up, which happens only when the mark
  /// was cleared (measured: a marked page written stays out of the footprint, the kernel free to take it). The bytes
  /// read back as written.
  #[cfg(target_os = "macos")]
  #[test]
  #[cfg_attr(miri, ignore)] // Miri models no madvise
  fn a_purged_block_leaves_the_footprint_and_is_cleared_before_reuse() {
    const BLOCK: usize = 64 << 20;
    const MOST_OF_IT: u64 = (BLOCK / 2) as u64;
    let _serial = crate::test_serial::Guard::take();
    let p = page();
    let mut arena = ChunkArena::new(p).discarding_from(p);
    arena
      .add_region(Region::map(BLOCK, p, false).unwrap())
      .unwrap();
    let block = arena.alloc(BLOCK, Owner::Volume).unwrap();
    arena.bytes_mut(block).unwrap().fill(0xAB);
    arena.free(block).unwrap();
    let footprint = crate::test_serial::footprint;
    let before = footprint().unwrap();
    assert!(purge_to_the_end(&mut arena) > 0);
    let purged = footprint().unwrap();
    assert!(
      before.saturating_sub(purged) >= MOST_OF_IT,
      "the purge gave the block back: {before} -> {purged}"
    );
    let reused_before = arena.reused_bytes();
    let again = arena.alloc(BLOCK, Owner::Volume).unwrap();
    assert!(
      arena.reused_bytes() - reused_before >= BLOCK as u64,
      "the allocation cleared the block's mark"
    );
    arena.bytes_mut(again).unwrap().fill(0xCD);
    let written = footprint().unwrap();
    assert!(
      written.saturating_sub(purged) >= MOST_OF_IT,
      "the written block counts again: {purged} -> {written}"
    );
    assert!(arena.bytes(again).unwrap().iter().all(|byte| *byte == 0xCD));
  }

  /// The memory status's short-run path (main 01a20182's ruling of 2026-11-23: arena-12's content object held 753 MiB
  /// resident against 183 MB used). Do: in an arena discarding from four pages, write three one-page blocks and a
  /// four-page block, free the middle one-page block (a run shorter than the discard size between two live blocks) and
  /// the four-page block (a run that owes a walk), and purge to the end. Expect: the walk gives the four pages back and
  /// counts the page kept short; the arena's resident-free count keeps that page (still recorded, so a later free beside
  /// it can join it; main's ruling of 2026-11-25); and the region's pages in RAM fall by the four pages at most.
  #[test]
  #[cfg_attr(miri, ignore)] // Miri models no mincore
  fn a_free_run_under_the_discard_size_stays_resident_and_is_counted_kept_short() {
    let p = page();
    let mut arena = ChunkArena::new(p).discarding_from(4 * p);
    arena
      .add_region(Region::map(p * 8, p, false).unwrap())
      .unwrap();
    let blocks: Vec<Extent> = (0..3)
      .map(|_| arena.alloc(p, Owner::Volume).unwrap())
      .collect();
    let long = arena.alloc(4 * p, Owner::Volume).unwrap();
    for block in blocks.iter().chain([&long]) {
      arena.bytes_mut(*block).unwrap().fill(0xAB);
    }
    arena.free(blocks[1]).unwrap();
    arena.free(long).unwrap();
    let resident_before = arena.residency().resident;
    let done = purge_whole(&mut arena);
    assert_eq!(done.kept_short, p, "the short run counted kept: {done:?}");
    assert_eq!(done.bytes, 4 * p, "the long run given back: {done:?}");
    assert_eq!(
      arena.resident_free_bytes(),
      p,
      "the kept page still counted resident and free"
    );
    let resident_after = arena.residency().resident;
    assert!(
      resident_after >= 3 * p as u64
        && resident_before.saturating_sub(resident_after) <= 4 * p as u64,
      "the freed short page stays in RAM: {resident_before} then {resident_after}"
    );
  }

  /// Purges to the end: the bytes given back, the bytes kept short and the runs walked, all told.
  fn purge_whole(arena: &mut ChunkArena) -> Purged {
    let mut done = Purged::default();
    loop {
      let purged = arena.purge(1);
      done.bytes += purged.bytes;
      done.kept_short += purged.kept_short;
      done.visited += purged.visited;
      if !purged.more {
        return done;
      }
    }
  }

  /// Goal 93 (main's ruling of 2026-11-25: a run a purge kept short left the record with its pages resident, so no
  /// later purge or coalesce ever saw it again, free space a long-lived daemon lost without bound). Do: at a discard size
  /// of two pages, allocate three one-page blocks and write them; free the middle one and purge to the end; then free
  /// the first, beside it, and purge to the end again. Expect the first purge to give nothing back and keep the page
  /// counted resident and free; the second to give back the two pages the free joined to it, nothing left resident free.
  /// Red before: the kept page left the record, so the second purge found the first page alone, short again, and gave
  /// nothing back.
  #[test]
  #[cfg_attr(miri, ignore)] // Miri models no madvise
  fn a_run_kept_short_stays_recorded_so_a_later_free_beside_it_goes_back() {
    let p = page();
    let mut arena = ChunkArena::new(p).discarding_from(2 * p);
    arena
      .add_region(Region::map(p * 4, p, false).unwrap())
      .unwrap();
    let blocks: Vec<Extent> = (0..3)
      .map(|_| arena.alloc(p, Owner::Volume).unwrap())
      .collect();
    for block in &blocks {
      arena.bytes_mut(*block).unwrap().fill(0xAB);
    }
    arena.free(blocks[1]).unwrap();
    let first = purge_whole(&mut arena);
    assert_eq!(first.bytes, 0, "kept: {first:?}");
    assert_eq!(
      arena.resident_free_bytes(),
      p,
      "the kept page still counted resident and free"
    );
    arena.free(blocks[0]).unwrap();
    let second = purge_whole(&mut arena);
    assert_eq!(second.bytes, 2 * p, "the joined run given back: {second:?}");
    assert_eq!(
      arena.resident_free_bytes(),
      0,
      "nothing left resident and free"
    );
  }

  /// Goal 93 (main's ruling of 2026-11-25: with short runs kept recorded, an idle daemon walked them at every idle pass
  /// for as long as they lived, its idle CPU and wakeups growing with fragmentation). Do: at a discard size of two pages,
  /// allocate three one-page blocks and write them; free the middle one and purge to the end, twice; then free the
  /// first, beside it, and purge again. Expect the two passes to walk nothing, no recorded run reaching the discard size,
  /// the short run kept recorded; and the third, the free having joined a run that long, to give back both pages. Red
  /// before: every pass walked the short run again.
  #[test]
  #[cfg_attr(miri, ignore)] // Miri models no madvise
  fn an_idle_purge_walks_nothing_while_no_recorded_run_reaches_the_discard_size() {
    let p = page();
    let mut arena = ChunkArena::new(p).discarding_from(2 * p);
    arena
      .add_region(Region::map(p * 4, p, false).unwrap())
      .unwrap();
    let blocks: Vec<Extent> = (0..3)
      .map(|_| arena.alloc(p, Owner::Volume).unwrap())
      .collect();
    for block in &blocks {
      arena.bytes_mut(*block).unwrap().fill(0xAB);
    }
    arena.free(blocks[1]).unwrap();
    for pass in 0..2 {
      let idle = purge_whole(&mut arena);
      assert_eq!(
        idle.visited, 0,
        "pass {pass}: nothing walked, no run long enough: {idle:?}"
      );
    }
    assert_eq!(
      arena.resident_free_bytes(),
      p,
      "the short run kept recorded"
    );
    arena.free(blocks[0]).unwrap();
    let third = purge_whole(&mut arena);
    assert_eq!(third.bytes, 2 * p, "the joined run given back: {third:?}");
  }

  #[test]
  fn an_idle_purge_resumes_across_calls_and_leaves_freed_bytes_zero() {
    let p = page();
    let mut arena = ChunkArena::new(p).discarding_from(p);
    arena
      .add_region(Region::map(p * 4, p, false).unwrap())
      .unwrap();
    let blocks: Vec<Extent> = (0..4)
      .map(|_| arena.alloc(p, Owner::Volume).unwrap())
      .collect();
    for (index, block) in blocks.iter().enumerate() {
      let value = u8::try_from(index + 1).unwrap();
      arena.bytes_mut(*block).unwrap().fill(value);
    }
    arena.free(blocks[0]).unwrap();
    arena.free(blocks[2]).unwrap();
    assert_eq!(arena.resident_free_bytes(), 2 * p);
    assert!(
      purge_to_the_end(&mut arena) > 1,
      "one block per call: the second took another"
    );
    assert_eq!(arena.resident_free_bytes(), 0);
    assert_eq!(arena.purge(1), Purged::default(), "nothing released since");
    let bytes = arena.slot(blocks[0].region).unwrap().region.bytes();
    assert!(
      all_are(bytes, 0, p, 0) && all_are(bytes, 2 * p, p, 0),
      "freed blocks read zero"
    );
    assert!(
      all_are(bytes, p, p, 2) && all_are(bytes, 3 * p, p, 4),
      "live blocks keep their bytes"
    );
  }

  /// A-205 against A-214 (main CI 42184319025: the Windows give-back test counted 118,337,536 of 134,217,728 deleted
  /// bytes given back). Do: free two blocks, purge one block a call so the pass stops between them, free a third block
  /// behind the pass's cursor (as a publication releases a delete's blocks while an interrupted pass waits for an idle
  /// tick), then purge to the end and once more. Expect every freed page given back and counted, and nothing left
  /// counted resident. Before the fix the pass's end set the resident count to what that pass had kept, zero here, so
  /// the block freed behind the cursor stayed resident and every later purge returned at once.
  #[test]
  fn a_block_freed_behind_an_unfinished_purge_still_goes_back() {
    let p = page();
    let mut arena = ChunkArena::new(p).discarding_from(p);
    arena
      .add_region(Region::map(p * 8, p, false).unwrap())
      .unwrap();
    let blocks: Vec<Extent> = (0..4)
      .map(|_| arena.alloc(p, Owner::Volume).unwrap())
      .collect();
    for block in &blocks {
      arena.bytes_mut(*block).unwrap().fill(7);
    }
    arena.free(blocks[1]).unwrap();
    arena.free(blocks[3]).unwrap();
    let first = arena.purge(1);
    assert!(
      first.more,
      "the pass stops between the two freed blocks: {first:?}"
    );
    arena.free(blocks[0]).unwrap();
    let given =
      first.bytes + purge_to_the_end_given(&mut arena) + purge_to_the_end_given(&mut arena);
    // Miri models no madvise, so under it no page goes back and the purge counts none; the count of what stays
    // resident holds either way.
    if !cfg!(miri) {
      assert_eq!(given, 3 * p, "every freed page goes back");
    }
    assert_eq!(
      arena.resident_free_bytes(),
      0,
      "nothing freed is left counted resident"
    );
    assert!(
      all_are(arena.bytes_mut(blocks[2]).unwrap(), 0, p, 7),
      "the live block keeps its bytes"
    );
  }

  /// A-105 / A-742 / AC-9.2 (goal 93 P7: `daemon::purge_if_idle` clears `give_back_keep` on `!purged.more`, and
  /// `staging::give_back_past` stops on `!purged.more`). Do: allocate four single-page blocks, free blocks 1 and 3,
  /// purge one block so the cursor pauses before block 3, free block 0 behind the cursor (setting `purge_owed`), then
  /// resume `purge(1)` to the end of the region and continue while `more` holds. Expect: the step finishing the first
  /// walk reports `more == true` because block 0 remains unvisited behind the cursor; the next step wraps around,
  /// purges block 0, leaves `resident_free_bytes() == 0`, and terminates with `more == false`; a further `purge(1)`
  /// visits zero runs and stays `more == false`.
  #[test]
  fn a_resumed_purge_hitting_the_end_with_frees_behind_its_cursor_reports_more_and_finishes() {
    let p = page();
    let mut arena = ChunkArena::new(p).discarding_from(p);
    arena
      .add_region(Region::map(p * 8, p, false).unwrap())
      .unwrap();
    let blocks: Vec<Extent> = (0..4)
      .map(|_| arena.alloc(p, Owner::Volume).unwrap())
      .collect();
    arena.free(blocks[1]).unwrap();
    arena.free(blocks[3]).unwrap();
    let first = arena.purge(1);
    assert!(first.more, "cursor pauses after block 1: {first:?}");
    arena.free(blocks[0]).unwrap();
    // Resuming reaches the end of the region after visiting block 3, while block 0 sits unpurged behind the cursor.
    let tail = arena.purge(1);
    assert!(
      tail.more,
      "end of resumed walk with a discardable block behind cursor must report more == true: {tail:?}"
    );
    assert_eq!(
      arena.resident_free_bytes(),
      p,
      "block 0 is still resident and free until the wrap-around walk visits it"
    );
    let wrap = arena.purge(1);
    assert!(
      !wrap.more,
      "wrap-around walk finishes block 0 and strictly terminates: {wrap:?}"
    );
    assert_eq!(
      arena.resident_free_bytes(),
      0,
      "all freed pages given back after wrap-around"
    );
    let idle = arena.purge(1);
    assert_eq!(
      idle,
      Purged::default(),
      "settled arena visits nothing and reports more == false"
    );
  }

  /// Builds a two-region arena whose purge cursor is paused inside wholly-free region `a` while region `b` still
  /// holds a single discardable free page.
  fn arena_with_paused_cursor_in_first_region(p: usize) -> (ChunkArena, u16) {
    let mut arena = ChunkArena::new(p).discarding_from(p);
    let region_a = arena
      .add_region(Region::map(p * 8, p, false).unwrap())
      .unwrap();
    let region_b = arena
      .add_region(Region::map(p * 8, p, false).unwrap())
      .unwrap();
    let in_a: Vec<Extent> = (0..8)
      .map(|_| arena.alloc(p, Owner::Volume).unwrap())
      .collect();
    let in_b: Vec<Extent> = (0..2)
      .map(|_| arena.alloc(p, Owner::Volume).unwrap())
      .collect();
    assert!(
      in_a.iter().all(|extent| extent.region == region_a)
        && in_b.iter().all(|extent| extent.region == region_b),
      "allocations fill region a before spilling into region b"
    );
    // Discard [2, 4) in `a` so freeing the remaining blocks leaves two disjoint runs: [0, 2) and [4, 8).
    arena.free(in_a[2]).unwrap();
    arena.free(in_a[3]).unwrap();
    let _ = arena.purge(usize::MAX);
    for at in [0usize, 1, 4, 5, 6, 7] {
      arena.free(in_a[at]).unwrap();
    }
    arena.free(in_b[0]).unwrap();
    let paused = arena.purge(1);
    assert!(
      paused.more,
      "purge(1) visits a's first run and pauses inside region a: {paused:?}"
    );
    (arena, region_a)
  }

  /// A-98 / A-105 / A-742 / AC-9.2: removing the region a paused purge cursor points into must not strand later
  /// regions' discardable free runs resident. Do: add two eight-page regions `a` and `b`, free non-contiguous runs in
  /// `a` and one page in `b`, pause `purge(1)` mid-region inside `a`, remove wholly-free region `a`, then resume
  /// `purge(usize::MAX)`. Expect: the resumed purge visits `b`'s discardable run, gives it back (`bytes == p` outside
  /// Miri), clears `resident_free_bytes()` to 0, settles with `more == false`, and a further `purge` visits nothing.
  #[test]
  fn a_removed_region_under_a_paused_purge_cursor_still_purges_later_regions() {
    let p = page();
    let (mut arena, region_a) = arena_with_paused_cursor_in_first_region(p);
    assert!(
      arena.remove_region(region_a).is_ok(),
      "wholly-free region a can be removed while cursor points into it"
    );
    let resumed = arena.purge(usize::MAX);
    assert_eq!(
      resumed.visited, 1,
      "resumed purge must visit region b's discardable free run: {resumed:?}"
    );
    assert!(
      !resumed.more,
      "resumed purge finishes region b and settles: {resumed:?}"
    );
    if !cfg!(miri) {
      assert_eq!(
        resumed.bytes, p,
        "region b's free page goes back to the OS: {resumed:?}"
      );
    }
    assert_eq!(
      arena.resident_free_bytes(),
      0,
      "no discardable free bytes remain resident after resuming past removed region a"
    );
    assert_eq!(
      arena.purge(usize::MAX),
      Purged::default(),
      "settled arena visits nothing on a subsequent purge"
    );
  }

  /// A-99, the reason the arena zeroes at all (no cross-tenant disclosure): a freed block is zeroed across **every**
  /// page of it, not merely its first. Do: for extents of one to eight pages, fill with a secret, free, and read the
  /// extent back; then allocate the same size again. Expect: every byte reads zero after the free, and the pages
  /// handed to the next tenant are zero too.
  ///
  /// Both existing scrub assertions allocate exactly one page (`arena.alloc(p, Owner::Volume)`), so a scrub that covered only the
  /// first page of a multi-page extent passed the whole suite. A content chunk is sixteen pages, and a freed chunk
  /// reallocated to another volume is precisely the path this zeroing exists to close, so one page of coverage was
  /// the wrong page count to stop at. Red-checked by capping the scrub at one page: this fails from two pages up.
  #[test]
  fn a_freed_extent_is_zeroed_across_every_one_of_its_pages() {
    const SECRET: u8 = 0xCD;
    let p = page();
    for pages in 1..=8usize {
      let mut arena = ChunkArena::new(p);
      arena
        .add_region(Region::map(p * 16, p, false).unwrap())
        .unwrap();
      let a = arena.alloc(p * pages, Owner::Volume).unwrap();
      arena.bytes_mut(a).unwrap().fill(SECRET);
      arena.free(a).unwrap();

      // The extent is at least what was asked for and may be more: the allocator rounds a three-page request
      // up, which this test found by asserting an exact length and being told otherwise. Assert over whatever
      // the extent actually spans — that is the memory a next tenant could receive.
      let after = arena.bytes(a);
      assert!(
        after.is_some_and(|b| b.len() >= p * pages && b.iter().all(|&x| x == 0)),
        "a freed {}-page extent is zeroed across all {:?} bytes of it; first byte still set: {:?}",
        pages,
        after.map(<[u8]>::len),
        after.and_then(|b| b.iter().position(|&x| x != 0))
      );

      let again = arena.alloc(p * pages, Owner::Volume).unwrap();
      assert!(
        arena
          .bytes(again)
          .is_some_and(|b| b.iter().all(|&x| x == 0)),
        "and the next tenant of those {} pages sees zeros, never the secret",
        pages
      );
    }
  }

  /// A-118, the arena's trim: do allocate a 16-page block, fill its first 5 pages and a byte of the sixth, trim it to
  /// that length, and read the span; expect the bytes back, 6 pages still allocated and 10 free, the tail free for any
  /// allocation; then free the trimmed block through its head and expect every byte of the region free and zero.
  #[test]
  fn a_trimmed_block_keeps_its_prefix_and_frees_whole() {
    let p = page();
    let mut arena = ChunkArena::new(p);
    arena
      .add_region(Region::map(p * 16, p, false).unwrap())
      .unwrap();
    let block = arena.alloc(p * 16, Owner::Volume).unwrap();
    let used = p * 5 + 1;
    arena.bytes_mut(block).unwrap()[..used].fill(7);
    // Two bytes past the kept prefix were written too: the trim must scrub them out of the freed tail.
    arena.bytes_mut(block).unwrap()[p * 6..p * 6 + 2].fill(9);
    let head = arena.trim(block, used, p * 6 + 2).unwrap().unwrap();
    assert_eq!(head.offset(), block.offset());
    assert!(
      arena
        .span(head, used)
        .unwrap()
        .iter()
        .all(|byte| *byte == 7),
      "the prefix reads back"
    );
    assert_eq!(arena.allocated_bytes(), p * 6);
    assert_eq!(arena.free_bytes(), p * 10);
    let tail = arena.alloc(p * 8, Owner::Volume).unwrap();
    assert_eq!(tail.offset(), p * 8, "the freed tail is allocatable");
    let bytes = arena.slot(head.region).unwrap().region.bytes();
    assert!(
      all_are(bytes, p * 6, p * 2, 0),
      "the written bytes past the prefix were scrubbed"
    );
    arena.free(tail).unwrap();
    arena.free_trimmed(head, used).unwrap();
    assert_eq!(arena.allocated_bytes(), 0);
    let bytes = arena.slot(head.region).unwrap().region.bytes();
    assert!(all_are(bytes, 0, p * 16, 0), "the kept bytes were scrubbed");
    assert!(
      arena.alloc(p * 16, Owner::Volume).is_ok(),
      "the region is one block again"
    );
  }

  /// §4.2 allocator rounding: do: allocate every length from one byte to four granules; expect each block to
  /// be exactly the length `block_len` charged for it before the allocation.
  #[test]
  fn block_len_is_the_block_alloc_takes() {
    let p = page();
    let mut arena = two_regions(p);
    // Every length to four granules is 65,536 allocate-and-free round trips on a 16 KiB page, which is minutes
    // interpreted. Miri is here for undefined behaviour, not for the rounding -- native runs still walk every
    // length -- so it strides. The page is a power of two and 61 is odd, so an interpreted sweep still lands on
    // every residue class the rounding can distinguish.
    let step = if cfg!(miri) { 61 } else { 1 };
    for len in (1..=p * 4).step_by(step) {
      let extent = arena.alloc(len, Owner::Volume).unwrap();
      assert_eq!(Some(extent.len()), arena.block_len(len), "len {len}");
      arena.free(extent).unwrap();
    }
  }

  #[test]
  fn extents_come_from_regions_in_order() {
    let p = page();
    let mut arena = two_regions(p);
    assert_eq!(arena.regions(), 2);
    let a = arena.alloc(p * 3, Owner::Volume).unwrap();
    assert_eq!((a.region(), a.offset(), a.len()), (0, 0, p * 4));
    let b = arena.alloc(p, Owner::Volume).unwrap();
    assert_eq!(b.region(), 1);
    assert_eq!(arena.allocated_bytes(), p * 5);
    arena.bytes_mut(b).unwrap()[0] = 9;
    assert_eq!(arena.bytes(b).unwrap()[0], 9);
    arena.free(a).unwrap();
    arena.free(b).unwrap();
    assert_eq!(arena.allocated_bytes(), 0);
    assert_eq!(arena.free_bytes(), p * 8);
    assert_eq!(arena.locked_bytes(), 0);
  }

  #[test]
  fn exhaustion_names_the_largest_free_extent_and_oversize_is_too_large() {
    let p = page();
    let mut arena = two_regions(p);
    let _a = arena.alloc(p * 4, Owner::Volume).unwrap();
    let _b = arena.alloc(p, Owner::Volume).unwrap();
    let refused = arena.alloc(p * 4, Owner::Volume);
    assert!(
      matches!(refused, Err(MemError::ArenaExhausted { largest_free, .. }) if largest_free == p * 2),
      "{refused:?}"
    );
    assert!(matches!(
      arena.alloc(p * 8, Owner::Volume),
      Err(MemError::TooLarge { .. })
    ));
  }

  #[test]
  fn a_region_smaller_than_a_granule_is_refused() {
    let p = page();
    let mut arena = ChunkArena::new(p * 2);
    assert!(matches!(
      arena.add_region(Region::map(p, p, false).unwrap()),
      Err(MemError::TooLarge { .. })
    ));
    assert!(matches!(
      arena.alloc(1, Owner::Volume),
      Err(MemError::ArenaExhausted {
        largest_free: 0,
        ..
      })
    ));
  }

  /// A-64 at the arena. Do: allocate a block in the second region, commit a capture, free it, and claim its
  /// neighbour in a fresh arena's same region. Expect: the free is deferred (still allocated, counted
  /// deferred), the next commit releases it; the claim lands exactly where named, and a claim in a region the
  /// arena lacks is refused `NoSuchRegion`.
  #[test]
  fn a_deferred_free_stays_allocated_until_the_commit_and_a_claim_lands_where_named() {
    let p = page();
    let mut arena = two_regions(p);
    let _fill = arena.alloc(p * 4, Owner::Volume).unwrap();
    let block = arena.alloc(p, Owner::Volume).unwrap();
    assert_eq!(block.region(), 1);
    arena.capture();
    arena.commit_capture();
    arena.free(block).unwrap();
    assert_eq!(arena.deferred_bytes(), p);
    assert_eq!(
      arena.allocated_bytes(),
      p * 5,
      "a deferred block is still allocated"
    );
    arena.capture();
    arena.commit_capture();
    assert_eq!(arena.deferred_bytes(), 0);
    assert_eq!(arena.allocated_bytes(), p * 4);

    let mut rebuilt = two_regions(p);
    let claimed = rebuilt.claim(1, p * 2, p * 2, Owner::Volume).unwrap();
    assert_eq!(
      (claimed.region(), claimed.offset(), claimed.len()),
      (1, p * 2, p * 2)
    );
    assert_eq!(rebuilt.allocated_bytes(), p * 2);
    assert!(matches!(
      rebuilt.claim(2, 0, p, Owner::Volume),
      Err(MemError::ForeignExtent {
        reason: ExtentRefusal::NoSuchRegion,
        ..
      })
    ));
  }

  /// A pool of regions under chosen ids: hands out the last returned first, as the anchor's pool may.
  struct TestPool {
    free: Vec<(u16, Region)>,
  }

  impl ExtentSource for TestPool {
    fn claim(&mut self, _want: usize) -> Option<(u16, Region)> {
      self.free.pop()
    }
    fn release(&mut self, id: u16, region: Region) {
      self.free.push((id, region));
    }
    fn refused(&self) -> u64 {
      0
    }
    fn available(&self) -> usize {
      self.free.iter().map(|(_, region)| region.len()).sum()
    }
  }

  /// Goal 93 P7 (main's ruling of 2026-11-25: P7's verdict rests on the arena's gauges, and
  /// `mem.gauge.content.arena_resident_free_bytes` read 116.7 MB against 33.6 MB mapped in the one-unit arm). Do: on an
  /// arena growing from a pool of regions, take a seeded mix of steps (allocate, growing from the pool when refused; free;
  /// free under a capture, then commit or abandon it; commit the live blocks; purge a block; shrink to what is held) and
  /// read the resident free count after each. Expect it always the bytes the regions record as freed and resident (what
  /// the purge walks), and never above the free bytes nor the capacity. Red before: a region shrunk away with freed
  /// blocks recorded left them counted, past the capacity once every region went; and a recovery's commit counted bytes
  /// no region recorded.
  #[test]
  fn the_resident_free_count_is_what_the_regions_record_through_growth_and_shrink() {
    let p = page();
    let mut arena = ChunkArena::new(p);
    arena.set_source(Box::new(TestPool {
      free: (1..=6u16)
        .map(|id| (id, Region::map(p * 16, p, false).unwrap()))
        .collect(),
    }));
    arena.published = true;
    let mut live: Vec<Extent> = Vec::new();
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = || {
      state ^= state << 13;
      state ^= state >> 7;
      state ^= state << 17;
      state
    };
    let (mut shrunk, mut committed_live) = (0usize, 0usize);
    for step in 0..3_000u32 {
      let kind = next() % 8;
      let (shrank, committed) = resident_free_step(&mut arena, &mut live, (kind, &mut next), p);
      shrunk += shrank;
      committed_live += usize::from(committed);
      assert_resident_free_is_recorded(&arena, step);
    }
    assert!(
      shrunk > 0 && committed_live > 0,
      "the mix shrank ({shrunk}) and committed live ({committed_live})"
    );
  }

  /// One step of [`the_resident_free_count_is_what_the_regions_record_through_growth_and_shrink`]'s seeded mix, chosen by
  /// `kind`: allocate (growing from the pool when refused), free, free under a capture then commit or abandon it, purge a
  /// block, or commit the live blocks or shrink to what is held. What it shrank, and whether it committed the live blocks.
  fn resident_free_step(
    arena: &mut ChunkArena,
    live: &mut Vec<Extent>,
    (kind, next): (u64, &mut dyn FnMut() -> u64),
    p: usize,
  ) -> (usize, bool) {
    let pick = |live: &Vec<Extent>, at: u64| usize::try_from(at).unwrap_or(usize::MAX) % live.len();
    match kind {
      0..=2 => {
        let len = p * (1 + (next() % 4) as usize);
        match arena.alloc(len, Owner::Volume) {
          Ok(extent) => live.push(extent),
          Err(_) => {
            arena.grow(len);
            if let Ok(extent) = arena.alloc(len, Owner::Volume) {
              live.push(extent);
            }
          }
        }
      }
      3 | 4 if !live.is_empty() => {
        let at = pick(live, next());
        arena.free(live.swap_remove(at)).unwrap();
      }
      5 if !live.is_empty() => {
        arena.capture();
        let at = pick(live, next());
        arena.free(live.swap_remove(at)).unwrap();
        if next() % 2 == 0 {
          arena.commit_capture();
        } else {
          arena.abandon_capture();
        }
      }
      6 => {
        arena.purge(1);
      }
      7 => {
        if next() % 4 == 0 {
          arena.commit_live();
          return (0, true);
        }
        return (arena.shrink(0), false);
      }
      _ => {}
    }
    (0, false)
  }

  /// After a step of the resident-free mix: the count is the bytes the regions record as freed and resident, and never
  /// above the free bytes nor the capacity.
  fn assert_resident_free_is_recorded(arena: &ChunkArena, step: u32) {
    let recorded: usize = arena.held().map(|slot| slot.dirty.recorded_bytes()).sum();
    let counted = arena.resident_free_bytes();
    assert_eq!(
      counted, recorded,
      "step {step}: the count is what the regions record"
    );
    assert!(
      counted <= arena.free_bytes() && counted <= arena.capacity(),
      "step {step}: {counted} resident free, past the free {} or the capacity {}",
      arena.free_bytes(),
      arena.capacity()
    );
  }

  fn pooled(p: usize, ids: &[u16]) -> ChunkArena {
    let mut arena = ChunkArena::new(p);
    arena.set_source(Box::new(TestPool {
      free: ids
        .iter()
        .map(|id| (*id, Region::map(p * 4, p, false).unwrap()))
        .collect(),
    }));
    arena
  }

  /// A-98: do grow an arena from a pool by more than one region's capacity, allocate, then free and shrink; expect the
  /// capacity to grow by whole regions under the pool's ids, an allocation named by the region's id, a region in use
  /// refused removal, the wholly free regions returned except what `keep_bytes` keeps, and a later growth taking the
  /// returned id again.
  #[test]
  fn an_arena_grows_from_its_pool_under_the_pools_ids_and_returns_free_regions() {
    let p = page();
    let mut arena = pooled(p, &[40, 7]);
    assert_eq!(arena.capacity(), 0);
    assert_eq!(arena.grow(p * 5), p * 8, "two whole regions");
    assert_eq!(arena.region_ids(), [7, 40]);
    assert_eq!(arena.grow(p), 0, "the pool is empty");
    let first = arena.alloc(p * 4, Owner::Volume).unwrap();
    let second = arena.alloc(p, Owner::Volume).unwrap();
    assert_eq!((first.region(), second.region()), (7, 40));
    assert!(matches!(
      arena.remove_region(40),
      Err(MemError::RegionInUse { region: 40, .. })
    ));
    returns_free_regions_to_the_pool(&mut arena, (first, second), p);
  }

  /// The return half of [`an_arena_grows_from_its_pool_under_the_pools_ids_and_returns_free_regions`]: `first` fills
  /// region 7 and `second` sits in region 40, each of four granules of `p`.
  fn returns_free_regions_to_the_pool(
    arena: &mut ChunkArena,
    (first, second): (Extent, Extent),
    p: usize,
  ) {
    arena.free(second).unwrap();
    assert_eq!(
      arena.shrink(0),
      p * 4,
      "only the wholly free region returns"
    );
    assert_eq!(arena.region_ids(), [7]);
    arena.free(first).unwrap();
    assert_eq!(arena.shrink(p * 4), 0, "keep_bytes keeps the last region");
    assert_eq!(arena.grow(p), p * 4);
    assert_eq!(
      arena.region_ids(),
      [7, 40],
      "the returned id is taken again"
    );
    assert!(matches!(
      arena.add_region_at(7, Region::map(p * 4, p, false).unwrap()),
      Err(MemError::RegionOccupied { region: 7 })
    ));
  }

  /// A pool of regions of several lengths that hands out the smallest covering what is wanted, else its largest, as the
  /// content pool's best fit does (A-848).
  struct FittingPool {
    free: Vec<(u16, Region)>,
  }

  impl ExtentSource for FittingPool {
    fn claim(&mut self, want: usize) -> Option<(u16, Region)> {
      let covering = self
        .free
        .iter()
        .enumerate()
        .filter(|(_, (_, region))| region.len() >= want)
        .min_by_key(|(_, (_, region))| region.len())
        .map(|(at, _)| at);
      let largest = self
        .free
        .iter()
        .enumerate()
        .max_by_key(|(_, (_, region))| region.len())
        .map(|(at, _)| at);
      let at = covering.or(largest)?;
      Some(self.free.remove(at))
    }
    fn release(&mut self, id: u16, region: Region) {
      self.free.push((id, region));
    }
    fn refused(&self) -> u64 {
      0
    }
    fn available(&self) -> usize {
      self.free.iter().map(|(_, region)| region.len()).sum()
    }
  }

  /// A best-fit pool whose granule and mapping lengths are expressed in host pages.
  fn arena_over_mapped_pages(
    page: usize,
    granule_pages: usize,
    mapping_pages: &[usize],
  ) -> ChunkArena {
    let mut arena = ChunkArena::new(page * granule_pages);
    let free = mapping_pages
      .iter()
      .enumerate()
      .map(|(index, pages)| {
        let id = u16::try_from(index).unwrap();
        (id, Region::map(page * pages, page, false).unwrap())
      })
      .collect();
    arena.set_source(Box::new(FittingPool { free }));
    arena
  }

  /// A-848, §4.2. Three granules of headroom need four usable granules in one buddy region.
  /// A three-granule mapping can supply only two. The idle trade takes the four-granule mapping.
  #[test]
  fn a_pool_claim_for_idle_headroom_uses_the_smallest_usable_extent() {
    let page = page();
    let mut arena = arena_over_mapped_pages(page, 1, &[3, 4, 16]);
    assert_eq!(arena.grow(page * 16), page * 16);
    let returned = arena.shrink_trading(page * 3);
    let headroom = arena.alloc(page * 3, Owner::Volume).unwrap();
    arena.free(headroom).unwrap();
    assert_eq!(
      (returned, arena.capacity()),
      (page * 12, page * 4),
      "the four-granule extent serves the allocation and returns the rest"
    );
  }

  /// A-98, §4.2. A one-byte request in a two-page-granule arena needs a two-page mapping.
  /// A further claim offered only a single page leaves that mapping available in the pool.
  #[test]
  fn a_pool_claim_for_growth_keeps_a_subgranule_mapping_available() {
    let page = page();
    let mut arena = arena_over_mapped_pages(page, 2, &[1, 2]);
    let first = arena.grow(1);
    let next = arena.grow(1);
    assert_eq!(
      (first, next, arena.claimable()),
      (page * 2, 0, page),
      "the first claim supplies one granule and the smaller mapping returns to the pool"
    );
    let block = arena.alloc(1, Owner::Volume).unwrap();
    arena.free(block).unwrap();
  }

  /// A-848, §4.2. Grow by three pages when one mapping can serve them. The other mapping
  /// stays available to another arena, including its tail outside the buddy's usable capacity.
  #[test]
  fn a_pool_claim_for_growth_uses_one_extent_when_it_covers_the_request() {
    let page = page();
    let mut arena = arena_over_mapped_pages(page, 1, &[3, 4]);
    let added = arena.grow(page * 3);
    let block = arena.alloc(page * 3, Owner::Volume).unwrap();
    arena.free(block).unwrap();
    assert_eq!((added, arena.claimable()), (page * 4, page * 3));
  }

  /// A-98, §4.2. A buddy arena with an invalid granule refuses growth. The pool can still
  /// supply the mapping it offered to another arena.
  #[test]
  fn a_pool_claim_for_an_invalid_granule_preserves_the_pool() {
    let page = page();
    let mut arena = arena_over_mapped_pages(page, 3, &[4]);
    assert_eq!(arena.grow(1), 0);
    assert_eq!(arena.claimable(), page * 4);
  }

  /// Main's ruling of 2026-11-22 (`a_bursts_extents_go_back_to_the_system_once_its_volume_is_gone`: a 1 GiB extent kept
  /// whole for 10 MiB of headroom). Do: over a pool of one 64-granule region and one 4-granule region, grow an arena by
  /// what 64 granules need, allocate and free one block, then give back idle capacity keeping one granule, with
  /// `shrink` and then with `shrink_trading`. Expect: `shrink` returns nothing (the one region is kept whole for the
  /// granule); `shrink_trading` returns the large region net of the small one it claimed in its place, leaving the
  /// arena holding the small region alone, never under the granule kept.
  #[test]
  fn an_idle_arena_trades_a_large_free_region_for_the_smallest_that_keeps_its_headroom() {
    let p = page();
    let mut arena = ChunkArena::new(p);
    arena.set_source(Box::new(FittingPool {
      free: vec![
        (3, Region::map(p * 4, p, false).unwrap()),
        (9, Region::map(p * 64, p, false).unwrap()),
      ],
    }));
    assert_eq!(
      arena.grow(p * 64),
      p * 64,
      "the burst's need takes the large region"
    );
    assert_eq!(arena.region_ids(), [9]);
    let block = arena.alloc(p, Owner::Volume).unwrap();
    arena.free(block).unwrap();
    assert_eq!(
      arena.shrink(p),
      0,
      "the one region is kept whole for one granule"
    );
    assert_eq!(
      arena.shrink_trading(p),
      p * 60,
      "the large region goes back, net of the small one claimed in its place"
    );
    assert_eq!(arena.region_ids(), [3]);
    assert!(arena.capacity() >= p, "never under what is kept");
  }

  /// A pool whose look at its free bytes counts `phantom` more than it can hand out: another arena claiming between an
  /// arena's look and its claims.
  struct RacedPool {
    pool: TestPool,
    phantom: usize,
  }

  impl ExtentSource for RacedPool {
    fn claim(&mut self, want: usize) -> Option<(u16, Region)> {
      self.pool.claim(want)
    }
    fn release(&mut self, id: u16, region: Region) {
      self.pool.release(id, region);
    }
    fn refused(&self) -> u64 {
      0
    }
    fn available(&self) -> usize {
      self.pool.available().saturating_add(self.phantom)
    }
  }

  /// A-98, §4.2 ("refused whole, with nothing changed"). Do: over a pool of two four-granule regions, make room for
  /// twelve granules, then for six. Expect: the first claims nothing (the pool cannot cover it, and the admission it is
  /// for is refused whatever is claimed), leaving both regions in the pool; the second claims both. Before 2026-10-09
  /// the first claimed both regions on its way to a refusal.
  #[test]
  fn making_room_the_pool_cannot_cover_claims_nothing() {
    let p = page();
    let mut arena = pooled(p, &[3, 9]);
    let mut budget = crate::budget::ShardBudget::new(0, 0);
    let refused = arena.make_room(&mut budget, u64::try_from(p * 12).unwrap());
    assert_eq!((refused, arena.capacity(), budget.capacity()), (0, 0, 0));
    assert_eq!(arena.claimable(), p * 8, "both regions stay in the pool");
    let admitted = arena.make_room(&mut budget, u64::try_from(p * 6).unwrap());
    assert_eq!(admitted, u64::try_from(p * 8).unwrap(), "two whole regions");
    assert_eq!(budget.capacity(), admitted);
  }

  /// §4.2 (2026-10-09): a growth from the pool takes on the pressure debt. Do: over a pool of two four-granule regions,
  /// owe a debt of four granules and make room for two. Expect both regions claimed (two granules and the debt need
  /// more than one), the hold four granules and no debt left; with the debt larger than the pool can add beside the
  /// admission, nothing claimed.
  #[test]
  fn making_room_takes_on_the_pressure_debt() {
    let p = page();
    let granules = |n: usize| u64::try_from(p * n).unwrap();
    let mut arena = pooled(p, &[1, 2]);
    let mut budget = crate::budget::ShardBudget::new(0, 0);
    budget.set_pressure(0, granules(7));
    assert_eq!(
      arena.make_room(&mut budget, granules(2)),
      0,
      "nine granules exceed the pool"
    );
    assert_eq!(arena.claimable(), p * 8);
    budget.set_pressure(0, granules(4));
    assert_eq!(arena.make_room(&mut budget, granules(2)), granules(8));
    assert_eq!((budget.hold(), budget.debt()), (granules(4), 0));
  }

  /// A-98, §4.2. Do: over a pool that looks one granule larger than it is (another arena claimed between the look and
  /// the claims), make room for all it looks to hold. Expect: nothing kept — the regions claimed go back to the pool,
  /// the arena's capacity and the budget unchanged.
  #[test]
  fn room_another_arena_took_first_returns_what_was_claimed() {
    let p = page();
    let mut arena = ChunkArena::new(p);
    arena.set_source(Box::new(RacedPool {
      pool: TestPool {
        free: [5u16, 6]
          .iter()
          .map(|id| (*id, Region::map(p * 4, p, false).unwrap()))
          .collect(),
      },
      phantom: p,
    }));
    let mut budget = crate::budget::ShardBudget::new(0, 0);
    let added = arena.make_room(&mut budget, u64::try_from(p * 9).unwrap());
    assert_eq!((added, arena.capacity(), budget.capacity()), (0, 0, 0));
    assert_eq!(arena.regions(), 0);
    assert_eq!(
      arena.claimable(),
      p * 9,
      "both regions are back, as the look counts them"
    );
  }

  /// A-98 recovery: do add a region under a high id to a fresh arena and claim a block in it; expect the claim to land
  /// at the named id and offset, and a free of it to return the arena to empty.
  #[test]
  fn a_block_is_claimed_in_a_region_added_under_its_id() {
    let p = page();
    let mut arena = ChunkArena::new(p);
    arena
      .add_region_at(300, Region::map(p * 4, p, false).unwrap())
      .unwrap();
    let claimed = arena.claim(300, p * 2, p, Owner::Volume).unwrap();
    assert_eq!((claimed.region(), claimed.offset()), (300, p * 2));
    assert!(arena.holds(claimed));
    arena.free(claimed).unwrap();
    assert_eq!(arena.allocated_bytes(), 0);
    assert!(arena.remove_region(300).is_ok());
    assert_eq!(arena.regions(), 0);
  }

  /// A-64 with a published arena (2026-10-10). Do: in an unpublished arena and in a published one, each of two regions
  /// of sixteen pages, allocate blocks, free one, capture, commit, allocate again, and capture; and claim a block in a
  /// fresh region of each, as recovery does, then capture. Expect: both arenas name exactly the same blocks at every
  /// capture; the unpublished arena's captures scanned every granule of its three regions once, the published arena's
  /// none — the scan gone, not moved.
  #[test]
  fn a_published_arena_names_what_a_scanning_one_names_and_scans_nothing() {
    let p = page();
    let mut scanning = arena_of_regions(p, false);
    let mut published = arena_of_regions(p, true);
    compare_captures(&mut scanning, &mut published, p);
    let claimed_a = claim_in_a_fresh_region(&mut scanning, p);
    let claimed_b = claim_in_a_fresh_region(&mut published, p);
    assert!(scanning.imaged(claimed_a) && published.imaged(claimed_b));
    let granules = u64::try_from((REGIONS + 1) * PAGES).unwrap();
    assert_eq!(
      scanning.scanned_granules(),
      granules,
      "each region scanned once"
    );
    assert_eq!(published.scanned_granules(), 0, "no region scanned");
  }

  /// Shape: the regions [`arena_of_regions`] adds, and the pages each holds.
  const REGIONS: usize = 2;
  /// Shape: see [`REGIONS`].
  const PAGES: usize = 16;

  /// An arena of [`REGIONS`] regions of [`PAGES`] pages each, published or not.
  fn arena_of_regions(p: usize, published: bool) -> ChunkArena {
    let arena = ChunkArena::new(p);
    let mut arena = if published { arena.published() } else { arena };
    for _ in 0..REGIONS {
      arena
        .add_region(Region::map(p * PAGES, p, false).unwrap())
        .unwrap();
    }
    arena
  }

  /// The same allocations, free, captures and commit in both arenas; both must name the same blocks.
  fn compare_captures(scanning: &mut ChunkArena, published: &mut ChunkArena, p: usize) {
    let mut held: Vec<(Extent, Extent)> = [p, 2 * p, p, 4 * p]
      .into_iter()
      .map(|len| {
        (
          scanning.alloc(len, Owner::Volume).unwrap(),
          published.alloc(len, Owner::Volume).unwrap(),
        )
      })
      .collect();
    let (gone_a, gone_b) = held.remove(1);
    scanning.free(gone_a).unwrap();
    published.free(gone_b).unwrap();
    for arena in [&mut *scanning, &mut *published] {
      arena.capture();
      arena.commit_capture();
    }
    held.push((
      scanning.alloc(p, Owner::Volume).unwrap(),
      published.alloc(p, Owner::Volume).unwrap(),
    ));
    scanning.capture();
    published.capture();
    for (a, b) in &held {
      assert_eq!(scanning.imaged(*a), published.imaged(*b), "{a:?} / {b:?}");
      assert!(
        published.imaged(*b),
        "a live block is named by the open capture"
      );
    }
    assert!(!published.imaged(gone_b) && !scanning.imaged(gone_a));
    scanning.commit_capture();
    published.commit_capture();
  }

  /// Recovery's shape: a fresh region added, a block in it claimed, a capture; the claimed block.
  fn claim_in_a_fresh_region(arena: &mut ChunkArena, p: usize) -> Extent {
    let id = arena
      .add_region(Region::map(p * PAGES, p, false).unwrap())
      .unwrap();
    let claimed = arena.claim(id, 2 * p, 2 * p, Owner::Volume).unwrap();
    arena.capture();
    claimed
  }
}
