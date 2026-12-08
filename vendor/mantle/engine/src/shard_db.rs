//! One shard's engine (docs/design/engine-structure.md §2, §6, §8): the memtable, and the trunk
//! of branches in the shard's store. A put or delete goes to the memtable; a get reads the
//! memtable, the one being packed, then the trunk.
//!
//! Maintenance runs on the shard's own worker, a slice at a time, never all at once on the put
//! that fills a memtable (SILK, Balmau et al., USENIX ATC 2019: flushes first, compaction spread
//! so no put waits on it; SplinterDB, Conway et al., USENIX ATC 2020: incorporation and bundle
//! compactions as separate tasks). A full memtable goes to a maintenance worker that sorts the
//! copy of its arena it kept and builds its branch, frozen and read until the branch is back
//! (research/40 §4); with no worker, or none free when one must finish, the shard packs it
//! itself as the packing memtable. A cleared one takes the puts. Each put then does its share of
//! two debts, each over the room it must be paid within:
//! - the packing memtable's entries, before the new one fills (`room`, its arena bytes left);
//! - the trunk's maintenance, before `fanout` packed memtables wait on it (`room` and a memtable
//!   for each further one that may wait).
//!
//! A put of `b` bytes does `debt · b / room` of a debt: paid at that rate, it is paid when the
//! room runs out. Maintenance's compactions are owed only once planned, so a debt can still be
//! owed when a memtable fills; that put pays it whole, a stall the engine counts.
//!
//! Durability is the Raft log's (§2): the engine applies committed entries and makes its state
//! durable by checkpoints. A checkpoint packs the memtable into the trunk, writes the trunk's
//! image, and names it with the last applied Raft index in the store's superblock; recovery
//! opens the newest checkpoint and the caller replays the log from the index after it.

use crate::branch::filter::Keys;
use crate::branch::{Branch, Builder, Op};
use crate::error::Error;
use crate::memtable::hashed::{HashMem, Walk, entry_bytes};
use crate::rows::Rows;
use crate::scan::{BorrowedScanMerge, ScanMerge};
use crate::store::{Config, IntoFile, Store};
use crate::trunk::pool::{self, Back, Growth, Job, Owner, Pool, SortPack, Spawn, Ticket, Work};
use crate::trunk::{Source, Trunk, TrunkConfig};
use crate::util::reuse;
use hyper_block::block::BlockFile;
use std::collections::{BTreeMap, VecDeque};

/// Filter and memtable hash of `key`: callers that stage rows in a hash-indexed overlay can
/// compute this once and pass it through [`ShardDb::get_hashed`] and [`SortedBatch::visit`]
/// without hashing the key a second time.
#[inline]
pub fn key_hash(key: &[u8]) -> u64 {
    crate::branch::filter::hash(key)
}

/// A strictly ascending, duplicate-free batch of writes (`Some(value)` = put, `None` = delete),
/// visited without per-entry allocation by [`ShardDb::prepare_sorted_batch`] and
/// [`ShardDb::commit_sorted_batch`].
pub trait SortedBatch {
    /// Number of distinct keys in the batch.
    fn len(&self) -> usize;

    /// Whether the batch holds no entries.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// First and last keys in ascending order (`None` when empty).
    fn bounds(&self) -> Option<(&[u8], &[u8])>;

    /// Visits every `(key, value, hash)` in strictly ascending key order, stopping on error.
    /// `hash` must equal [`key_hash(key)`].
    fn visit<'a>(
        &'a self,
        f: impl FnMut(&'a [u8], Option<&'a [u8]>, u64) -> Result<(), Error>,
    ) -> Result<(), Error>;
}

impl SortedBatch for BTreeMap<Vec<u8>, Option<Vec<u8>>> {
    fn len(&self) -> usize {
        BTreeMap::len(self)
    }

    fn bounds(&self) -> Option<(&[u8], &[u8])> {
        let (first, _) = self.first_key_value()?;
        let (last, _) = self.last_key_value()?;
        Some((first.as_slice(), last.as_slice()))
    }

    fn visit<'a>(
        &'a self,
        mut f: impl FnMut(&'a [u8], Option<&'a [u8]>, u64) -> Result<(), Error>,
    ) -> Result<(), Error> {
        for (key, value) in self {
            let k = key.as_slice();
            f(k, value.as_deref(), key_hash(k))?;
        }
        Ok(())
    }
}

/// A batch [`ShardDb::prepare_batch`] or [`ShardDb::prepare_sorted_batch`] made ready to take
/// effect, to commit or give back.
#[must_use]
#[derive(Debug)]
pub struct PreparedBatch(Prepared);

/// Where a prepared batch goes: nowhere, into the active memtable's room, or into the trunk as
/// the branch it was packed into.
#[derive(Debug)]
enum Prepared {
    Empty,
    Memtable { bytes: usize, len: usize },
    Branch(Branch),
}

/// What a batch takes: the memtable bytes its entries would, its keys, and whether any is a put
/// (a deletion is taken while the trunk's metadata is full; [`ShardDb::set_metadata_limit`]).
struct BatchShape {
    bytes: usize,
    keys: u64,
    len: usize,
    puts: bool,
}

impl BatchShape {
    /// `writes`' shape, validated for key/value bounds, strictly ascending key order, count, and
    /// `(first, last)` bounds before any mutation.
    fn of<B: SortedBatch>(writes: &B) -> Result<Self, Error> {
        let Some((expected_first, expected_last)) = writes.bounds() else {
            return if writes.is_empty() {
                Ok(Self {
                    bytes: 0,
                    keys: 0,
                    len: 0,
                    puts: false,
                })
            } else {
                Err(Error::InvalidArgument {
                    what: "a batch whose bounds do not match its length",
                })
            };
        };
        let mut bytes = 0usize;
        let mut puts = false;
        let mut count = 0usize;
        let mut prev: Option<&[u8]> = None;
        writes.visit(|key, value, _| {
            if count == 0 && key != expected_first {
                return Err(Error::InvalidArgument {
                    what: "a batch whose first key does not match its bounds",
                });
            }
            if let Some(prev_key) = prev
                && prev_key >= key
            {
                return Err(Error::InvalidArgument {
                    what: "a batch not in strictly ascending key order",
                });
            }
            let value_len = value.map_or(0, <[u8]>::len);
            u16::try_from(key.len()).map_err(|_| Error::InvalidArgument {
                what: "a key past 64 KiB",
            })?;
            u32::try_from(value_len).map_err(|_| Error::InvalidArgument {
                what: "a value past 4 GiB",
            })?;
            bytes = entry_bytes(key.len(), value_len)
                .and_then(|entry| bytes.checked_add(entry))
                .ok_or(Error::InvalidArgument {
                    what: "an entry past the address space",
                })?;
            puts |= value.is_some();
            count = count.saturating_add(1);
            prev = Some(key);
            Ok(())
        })?;
        if count != writes.len() || prev != Some(expected_last) {
            return Err(Error::InvalidArgument {
                what: "a batch whose count or last key does not match its bounds",
            });
        }
        Ok(Self {
            bytes,
            keys: u64::try_from(count).unwrap_or(u64::MAX),
            len: count,
            puts,
        })
    }
}

/// `writes` added to `builder` in strictly ascending key order, using each entry's precomputed
/// filter hash, then its tree sealed and its filter written whole.
fn fill_batch<F: BlockFile, B: SortedBatch>(
    builder: &mut Builder,
    store: &mut Store<F>,
    writes: &B,
) -> Result<(), Error> {
    writes.visit(|key, value, h| {
        let (op, bytes) = match value {
            Some(value) => (Op::Put, value),
            None => (Op::Delete, &[][..]),
        };
        builder.add_hashed(store, key, op, bytes, crate::branch::filter::hash32(h))
    })?;
    builder.seal(store)?;
    if builder.write_filter(store, u64::MAX)? {
        Ok(())
    } else {
        Err(Error::InvalidArgument {
            what: "a batch's filter left unwritten",
        })
    }
}

/// The time maintenance took on the put path: packing memtables into branches, the trunk's
/// steps, and the stalls, a put paying a debt whole because its room ran out; in total and at the
/// most for one slice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlushStats {
    /// Memtables packed.
    /// Of the memtables packed, those a maintenance worker built ([`ShardDb::set_workers`]).
    pub fed: u64,
    /// The most memtables frozen at once, fed whole to their workers and awaiting their branches.
    pub frozen_most: u64,
    /// Frozen memtables whose worker failed, packed again on the shard.
    pub repacked: u64,
    pub flushes: u64,
    /// Nanoseconds packing, in all and at the most a slice.
    pub pack_ns: u64,
    pub pack_max_ns: u64,
    /// Nanoseconds in the trunk's steps, in all and at the most a slice.
    pub incorporate_ns: u64,
    pub incorporate_max_ns: u64,
    /// Nanoseconds finishing packed memtables: the walk's rest, the last pages and the filter.
    pub pack_finish_ns: u64,
    /// The largest share of each debt one put was given: entries to pack, keys to merge.
    pub pack_share_most: u64,
    pub trunk_share_most: u64,
    /// Stalls, and their nanoseconds in all and at the most.
    pub stalls: u64,
    pub stall_ns: u64,
    pub stall_max_ns: u64,
    /// Nanoseconds in memtable inserts, in rotations (a full memtable handed to packing, its
    /// stall included), and in forgetting freed pages: in all, timed only as the rest are.
    /// Memtables rotated: filled, and handed to packing.
    pub rotations: u64,
    pub insert_ns: u64,
    pub rotate_ns: u64,
    pub forget_ns: u64,
    /// Nanoseconds the active memtable's order work took inside puts (its paced sorts and
    /// merges), and retiring a packed memtable for reuse (clearing it and its index): timed
    /// only as the rest are.
    pub order_ns: u64,
    pub retire_ns: u64,
    /// Entries the active memtables' paced order work moved inside puts, counted always: none
    /// while workers sort the memtables and no scan reads them (research/40 §4).
    pub order_moves: u64,
    /// A runtime task's idle slices ([`ShardDb::idle_paced_step`]) and the work units they did.
    pub idle_slices: u64,
    pub idle_units: u64,
    /// Looks a budget that follows the machine took at it ([`ShardDb::look_machine`]).
    pub looks: u64,
    /// The record cache's gets served and missed, its misses on keys its ghost named, and its
    /// bytes held and allowed, when the shard has one (set as the stats are taken).
    pub record_hits: u64,
    pub record_misses: u64,
    pub record_ghost_hits: u64,
    pub record_held: u64,
    pub record_bytes: u64,
    /// The packed memtables kept readable for gets, the bytes they hold, and the gets they
    /// answered ([`ShardDb`]'s kept memtables, research/51).
    pub kept: u64,
    pub kept_bytes: u64,
    pub kept_hits: u64,
    /// Of the kept memtables, those the index a get probes covers (research/51 §7).
    pub kept_covered: u64,
    /// Gets of keys no kept memtable held, answered without the trunk while they held every
    /// record it does (research/51 §8).
    pub kept_absent: u64,
    /// Puts whose trunk share waited for its input reads: the last memtable before a rotation
    /// would stall ([`ShardDb::put`]'s pacing).
    pub waited_steps: u64,
}

/// What the kept memtables say of a key: its newest entry's operation; that none holds it; or,
/// when the index named another key of its hash, nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeptAnswer {
    Found(Op),
    Absent,
    Unknown,
}

/// A memtable kept readable for gets: the memtable, its number among the kept ones (`crate::kept`
/// numbers them by a counter that wraps), and the entries its key list held, which giving it
/// back leaves in the indexes until a sweep.
#[derive(Debug)]
struct KeptMem {
    mem: HashMem,
    number: u32,
    keys: u64,
}

/// A memtable read in key order from a seek, its next entry held in buffers it reuses: one
/// source of a scan.
#[derive(Debug)]
struct MemCursor {
    walk: Walk,
    key: Vec<u8>,
    op: Op,
    value: Vec<u8>,
    valid: bool,
}

impl MemCursor {
    /// A cursor at no entry, allocating nothing.
    fn empty() -> Self {
        Self {
            walk: Walk::default(),
            key: Vec::new(),
            op: Op::Put,
            value: Vec::new(),
            valid: false,
        }
    }

    /// Moves to `mem`'s first entry at or past `from`, its buffers kept.
    fn seek(&mut self, mem: &HashMem, from: &[u8]) -> Result<(), Error> {
        mem.walk_from_into(from, &mut self.walk)?;
        self.advance(mem)
    }

    fn key(&self) -> Option<&[u8]> {
        if self.valid {
            Some(self.key.as_slice())
        } else {
            None
        }
    }

    /// Moves to the next entry, none past the last.
    fn advance(&mut self, mem: &HashMem) -> Result<(), Error> {
        let Self {
            walk,
            key,
            op,
            value,
            valid,
        } = self;
        *valid = false;
        mem.walk_some(walk, 1, |k, o, v| {
            key.clear();
            key.extend_from_slice(k);
            value.clear();
            value.extend_from_slice(v);
            *op = o;
            *valid = true;
            Ok(())
        })?;
        Ok(())
    }
}

/// A full memtable being packed, read until it is: one whose arena copy waits for a worker to
/// sort and pack it (`sort`), handed to the first free; or one the shard packs itself a slice at
/// a time, its order paid and walked into its own `builder`, when the shard has no workers, the
/// memtable kept no copy, or it must be finished with no worker free.
#[derive(Debug)]
struct Packing {
    mem: HashMem,
    sort: Option<SortPack>,
    /// The walk in key order, opened once the memtable's order work is paid: its runs do not
    /// change after.
    walk: Option<Walk>,
    builder: Option<Builder>,
    packed: usize,
    /// When it began packing: its rotation.
    since: std::time::Instant,
}

/// A full memtable handed to the worker that sorts and packs it: still read until the worker's
/// branch is back and every older memtable's branch has gone to the trunk before it, since
/// pending branches are read newest first. Its job's ticket, the extents granted the job, the
/// worker's result once back, when it began packing, its first failure, and the bytes of its
/// sorted packing's buffers, out with the worker. A failed input stays readable and never
/// retires past its older predecessors ([`ShardDb::retire`]). Its ticket is none once its job
/// was refused for want of extents with nothing lost ([`ShardDb::requeue`]): no job is
/// out for it, and the shard packs it ([`ShardDb::pack_refused_front`]).
#[derive(Debug)]
struct Frozen {
    mem: HashMem,
    ticket: Option<Ticket>,
    grant: Vec<u64>,
    back: Option<Back>,
    since: std::time::Instant,
    error: Option<Error>,
    sorting: usize,
}

/// A sorted packing offered to the workers ([`ShardDb::offer_sort`]): taken by one, with its
/// job's ticket, the extents granted the job and the bytes of its buffers out with the worker; or
/// kept, back, when none is free now or the file must grow first.
enum SortOffer {
    Taken {
        ticket: Ticket,
        grant: Vec<u64>,
        sorting: usize,
    },
    Kept(SortPack),
}

/// A builder for `mem`'s branch, made before the memtable closes, so a refusal leaves it open.
fn packing_builder<F: BlockFile>(store: &mut Store<F>, mem: &HashMem) -> Result<Builder, Error> {
    let keys = Keys::Exactly(u64::try_from(mem.len()).unwrap_or(u64::MAX));
    let mut builder = Builder::new(store, keys)?;
    // Every key of the memtable shares what it kept of its first key's.
    if let Err(error) = builder.set_shared(mem.skip()) {
        builder.abort(store)?;
        return Err(error);
    }
    Ok(builder)
}

impl Frozen {
    /// Whether its worker result or retained failure is ready to report.
    fn ready(&self) -> bool {
        self.back.is_some() || self.error.is_some()
    }

    /// Whether its job is out on a worker, its result still to come: what a wait for a packing
    /// worker's branch waits for. One refused and left for the shard to pack is not.
    fn out(&self) -> bool {
        self.ticket.is_some() && !self.ready()
    }
}

/// Whether a packing worker's result is a refusal for want of extents with nothing lost on the
/// device: its memtable may be packed again, no failure to report.
fn refused_for_extents(back: &Back) -> bool {
    back.physical_error.is_none() && back.result.as_ref().is_err_and(Error::wants_extents)
}

/// Whether a packing worker's result may be given up for its memtable to be packed again with
/// nothing lost: refused for want of extents, or packed with nothing lost on the device.
fn packs_again(back: &Back) -> bool {
    back.physical_error.is_none() && back.result.as_ref().err().is_none_or(Error::wants_extents)
}

/// The failure a packing worker's job came back with, one lost on the device first.
fn back_failure(back: &Back) -> Option<Error> {
    back.physical_error
        .as_ref()
        .or_else(|| back.result.as_ref().err())
        .cloned()
}

impl Packing {
    /// The keys' worth of packing left: entries to pack, then the branch's filter pages, each at
    /// its worth in keys, for one the shard packs; one, the hand-off a put's share tries, for one
    /// waiting for a worker.
    fn left(&self) -> u64 {
        if self.sort.is_some() {
            return 1;
        }
        let entries = u64::try_from(self.mem.len().saturating_sub(self.packed)).unwrap_or(u64::MAX);
        let order = u64::try_from(self.mem.debt()).unwrap_or(u64::MAX);
        let filter = self
            .builder
            .as_ref()
            .map_or(0, |b| b.filter_pages_left().saturating_mul(b.page_keys()));
        filter.saturating_add(entries).saturating_add(order)
    }
}

/// The batches a device's issuer of `depth` is started for (`Issuer::start_for`) to hold a
/// shard that keeps `shard_batches` out and its maintenance workers, each with `depth` out
/// (`ShardDb::attach`), up to the cores they may use: within it a submission never waits for
/// the issuer's inbox.
pub fn issuer_batches(shard_batches: usize, depth: usize) -> usize {
    shard_batches.saturating_add(Pool::cores().saturating_mul(depth))
}

/// What a shard whose budget follows the machine knows of it ([`ShardDb::follow`],
/// docs/research/65).
#[derive(Debug)]
struct Follow {
    /// The shard's share of what the machine has for its ranges: the most its budget and its
    /// own holdings outside it are together.
    bound: usize,
    /// The most its budget was at the last look: the bound less those holdings, its memtables
    /// and its branches' metadata as held.
    cap: usize,
    /// The shares the machine's room is divided into.
    shares: usize,
    /// The process's memory outside the shard's account at the last look ([`ShardDb::look_machine`]).
    last: Option<usize>,
    /// The scans made and the entries the trunk merged as of the last look: the work after which
    /// the next is due ([`ShardDb::look_when_due`]).
    scans: u64,
    merged: u64,
    /// The workers' messages taken as of the last look (`Trunk::pool_accepted`): an idle shard
    /// looks again once one has come back ([`ShardDb::look_when_idle`]).
    accepted: u64,
    /// The most the process's memory outside the shard's account grew between two looks: its
    /// resident memory less the budget's regions, the kept memtables and the memtables in
    /// flight (the branches' metadata, workers' builders and spans, the allocator's free lists,
    /// other shards' growth).
    grew_most: usize,
}

/// A runtime task's rotation, resumed before its entry is inserted. Its overlap bound is
/// measured once, not again after waiting for a worker.
#[derive(Debug)]
struct Rotation {
    started: std::time::Instant,
    finish_packing: bool,
    most: Option<usize>,
    stalled: bool,
}

/// One retained durability operation. Its index and phases survive a canceled borrowed wait.
#[derive(Debug)]
struct Checkpoint {
    applied: u64,
    phase: CheckpointPhase,
    error: Option<Error>,
}

#[derive(Clone, Copy, Debug)]
enum CheckpointPhase {
    Flush,
    Save,
    Metadata(u64),
}

/// A shard's engine over a store.
#[derive(Debug)]
pub struct ShardDb<F: BlockFile> {
    store: Store<F>,
    mem: HashMem,
    packing: Option<Packing>,
    rotation: Option<Rotation>,
    checkpoint: Option<Checkpoint>,
    /// Terminal worker cleanup leaves active entries unflushed, as the synchronous Stop did.
    stopping: bool,
    terminal_error: Option<Error>,
    terminal_done: bool,
    /// Memtables fed whole to their packing workers, oldest first ([`Frozen`]); at most
    /// [`Self::frozen_most`].
    frozen: VecDeque<Frozen>,
    /// When the active memtable began filling, how long the last one took to fill, and how long
    /// the last packing took from its rotation to its branch: what bounds the memtables in
    /// flight ([`Self::frozen_most`]).
    rotated: Option<std::time::Instant>,
    fill_ns: u64,
    pack_ns: u64,
    /// A cleared memtable for the next fill, its arena kept.
    spare: Option<HashMem>,
    /// Packed memtables kept readable for gets, oldest first (research/51). Each one's branch is
    /// in the trunk, and every memtable packed after a kept one is kept, frozen, packing or
    /// active, so the first version a get finds newest first is the newest, and a key none of
    /// them holds is read from the trunk. They hold memory the budget leaves idle and give it
    /// back oldest first ([`Self::fit_kept`]), as F2's hot log evicts at its head.
    kept: std::collections::VecDeque<KeptMem>,
    /// The bytes the kept memtables and the key lists home hold ([`HashMem::memory`],
    /// `KeyList::bytes`).
    kept_bytes: usize,
    /// Gets a kept memtable answered, and gets of keys none held answered so while they hold
    /// every record the trunk does.
    kept_hits: u64,
    kept_absent: u64,
    /// The page cache's refusals for want of the machine's memory at the last look: one since
    /// gives a kept memtable back.
    kept_refused: u64,
    /// The most a get grows the caches by, a page cache chunk and a record cache page, taken at
    /// the last full look ([`Self::fit_kept`]): room kept memtables leave them.
    kept_step: usize,
    /// What the budget's regions held at the last look, and the kept memtables with their lists
    /// and indexes: more since, and they look again ([`Self::kept_crowded`]).
    kept_seen: usize,
    kept_seen_held: usize,
    /// The entry buffers the last kept memtable shed, for the next memtable a fill starts new.
    kept_shed: Option<crate::memtable::hashed::Bufs>,
    /// The key lists of kept memtables not yet taken by both indexes, oldest first.
    kept_lists: std::collections::VecDeque<(u32, crate::kept::KeyList)>,
    /// The index over kept memtables a get probes (research/51 §7), and the other, home while
    /// not out on a worker taking the memtables kept since it last went (`kept_out`); the two
    /// take turns, so a get never waits for an index and the shard never lends the one it reads.
    kept_index: Option<crate::kept::KeptIndex>,
    kept_spare: Option<crate::kept::KeptIndex>,
    kept_out: bool,
    /// The bytes the index out on a worker held when it went.
    kept_out_bytes: usize,
    /// The next kept memtable's number.
    kept_next: u32,
    /// Whether the kept memtables hold every record the trunk does: from a shard made empty, while
    /// every memtable packed has been kept and none given back. A key no memtable holds and no
    /// kept one holds is then held by none, and its get reads no further (research/51 §8).
    kept_whole: bool,
    /// Whether the last operation made inline was a calm get ([`Self::get_calm`]): it changed
    /// nothing whether maintenance is owed reads, so the look after it is the one before it.
    calm: bool,
    /// Entries of the key lists of every memtable given back: an index swept when this much has
    /// gone stale since its last sweep is more than half of what it holds.
    kept_gone: u64,
    /// Key list buffers no index needs, for the next packings and lists.
    kept_free: Vec<crate::kept::KeyList>,
    /// Sorted packings back from their workers, their buffers for the next memtables' mirrors
    /// and sorts: no more than were ever out at once with the active memtable's, and at most a
    /// worker's packing each beside it ([`Self::keep_sort_pack`]).
    sort_spares: Vec<SortPack>,
    /// Whether the active memtable orders itself as it fills: only for scans, which read its
    /// order, since a worker sorts its mirror for its packing. A scan into it, or since the last
    /// rotation, has it ordered (research/40 §4).
    order_paced: bool,
    scans_at_rotation: u64,
    mem_limit: usize,
    trunk: Trunk,
    /// Work owed but not yet whole, in work·bytes over the room: the remainder of each debt's
    /// share.
    pack_carry: u128,
    /// The bytes paced puts wrote since their range's task last paid their shares
    /// ([`Self::take_results`]).
    turn_bytes: usize,
    /// The device's issuer for the maintenance workers' stores and the batches each may have
    /// out, once the shard is attached ([`Self::attach`]).
    worker_attach: Option<(hyper_block::issuer::Attacher, usize)>,
    trunk_carry: u128,
    /// The active memtable's order debt's carry ([`share`]).
    /// Entries the active memtable leaves unsorted at most before it sorts them
    /// ([`Self::set_order_bound`]).
    order_bound: usize,
    /// The resident metadata its branches may hold before a put that would pack a memtable is
    /// refused ([`Self::set_metadata_limit`]), none for no limit; and the last look at it: the
    /// trunk's merged and held entries and its pending branches then, and whether it was at or
    /// past the limit, looked at again only once its branches have changed.
    metadata_limit: Option<u64>,
    metadata_look: Option<((u64, u64, usize), bool)>,
    /// Nanoseconds scans have spent on the active memtable's runs being many rather than one,
    /// not yet spent back on merging them. Idle time merges them only once this covers the merge's
    /// measured cost: the ski-rental rule, within twice the cost of the best choice made knowing
    /// every scan to come (Karlin, Manasse, Rudolph and Sleator, Algorithmica 1988). A scan is
    /// what makes the merge worth anything: with none, nothing is merged, and merging while
    /// writes keep coming would merge the large run with every new small one.
    tidy_rent_ns: u64,
    /// The nanoseconds and comparisons of the active memtables' seeks measured so far, and of
    /// idle merging and its entries moved: the prices the rule weighs, a merge's priced as a
    /// seek's comparison until one is measured.
    seek_ns: u64,
    seek_cmps: u64,
    tidy_ns: u64,
    tidy_moves: u64,
    forget_carry: u128,
    flush_stats: FlushStats,
    /// The write memory the owner spares at most, and the pages written when the last cycle
    /// began ([`ShardDb::set_write_budget`]).
    write_cap: usize,
    /// Fixed output reservations: the owner's lifetime peak, and owner plus admitted Pool
    /// capacity. Pool credit is kept until its workers and attachments have retired.
    owner_write_reserved: usize,
    write_reserved: usize,
    cycle_pages: u64,
    /// The memory budget for the cache and write memory together, write memory's share of it,
    /// and the store's counters when it was last divided ([`ShardDb::set_memory`]).
    memory: Option<usize>,
    /// The machine the budget follows, when it does ([`ShardDb::follow`]).
    follow: Option<Follow>,
    /// The cache of hot records point reads consult before the trunk, if the owner gave one,
    /// its share of the memory budget, and the gets it missed with their trunk lookups'
    /// nanoseconds (what a record-cache hit saves), since the last division.
    records: Option<crate::records::RecordCache>,
    records_share: usize,
    /// The tuning cycle: the last write cycle's bytes written, its length in operations (a
    /// memtable's entries), and the gets counted since it began.
    cycle_written: usize,
    cycle_ops: u64,
    ops_since: u64,
    /// The trunk lookups of the gets the record cache's ghost named since the last division, in
    /// nanoseconds: what a larger record cache would have saved.
    record_ghost_ns: u64,
    write_share: usize,
    tuned: crate::store::IoStats,
    /// The tuner's past steps, for its Newton step.
    newton: Newton,
    /// Pages each operation trims from the page cache and the record cache while a tuning step
    /// left them above their new size.
    trim_cache: usize,
    trim_records: usize,
    /// The page cache's share in bytes, the record cache's being `records_share`.
    cache_share: usize,
    /// The budget's share no region takes, left to the kernel's page cache for the workers'
    /// reads and the store's writes, which go through it (docs/research/65 §8): tuned with the
    /// regions while the budget follows the machine, none otherwise.
    kernel_share: usize,
    /// The page cache's and record cache's index and ghost bytes when last granted: what their
    /// shares pay for besides data.
    charged: (usize, usize),
    /// The key a scan is at, and the bounds of the trunk segment it reads: buffers kept
    /// between scans.
    scan_key: Vec<u8>,
    scan_from: Vec<u8>,
    /// A scan's memtable cursors, its segment's sources and its merge, kept between scans so a
    /// scan allocates nothing once they have grown.
    scan_active: MemCursor,
    scan_packing: MemCursor,
    /// A scan's cursors of the frozen memtables, kept between scans: at most one a frozen one.
    scan_frozen: Vec<MemCursor>,
    scan_sources: Vec<Source<'static>>,
    /// The pivots a scan's segments passed, each with its segment's measured cost to open a
    /// source: charged to the trunk once the scan ends ([`Trunk::charge`]).
    scan_passed: Vec<crate::trunk::Passed>,
    scan_charges: Vec<(crate::trunk::Passed, u64)>,
    scan_merge: ScanMerge<'static>,
    /// Trunk sources scans passed over by their range filters, and sources they opened.
    scan_skipped: u64,
    scan_opened: u64,
    /// Writes applied and gets made while a budget counts them, scans apart: an idle step looks
    /// for operations since the last one by them ([`Self::look_when_idle`]), and the made count
    /// as of the last idle step.
    ops: u64,
    idle_ops: u64,
    /// Scans made, the trunk's leaf segments they visited and the sources those listed.
    scans: u64,
    scan_segments: u64,
    scan_listed: u64,
    scan_end: Vec<u8>,
    /// Whether maintenance is timed ([`ShardDb::set_timed`]).
    timed: bool,
    /// A file kept as segments: the growth out on a worker, its segment's first extent and
    /// extents; the extents a segment adds, the largest grant asked and at least a packing's; the
    /// most a packing's grant wanted that the admitted extents could not give; the most any grant
    /// wanted that they could not give since the last segment was booked; the extents left when
    /// the growth now due first came due; and the most the allocations took while one was due,
    /// which the next segment is booked ahead of.
    growth: Option<(Ticket, u64, u64)>,
    segment_extents: u64,
    packing_wanted: u64,
    /// A growth landed at the last wait for room: a wait declared before it may now be met, so
    /// the runtime task passes again before it waits ([`Self::waiting_for_io`]); cleared as its
    /// next turn begins ([`Self::take_results`]).
    room_came: bool,
    growth_waited: u64,
    growth_due_at: Option<u64>,
    growth_lead: u64,
    /// A growth whose write failed: every look for room after it answers with that failure, so
    /// whichever call took the growth's result first, a put waiting for room or a turn's look,
    /// the range's next turn keeps it as its fault, and no growth is ever booked past it.
    growth_failed: Option<Error>,
}

/// Cited (Luo & Carey, PVLDB 2021 §5.4): a tuning step moves 5% of the memory budget toward
/// the region whose memory saves more, and takes at most 10% of the region giving it up, since
/// both regions' returns diminish.
pub(crate) const TUNE_STEP_PERCENT: usize = 5;
const TUNE_DONOR_PERCENT: usize = 10;

/// Cited (Luo & Carey, PVLDB 2021 §5.4): the Newton step fits the cost's slope to the last
/// three allocations.
const TUNE_SAMPLES: usize = 3;

/// The last allocations between one pair of regions and how much more a byte the first saved
/// than the second at each, for the Newton step: research/36, the paper's `K` of them.
#[derive(Debug, Default)]
struct Newton {
    pair: (usize, usize),
    samples: std::collections::VecDeque<(i128, i128)>,
}

impl Newton {
    /// Records that at `x` bytes in the pair's first region it saved `d` ns a MiB more than the
    /// second, and returns the bytes to move into the first region (negative: out of it) that
    /// bring `d` to zero on the line fitted to the samples, when the fit has returns
    /// diminishing (a negative slope); none otherwise, for the fixed step.
    fn step(&mut self, pair: (usize, usize), x: usize, d: i128) -> Option<i128> {
        if pair != self.pair {
            self.samples.clear();
            self.pair = pair;
        }
        if self.samples.len() >= TUNE_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((i128::try_from(x).ok()?, d));
        let n = i128::try_from(self.samples.len()).ok()?;
        if n < 2 {
            return None;
        }
        // Least squares, scaled by n² so it stays in integers: slope = sxd / sxx.
        let (mut sx, mut sd, mut sxx, mut sxd) = (0i128, 0i128, 0i128, 0i128);
        for &(x, d) in &self.samples {
            sx = sx.checked_add(x)?;
            sd = sd.checked_add(d)?;
            sxx = sxx.checked_add(x.checked_mul(x)?)?;
            sxd = sxd.checked_add(x.checked_mul(d)?)?;
        }
        let sxx = n.checked_mul(sxx)?.checked_sub(sx.checked_mul(sx)?)?;
        let sxd = n.checked_mul(sxd)?.checked_sub(sx.checked_mul(sd)?)?;
        if sxx <= 0 || sxd >= 0 {
            return None;
        }
        d.checked_mul(sxx)?.checked_div(sxd)?.checked_neg()
    }
}

/// What a region of memory saved in a cycle, in nanoseconds, against the bytes it stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Gain {
    saved_ns: u64,
    bytes: usize,
}

/// The budget a look at the machine leaves a shard whose budget is `current` and which holds
/// `held`, the machine's room setting its target at `target`: the target when it is below what the
/// shard holds, the machine needing memory back, or a tuning step or more from the budget; else
/// the budget as it is. The shard's account and the machine's reading are taken a moment apart,
/// and a budget that followed every difference between them gave its caches' memory back and took
/// it fresh again at every look (docs/research/65 §9); the tuner moves memory by steps and makes
/// no smaller change (research/36: Luo and Carey, PVLDB 2021 §5.4).
fn follow_step(target: usize, current: usize, held: usize) -> usize {
    let step = current.saturating_mul(TUNE_STEP_PERCENT) / 100;
    if target < held || target.abs_diff(current) >= step {
        target
    } else {
        current
    }
}

/// Write memory's next share of `memory` against the page cache alone ([`tune4`] with no record
/// cache, no kernel's share and no past steps).
#[cfg(test)]
fn tune(memory: usize, share: usize, written: usize, read: Gain, write: Gain) -> usize {
    let none = Gain {
        saved_ns: 0,
        bytes: 0,
    };
    let shares = [memory.saturating_sub(share), share, 0, 0];
    tune4(
        memory,
        shares,
        written,
        [read, write, none, none],
        &mut Newton::default(),
    )[1]
}

/// The shard's memory divided again among the page cache, write memory, the record cache and
/// the kernel's page cache (`shares`, in that order; research/36, docs/research/65 §8): a step
/// moves toward the region whose bytes saved the most a byte, from the region with memory that
/// saved the least, the gains compared exactly by cross products without dividing. The step is
/// the Newton step on the pair's past steps (`newton`) when their fit shows returns diminishing,
/// the paper's fixed step otherwise, and takes at most the donor bound either way. Write memory
/// never passes the last cycle's writes, `written`, since a queue past a cycle's writes spares
/// no wait; the page cache takes the rest. Equal gains, or nothing saved, change nothing.
fn tune4(
    memory: usize,
    shares: [usize; 4],
    written: usize,
    gains: [Gain; 4],
    newton: &mut Newton,
) -> [usize; 4] {
    let step = memory.saturating_mul(TUNE_STEP_PERCENT) / 100;
    let rate = |i: usize| {
        gains.get(i).copied().unwrap_or(Gain {
            saved_ns: 0,
            bytes: 0,
        })
    };
    // `a` saved more a byte than `b`: a.saved / a.bytes > b.saved / b.bytes.
    let more = |a: Gain, b: Gain| {
        let per = |g: Gain, other: Gain| {
            u128::from(g.saved_ns)
                .saturating_mul(u128::try_from(other.bytes.max(1)).unwrap_or(u128::MAX))
        };
        per(a, b) > per(b, a)
    };
    let mut to = 0usize;
    for i in 1..shares.len() {
        if more(rate(i), rate(to)) {
            to = i;
        }
    }
    let mut from: Option<usize> = None;
    for i in 0..shares.len() {
        if i == to || shares.get(i).copied().unwrap_or(0) == 0 {
            continue;
        }
        if from.is_none_or(|f| more(rate(f), rate(i))) {
            from = Some(i);
        }
    }
    let mut next = shares;
    if let Some(f) = from
        && more(rate(to), rate(f))
    {
        let donor = shares.get(f).copied().unwrap_or(0);
        // ns a MiB the region saved, signed differences of which the Newton step fits.
        let per_mib = |i: usize| {
            let g = rate(i);
            i128::from(g.saved_ns)
                .saturating_mul(1 << 20)
                .checked_div(i128::try_from(g.bytes.max(1)).unwrap_or(i128::MAX))
                .unwrap_or(0)
        };
        let (lo, hi) = (to.min(f), to.max(f));
        let toward = newton
            .step(
                (lo, hi),
                shares.get(lo).copied().unwrap_or(0),
                per_mib(lo).saturating_sub(per_mib(hi)),
            )
            .map(|m| if to == lo { m } else { m.saturating_neg() })
            .and_then(|m| usize::try_from(m).ok())
            .filter(|&m| m > 0);
        let give = toward
            .unwrap_or(step)
            .min(donor.saturating_mul(TUNE_DONOR_PERCENT) / 100);
        if let Some(d) = next.get_mut(f) {
            *d = d.saturating_sub(give);
        }
        if let Some(r) = next.get_mut(to) {
            *r = r.saturating_add(give);
        }
    }
    // Write memory within a cycle's writes and the budget; the page cache has the rest.
    let [_, write, records, kernel] = next;
    let write = write.min(written).min(memory);
    let records = records.min(memory.saturating_sub(write));
    let kernel = kernel.min(memory.saturating_sub(write).saturating_sub(records));
    [
        memory
            .saturating_sub(write)
            .saturating_sub(records)
            .saturating_sub(kernel),
        write,
        records,
        kernel,
    ]
}

/// Nanoseconds since `t`, none when timing is off (`ShardDb::set_timed`).
fn ns_since(t: Option<std::time::Instant>) -> u64 {
    t.map_or(0, |t| {
        u64::try_from(t.elapsed().as_nanos()).unwrap_or(u64::MAX)
    })
}

/// A put's share of `debt`: `debt · bytes / room`, the remainder carried to the next put; the
/// whole debt when no room is left.
fn share(debt: u64, bytes: usize, room: usize, carry: &mut u128) -> u64 {
    if room == 0 {
        *carry = 0;
        return debt;
    }
    // In 64 bits while `debt · bytes` and the carry fit, as they do below 1.6·10^17 units of
    // debt for a 116-byte put: a 128-bit division is a call into the compiler's runtime, 1.8% of
    // a fill's shard thread (research/52).
    if let (Ok(b), Ok(r), Ok(c)) = (
        u64::try_from(bytes),
        u64::try_from(room),
        u64::try_from(*carry),
    ) && let Some(owed) = debt.checked_mul(b).and_then(|o| o.checked_add(c))
    {
        *carry = u128::from(owed.checked_rem(r).unwrap_or(0));
        return owed.checked_div(r).unwrap_or(0).min(debt);
    }
    let (bytes, room) = (
        u128::try_from(bytes).unwrap_or(u128::MAX),
        u128::try_from(room).unwrap_or(u128::MAX),
    );
    let owed = u128::from(debt)
        .saturating_mul(bytes)
        .saturating_add(*carry);
    *carry = owed.checked_rem(room).unwrap_or(0);
    u64::try_from(owed.checked_div(room).unwrap_or(0))
        .unwrap_or(u64::MAX)
        .min(debt)
}

/// Entries the active memtable leaves unsorted at most by default, about 50 us of the radix
/// sort a scan inherits: the sort measured 20-30 ns an entry on the Apple M-series dev machine
/// (benches/shard_db.rs, research/40), seeks' p99.9 measured 41-165 us there, so a scan after a
/// burst of puts is held no longer than seeks' own tail (docs/design/constants.md).
pub const ORDER_BOUND: usize = 2048;

/// The bytes an engine of `config`, its memtables bounded at `mem_limit`, holds that its
/// configuration bounds: its two memtables' arenas, each reserved whole (`HashMem::new`); its
/// store's page buffer, a point read's page, a checkpoint page's payload and an extent's run; and
/// for each extent the file may hold, its allocator's count and its slot in the free or pending
/// list and its bit in the checkpoint's map, and a word of the map's extents. What its builders and
/// its pools of pages, runs, spans and lists hold beyond these is bounded by what was ever out at
/// once, which its trunk's shape and its longest keys set, not its configuration (node.md §1.4).
pub fn bounded_bytes(config: &Config, mem_limit: usize) -> Option<u64> {
    let page = u64::try_from(config.page_size).ok()?;
    let memtables = u64::try_from(mem_limit).ok()?.checked_mul(2)?;
    let store = page
        .checked_mul(3)?
        .checked_add(page.checked_mul(u64::from(config.extent_pages))?)?;
    let count = u64::try_from(std::mem::size_of::<u32>()).ok()?;
    let word = u64::try_from(std::mem::size_of::<u64>()).ok()?;
    let allocator = count
        .checked_add(word.checked_mul(2)?)?
        .checked_mul(config.max_extents)?
        .checked_add(config.max_extents.div_ceil(64).checked_mul(word)?)?;
    memtables.checked_add(store)?.checked_add(allocator)
}

/// The most bytes an engine's stores hold in their pools and builders beyond what its
/// configuration's buffers take ([`bounded_bytes`]), at the pages and extents of `config`: at most
/// `cursors` cursors at once, each an extent buffer, its span's list of reads in flight, its
/// three page buffers and a page the span may hold ([`crate::branch::cursor_bytes`], the device's
/// issuer taking `batches` reads at once), and at most `builders` builders at once, each building a
/// branch of at most `entries` entries of keys at most `key` bytes, its range filter keeping
/// `range_bits` bits a key ([`crate::branch::builder_bytes`]: its run, its pages, its working
/// lists, its filter and its tries). The pools keep no more than was ever out at once, and the
/// trunk bounds what is out at once by its fanout and its height
/// ([`crate::trunk::TrunkConfig::cursors_most`], [`crate::trunk::TrunkConfig::builders_most`],
/// [`crate::trunk::TrunkConfig::built_most`]).
pub fn pooled_bytes(
    config: &Config,
    cursors: usize,
    builders: usize,
    key: usize,
    entries: u64,
    batches: usize,
    range_bits: u32,
) -> Option<u64> {
    let bytes = |n: usize| u64::try_from(n).ok();
    let page = bytes(config.page_size)?;
    let extent = page.checked_mul(u64::from(config.extent_pages))?;
    let cursor = crate::branch::cursor_bytes(config.page_size, config.extent_pages, batches)?;
    let builder = crate::branch::builder_bytes(
        crate::store::page::capacity(config.page_size),
        usize::try_from(extent).ok()?,
        key,
        entries,
        range_bits,
    )?;
    bytes(cursors)?
        .checked_mul(cursor)?
        .checked_add(bytes(builders)?.checked_mul(builder)?)
}

/// The most bytes of resident metadata a branch holds for each extent of `config`'s it holds, at
/// keys of at most `key` bytes and a range filter keeping `range_bits` bits a key
/// ([`crate::branch::resident_per_extent`]). An extent is one branch's, so an engine's branches
/// hold at most their extents times it.
pub fn resident_per_extent(config: &Config, key: usize, range_bits: u32) -> Option<u64> {
    crate::branch::resident_per_extent(
        crate::store::page::capacity(config.page_size),
        config.extent_pages,
        key,
        range_bits,
    )
}

/// Measured: the resident metadata an engine's branches hold at the densest rows a range admits,
/// in millionths of the bytes of the extents they hold, the most of three fills. An engine at the
/// floor's pages filled with 8-byte keys without values and settled held 181,198 bytes for 42
/// extents of 49,152 bytes at 40,000 rows, 1,442,580 for 329 at 320,000 and 5,808,443 for 1,346 at
/// 1.28 million: 87,771, 89,208 and 87,795 millionths (`tests/engine_memory.rs`, fedora x86_64,
/// 2026-10-23; research/68 §3). Keys of the range's longest held 173,494 millionths there and named
/// objects less; what an engine sized by it holds past it is bounded by its statement
/// ([`resident_per_extent`]).
pub const MEASURED_METADATA_PPM: u64 = 89_208;

/// The memory each extent of `config`'s takes as a node sizes an engine's extents by what remains
/// of its memory: its branches' resident metadata as measured at the densest rows
/// ([`MEASURED_METADATA_PPM`]) and its allocator's count, its free or pending slot and its map bit
/// ([`bounded_bytes`]), rounded up.
pub fn measured_per_extent(config: &Config) -> Option<u64> {
    let extent = u64::try_from(config.page_size)
        .ok()?
        .checked_mul(u64::from(config.extent_pages))?;
    let metadata = extent
        .checked_mul(MEASURED_METADATA_PPM)?
        .div_ceil(1_000_000);
    let count = u64::try_from(std::mem::size_of::<u32>()).ok()?;
    let word = u64::try_from(std::mem::size_of::<u64>()).ok()?;
    metadata
        .checked_add(count)?
        .checked_add(word.checked_mul(2)?)?
        .checked_add(1)
}

impl<F: BlockFile> ShardDb<F> {
    fn with(store: Store<F>, mem_limit: usize, trunk: Trunk) -> Result<Self, Error> {
        let write_reserved = store.write_reservation_for(None)?;
        Ok(Self {
            store,
            mem: HashMem::new(mem_limit)?,
            packing: None,
            rotation: None,
            checkpoint: None,
            stopping: false,
            terminal_error: None,
            terminal_done: false,
            frozen: VecDeque::new(),
            rotated: None,
            fill_ns: 0,
            pack_ns: 0,
            spare: None,
            kept: std::collections::VecDeque::new(),
            kept_bytes: 0,
            kept_hits: 0,
            kept_absent: 0,
            kept_refused: 0,
            kept_step: 0,
            kept_seen: 0,
            kept_seen_held: 0,
            kept_shed: None,
            kept_lists: std::collections::VecDeque::new(),
            kept_index: None,
            kept_spare: None,
            kept_out: false,
            kept_out_bytes: 0,
            kept_next: 0,
            kept_whole: false,
            calm: false,
            kept_gone: 0,
            kept_free: Vec::new(),
            sort_spares: Vec::new(),
            order_paced: false,
            scans_at_rotation: 0,
            mem_limit,
            trunk,
            pack_carry: 0,
            turn_bytes: 0,
            worker_attach: None,
            trunk_carry: 0,
            order_bound: ORDER_BOUND,
            metadata_limit: None,
            metadata_look: None,
            tidy_rent_ns: 0,
            seek_ns: 0,
            seek_cmps: 0,
            tidy_ns: 0,
            tidy_moves: 0,
            forget_carry: 0,
            flush_stats: FlushStats::default(),
            write_cap: 0,
            owner_write_reserved: write_reserved,
            write_reserved,
            cycle_pages: 0,
            memory: None,
            follow: None,
            records: None,
            records_share: 0,
            cycle_written: 0,
            cycle_ops: u64::MAX,
            ops_since: 0,
            record_ghost_ns: 0,
            write_share: 0,
            tuned: crate::store::IoStats::default(),
            newton: Newton::default(),
            trim_cache: 0,
            trim_records: 0,
            cache_share: 0,
            kernel_share: 0,
            charged: (0, 0),
            scan_key: Vec::new(),
            scan_from: Vec::new(),
            scan_active: MemCursor::empty(),
            scan_packing: MemCursor::empty(),
            scan_frozen: Vec::new(),
            scan_sources: Vec::new(),
            scan_passed: Vec::new(),
            scan_charges: Vec::new(),
            scan_merge: ScanMerge::new(),
            scan_skipped: 0,
            scan_opened: 0,
            ops: 0,
            idle_ops: 0,
            scans: 0,
            scan_segments: 0,
            scan_listed: 0,
            scan_end: Vec::new(),
            timed: false,
            growth: None,
            growth_failed: None,
            segment_extents: 0,
            packing_wanted: 0,
            room_came: false,
            growth_waited: 0,
            growth_due_at: None,
            growth_lead: 0,
        })
    }

    /// A new engine in `file`, which must be empty: its store created, its trunk empty, its
    /// memtables bounded at `mem_limit` bytes each.
    pub fn create(
        file: F,
        store: Config,
        mem_limit: usize,
        trunk: TrunkConfig,
    ) -> Result<Self, Error> {
        let mut db = Self::with(Store::create(file, store)?, mem_limit, Trunk::new(trunk)?)?;
        db.grow_cold()?;
        // An empty trunk: every record it will hold comes from a packed memtable.
        db.kept_whole = true;
        Ok(db)
    }

    /// The engine in `file` at its newest checkpoint, and the last Raft index that checkpoint
    /// holds: the log is replayed from the next. A checkpoint with no trunk yet gives an empty
    /// trunk of `trunk`'s shape.
    pub fn open(
        file: F,
        store: Config,
        mem_limit: usize,
        trunk: TrunkConfig,
    ) -> Result<(Self, u64), Error> {
        let (mut store, recovered) = Store::open(file, store)?;
        let empty = recovered.root.is_none();
        let trunk = match recovered.root {
            Some(head) => Trunk::load(&mut store, head)?,
            None => Trunk::new(trunk)?,
        };
        let mut db = Self::with(store, mem_limit, trunk)?;
        db.grow_cold()?;
        // A trunk loaded holds records no kept memtable does.
        db.kept_whole = empty;
        Ok((db, recovered.applied))
    }

    /// Makes the engine's state through Raft index `applied` durable: the memtable packed into
    /// the trunk, the trunk's image written, and a checkpoint naming it, durable when this
    /// returns.
    pub fn checkpoint(&mut self, applied: u64) -> Result<(), Error> {
        self.no_checkpoint_mutation()?;
        if let Err(error) = self.check_writable("checkpoint a shard") {
            self.abandon_in_flight();
            return Err(error);
        }
        self.flush()?;
        let head = self.trunk.save_for_checkpoint(&mut self.store)?;
        self.store.checkpoint(Some(head), applied)
    }

    /// Cold validation precedes every range spawn and any preparation mutation.
    pub(crate) fn validate_async_setup(&self) -> Result<(), Error> {
        if slates_rt::registry::current_shard().is_some() {
            return Err(Error::InvalidArgument {
                what: "runtime engine preparation inside a runtime task",
            });
        }
        if !self.store.has_issuer() || self.worker_attach.is_none() {
            return Err(Error::InvalidArgument {
                what: "a runtime engine without its device issuer and maintenance workers",
            });
        }
        if self.store.fenced() {
            return Err(Error::Io {
                op: "prepare a runtime engine",
                detail: "the store was fenced by a failed write or flush".into(),
            });
        }
        if self.checkpoint.is_some() || self.packing.as_ref().is_some_and(|p| p.builder.is_some()) {
            return Err(Error::InvalidArgument {
                what: "a retained local operation before runtime preparation",
            });
        }
        self.no_worker_failure()?;
        self.trunk.validate_worker_preparation()
    }

    pub(crate) fn retirement_capacity(&self) -> usize {
        self.trunk.pool_capacity()
    }

    pub(crate) fn adopt_retirement(
        &mut self,
        lease: slates_rt::retirement::RetirementLease,
    ) -> Result<(), Error> {
        self.trunk
            .pool_mut()
            .ok_or(Error::InvalidArgument {
                what: "native retirement without maintenance workers",
            })?
            .adopt_retirement(lease)
    }

    pub(crate) fn prepare_original_retirement_watch(
        &mut self,
    ) -> Result<crate::store::OriginalPhysical, Error> {
        self.store.prepare_original_retirement_watch()
    }

    pub(crate) fn adopt_original<W>(
        &mut self,
        adoption: &mut slates_rt::retirement::OriginalAdoption<F, W>,
        physical: W,
    ) -> Result<(), Error>
    where
        F: Send + 'static,
        W: slates_rt::retirement::OriginalFence,
    {
        self.store.adopt_original(adoption, physical)
    }

    /// All configured output reservations become ready before the engine leaves cold setup.
    pub(crate) fn prepare_async_backend(&mut self) -> Result<(), Error> {
        self.validate_async_setup()?;
        let pool = self.trunk.pool_mut().ok_or(Error::InvalidArgument {
            what: "runtime preparation without maintenance workers",
        })?;
        match pool.prepare() {
            Ok(()) => Ok(()),
            Err(error) => {
                // No job was admitted. Partial startup is still retired before refusal.
                self.terminal_error.get_or_insert_with(|| error.clone());
                if let Err(retirement) = pool.close_blocking(&mut self.store) {
                    self.terminal_error.get_or_insert(retirement);
                }
                Err(error)
            }
        }
    }

    /// Refuses a write once the shard latched a failure: a worker's, on a frozen memtable, or
    /// the shard's own, a cleanup refused after a failed flush or packing among them (A-946 R28).
    fn no_worker_failure(&self) -> Result<(), Error> {
        if let Some(error) = &self.terminal_error {
            return Err(error.clone());
        }
        // Looked for first, so a put with no failed packing clones nothing.
        if self.frozen.iter().all(|f| f.error.is_none()) {
            return Ok(());
        }
        self.frozen
            .iter()
            .find_map(|f| f.error.as_ref())
            .cloned()
            .map_or(Ok(()), Err)
    }

    /// Refuses mutating and maintenance entrypoints once the shard latched a failure
    /// ([`Self::no_worker_failure`]) or its store was fenced by a failed write or flush.
    fn check_writable(&self, op: &'static str) -> Result<(), Error> {
        self.no_worker_failure()?;
        if self.store.fenced() {
            return Err(Error::Io {
                op,
                detail: "the store was fenced by a failed write or flush".into(),
            });
        }
        Ok(())
    }

    /// Whether the runtime can perform required I/O through the device and maintenance workers.
    /// Checked before any range is placed on a shard: a missing backend is a setup refusal.
    pub(crate) fn require_async_backend(&self) -> Result<(), Error> {
        if !self.store.has_issuer()
            || !self.trunk.workers_prepared()
            || self.worker_attach.is_none()
        {
            return Err(Error::InvalidArgument {
                what: "a runtime engine without its device issuer and maintenance workers",
            });
        }
        Ok(())
    }

    fn no_checkpoint_mutation(&self) -> Result<(), Error> {
        if self.stopping {
            return Err(Error::InvalidArgument {
                what: "a mutation after shard finish began",
            });
        }
        if self.checkpoint.is_some() {
            return Err(Error::InvalidArgument {
                what: "a mutation during a retained checkpoint",
            });
        }
        Ok(())
    }

    /// A range's checkpoint advances only on its own receipts. The serialized trunk and
    /// allocator stay unchanged between Save and the second flush's commit.
    pub(crate) fn checkpoint_paced(&mut self, applied: u64, keys: u64) -> Result<bool, Error> {
        if let Some(checkpoint) = &self.checkpoint {
            if checkpoint.applied != applied {
                return Err(Error::InvalidArgument {
                    what: "a different index while a checkpoint is retained",
                });
            }
            if let Some(error) = &checkpoint.error {
                return Err(error.clone());
            }
            if matches!(checkpoint.phase, CheckpointPhase::Flush)
                || (matches!(checkpoint.phase, CheckpointPhase::Save) && !self.trunk.saving())
            {
                self.check_writable("checkpoint a shard")?;
            }
            self.require_async_backend()?;
        } else {
            self.check_writable("checkpoint a shard")?;
            self.require_async_backend()?;
            self.checkpoint = Some(Checkpoint {
                applied,
                phase: CheckpointPhase::Flush,
                error: None,
            });
        }
        // The checkpoint's flush and its map's extents need the file's admitted extents, which
        // only this drives while the checkpoint steps.
        if !self.store.fenced() {
            self.grow(false)?;
        }
        let result = self.advance_checkpoint(keys);
        if let Err(error) = &result
            && let Some(checkpoint) = self.checkpoint.as_mut()
        {
            checkpoint.error.get_or_insert_with(|| error.clone());
        }
        if matches!(result, Ok(true)) {
            self.checkpoint = None;
        }
        result
    }

    fn advance_checkpoint(&mut self, keys: u64) -> Result<bool, Error> {
        let checkpoint = self.checkpoint.as_ref().ok_or(Error::InvalidArgument {
            what: "a checkpoint continuation without its operation",
        })?;
        let (applied, phase) = (checkpoint.applied, checkpoint.phase);
        let next = match phase {
            CheckpointPhase::Flush => {
                if !self.flush_paced(keys)? {
                    return Ok(false);
                }
                CheckpointPhase::Save
            }
            CheckpointPhase::Save => {
                let Some(head) = self.trunk.save_paced(&mut self.store, keys)? else {
                    return Ok(false);
                };
                CheckpointPhase::Metadata(head)
            }
            CheckpointPhase::Metadata(head) => {
                return self.store.checkpoint_paced(Some(head), applied, keys);
            }
        };
        self.checkpoint
            .as_mut()
            .ok_or(Error::InvalidArgument {
                what: "a checkpoint lost while advancing its phase",
            })?
            .phase = next;
        Ok(false)
    }

    /// Checks that the store holds exactly the extents the engine names, each once: the
    /// superblocks', the allocator map's, the trunk image's and every branch's. Run after
    /// recovery, it finds an extent leaked or freed while named; a difference is a typed
    /// corruption.
    pub fn check_references(&self) -> Result<(), Error> {
        self.trunk.check_idle_counts()?;
        let mut named = std::collections::BTreeSet::new();
        named.insert(0u64);
        let mut once = |e: u64| -> Result<(), Error> {
            if named.insert(e) {
                Ok(())
            } else {
                Err(Error::Corruption {
                    what: "the extents a shard names",
                    why: crate::error::Malformed::CountMismatch,
                })
            }
        };
        for &e in self.store.map_extents() {
            once(e)?;
        }
        for &e in self.trunk.image_extents() {
            once(e)?;
        }
        for b in self.trunk.branches() {
            for &e in &b.extents {
                once(e)?;
            }
        }
        let held = self
            .store
            .refs()
            .iter()
            .enumerate()
            .filter(|&(_, &c)| c > 0);
        let mut count = 0usize;
        for (e, &c) in held {
            let e = u64::try_from(e).map_err(|_| Error::InvalidArgument {
                what: "an extent past u64",
            })?;
            if c != 1 || !named.contains(&e) {
                return Err(Error::Corruption {
                    what: "the extents a shard holds",
                    why: crate::error::Malformed::CountMismatch,
                });
            }
            count = count.saturating_add(1);
        }
        if count != named.len() {
            return Err(Error::Corruption {
                what: "the extents a shard holds",
                why: crate::error::Malformed::CountMismatch,
            });
        }
        Ok(())
    }

    /// Times maintenance, its phases and the store's I/O into [`FlushStats`], `TrunkStats` and
    /// `IoStats`: off by default, as a clock read each slice costs every put.
    /// Sets the entries the active memtable leaves unsorted at most: what a scan after a burst
    /// of puts may sort before it reads, against the merge work more, smaller chunks cost puts.
    pub fn set_order_bound(&mut self, entries: usize) {
        self.order_bound = entries.max(1);
    }

    /// Holds its branches' resident metadata to `limit` bytes, none for no limit: its share of
    /// what remains of the node's memory past its floor (`derive::engine_within`). A put that
    /// finds the memtable full while the trunk's metadata is at or past it is refused,
    /// [`Error::LimitExceeded`], the memtable kept, as a file system with no room refuses a write;
    /// a delete still packs it, as one takes an unlink, deleting being how a range's rows shrink;
    /// and once compactions bring the metadata under the limit, puts are taken again
    /// (docs/research/69). What it holds past the limit when it refuses is at most one memtable's
    /// packing and its compactions' inputs and outputs at once, each within its statement
    /// ([`resident_per_extent`]).
    pub fn set_metadata_limit(&mut self, limit: Option<u64>) {
        self.metadata_limit = limit;
        self.metadata_look = None;
    }

    /// Whether a put that would pack the memtable is refused for the trunk's metadata
    /// ([`Self::set_metadata_limit`]): looked at again only once a packing or a batch's branch
    /// has landed or a compaction merged since the last look (the trunk's held, merged and
    /// pending entries), so a range refusing puts walks its branches once a change, not once a
    /// put.
    fn metadata_full(&mut self) -> bool {
        let Some(limit) = self.metadata_limit else {
            return false;
        };
        let at = (
            self.trunk.merged(),
            self.trunk.held_entries(),
            self.trunk.pending(),
        );
        if let Some((seen, full)) = self.metadata_look
            && seen == at
        {
            return full;
        }
        let held = u64::try_from(self.trunk.memory().total()).unwrap_or(u64::MAX);
        let full = held >= limit;
        self.metadata_look = Some((at, full));
        full
    }

    fn metadata_refusal(&self) -> Error {
        Error::LimitExceeded {
            what: "a range's resident metadata",
            limit: self.metadata_limit.unwrap_or(u64::MAX),
        }
    }

    /// Runs the trunk's compactions on maintenance workers, each over its own handle on the
    /// shard's file that `open` gives (the file opened again as the shard's was): as many as
    /// the measured need asks, up to the cores the OS reports less this thread (`trunk::pool`).
    /// Puts then pay only for taking the workers' results, and wait on them only when a
    /// rotation finds the trunk's root without room. Refused when the workers' channel back
    /// cannot be made (`Pool::new`).
    pub fn set_workers(
        &mut self,
        mut open: impl FnMut() -> Result<F, Error> + Send + 'static,
    ) -> Result<(), Error>
    where
        F: Send + 'static,
    {
        if self.trunk.has_pool() {
            return Err(Error::InvalidArgument {
                what: "maintenance workers already configured",
            });
        }
        let per_worker = self
            .store
            .write_reservation_for(self.worker_attach.as_ref().map(|(_, n)| *n))?;
        let mut most = Pool::cores();
        if let Some(memory) = self.memory {
            let (cache, _, records) = self.memory_held();
            let used = self
                .owner_write_reserved
                .checked_add(self.queue_reservation())
                .and_then(|n| n.checked_add(cache))
                .and_then(|n| n.checked_add(records))
                .ok_or_else(|| Self::write_limit(memory))?;
            most = memory
                .checked_sub(used)
                .and_then(|n| n.checked_div(per_worker))
                .unwrap_or(0)
                .min(most);
            if most == 0 {
                return Err(Self::write_limit(memory));
            }
        }
        let reserved = per_worker
            .checked_mul(most)
            .and_then(|n| n.checked_add(self.owner_write_reserved))
            .ok_or_else(|| Self::write_limit(usize::MAX))?;
        self.check_write_reservation(reserved)?;
        let config = self.store.config();
        let spawn: Spawn = Box::new(move |seat| {
            let file = open()?;
            std::thread::Builder::new()
                .name(format!("mantle-maint-{}", seat.id))
                .spawn(move || pool::serve(file, config, seat))
                .map_err(|e| Error::Io {
                    op: "start a maintenance worker",
                    detail: e.to_string(),
                })
        });
        let mut pool = Pool::new(spawn, most)?;
        if let Some((attacher, batches)) = &self.worker_attach {
            pool.set_attach(attacher.clone(), *batches);
        }
        self.trunk.set_pool(pool);
        self.write_reserved = reserved;
        self.partition_memory();
        // The active memtable, still empty, keeps a copy for the worker that will sort it.
        if self.mem.is_empty() && !self.mem.mirrored() {
            let buf = self.mirror_buffer();
            if let Err(buf) = self.mem.mirror_into(buf) {
                self.spare_mirror(buf);
            }
        }
        Ok(())
    }

    /// Warm maintenance seats held and active workers wanted, when the shard has any.
    pub fn workers(&self) -> Option<(usize, usize)> {
        self.trunk.pool_workers()
    }

    pub fn set_timed(&mut self, on: bool) {
        self.timed = on;
        self.trunk.set_timed(on);
        self.store.set_timed(on);
    }

    /// When seeks consolidate the trunk's pivots (`Trunk::set_consolidation`).
    pub fn set_consolidation(&mut self, choice: crate::trunk::Consolidation) {
        self.trunk.set_consolidation(choice);
    }

    /// Has branches built from here keep `suffix_bits` a key in their range filters
    /// (`Store::set_range_filter`).
    pub fn set_range_filter(&mut self, suffix_bits: u32) -> Result<(), Error> {
        self.store.set_range_filter(suffix_bits)
    }

    /// Spares the shard at most `bytes` of write memory for runs waiting for the device's
    /// issuer (`Store::set_write_budget`). The store is given, from each memtable on, the
    /// lesser of that and the bytes the last memtable's cycle wrote: paced maintenance pays a
    /// cycle's debt before the next memtable rotates, so a queue longer than a cycle's writes
    /// could not spare a put a wait, only hold memory while the device is short.
    pub fn set_write_budget(&mut self, bytes: usize) -> Result<(), Error> {
        let run = self.store.write_reservation_for(None)?;
        let queued = bytes
            .checked_div(run)
            .and_then(|n| n.checked_mul(run))
            .ok_or_else(|| Self::write_limit(usize::MAX))?;
        let total = self
            .write_reserved
            .checked_add(queued.max(self.store.warm_write_bytes()))
            .ok_or_else(|| Self::write_limit(usize::MAX))?;
        if let Some(memory) = self.memory
            && total > memory
        {
            return Err(Self::write_limit(memory));
        }
        self.write_cap = bytes;
        self.store.set_write_budget(bytes);
        if self.memory.is_some() {
            self.write_share = queued.max(self.store.warm_write_bytes());
            self.partition_memory();
        }
        Ok(())
    }

    /// The extents a store whose file grows by segments may use, and a segment being written
    /// whole past them ([`Store::segments`]); None for a file that grows by its writes.
    pub fn segments(&self) -> Option<crate::store::Segments> {
        self.store.segments()
    }

    /// The write memory the store has now ([`Self::set_write_budget`]).
    pub fn write_budget(&self) -> usize {
        self.store.write_budget()
    }

    /// Sizes the shard to the machine it runs on: a budget of at most one of `shares` of the host's
    /// effective capacity (its physical memory, clamped to the tightest OS, job or cgroup bound;
    /// hyper-rt `machine::facts`, §4.2) for its page cache, write memory, records and kept
    /// memtables, which follows one of `shares` of the machine's room as reads and writes run
    /// ([`Self::follow`]): what the machine could give without writing anything out first
    /// (`port::memory::room_now`), so the budget falls as the machine runs short and the regions
    /// give memory back (docs/research/65). Fixed at the capacity, the budget let the page cache
    /// and the kept memtables take the whole machine, and a billion rows' fill was OOM-killed.
    pub fn follow_machine(&mut self, shares: usize) -> Result<(), Error> {
        let facts = slates_machine::facts::Facts::query();
        let capacity =
            slates_machine::facts::effective_capacity(facts.memory.total, facts.memory.limit);
        let bound = usize::try_from(capacity)
            .unwrap_or(usize::MAX)
            .checked_div(shares.max(1))
            .unwrap_or(0);
        self.follow(bound, shares, crate::port::memory::room_now)
    }

    /// Sizes the shard to a machine whose room `read` gives: a budget of at most `bound`, which
    /// follows one of `shares` of that room as reads and writes run ([`Self::look_machine`]), and
    /// the page cache growing only while the machine has the memory.
    pub fn follow(
        &mut self,
        bound: usize,
        shares: usize,
        read: fn() -> Option<u64>,
    ) -> Result<(), Error> {
        self.store.follow_machine(read);
        self.set_memory(bound)?;
        self.follow = Some(Follow {
            bound,
            cap: bound,
            shares: shares.max(1),
            last: None,
            scans: self.scans,
            merged: self.trunk.merged(),
            accepted: self.trunk.pool_accepted(),
            grew_most: 0,
        });
        self.set_reuse_window();
        Ok(())
    }

    /// The memory budget now, none without one: the kernel's share of it
    /// ([`Self::kernel_share`]) left to the kernel's page cache, the rest what the shard holds its
    /// page cache, write memory, record cache and kept memtables within.
    pub fn budget(&self) -> Option<usize> {
        self.memory
    }

    /// The most a budget that follows the machine was at its last look: its share of the
    /// machine less its own holdings beside the budget, its memtables and its branches'
    /// metadata as held; none for a budget given.
    pub fn budget_cap(&self) -> Option<usize> {
        self.follow.as_ref().map(|f| f.cap)
    }

    /// The share of the budget the shard leaves to the kernel's page cache for its workers'
    /// reads and its store's writes, tuned with its regions while the budget follows the machine
    /// (docs/research/65 §8); none otherwise.
    pub fn kernel_share(&self) -> usize {
        self.kernel_share
    }

    /// Divides the machine's room again (docs/research/65): the budget becomes what its regions and
    /// kept memtables hold now and this shard's share of the room, less what it leaves free, never
    /// above its bound less its own holdings beside it ([`Follow::cap`]) nor below what it cannot
    /// give back ([`Self::floor_held`]). It leaves free the most the process's memory outside the
    /// shard's account has grown between two looks ([`Follow::grew_most`]): what may grow before
    /// the next look with no gate to ask. The gates keep their own steps' room as they admit them
    /// (twice a cache chunk, a memtable), so the budget does not keep it again: kept twice, the cache's next chunk swung
    /// the budget by itself from look to look (docs/research/65). Other processes' memory lowers
    /// the free memory a look reads, not what the budget leaves. A budget that falls has the kept
    /// memtables give memory back and the caches trimmed to their shares at once, not a few pages
    /// an operation: the machine has no room for them. No reading leaves the budget as it is.
    fn look_machine(&mut self) {
        // The work the next look is due after counts from here, whatever this one reads.
        let (scans, merged, accepted) =
            (self.scans, self.trunk.merged(), self.trunk.pool_accepted());
        let Some(follow) = self.follow.as_mut() else {
            return;
        };
        follow.scans = scans;
        follow.merged = merged;
        follow.accepted = accepted;
        self.flush_stats.looks = self.flush_stats.looks.saturating_add(1);
        if self.memory.is_none() {
            return;
        }
        let Some(free) = self.store.machine_free() else {
            return;
        };
        let free = usize::try_from(free).unwrap_or(usize::MAX);
        let held = self.regions_held().saturating_add(self.kept_held());
        let memtables = self.memtable_bytes();
        // The process's memory the shard does not account; none without a reading.
        let accounted = held.saturating_add(memtables);
        // The shard's own holdings beside its budget, which its share of the machine holds too.
        let own = memtables.saturating_add(self.trunk.memory().total());
        let outside = slates_machine::facts::Facts::resident_now().map_or(0, |resident| {
            usize::try_from(resident)
                .unwrap_or(usize::MAX)
                .saturating_sub(accounted)
        });
        let floor = self.floor_held();
        let Some(follow) = self.follow.as_mut() else {
            return;
        };
        if let Some(was) = follow.last {
            follow.grew_most = follow.grew_most.max(outside.saturating_sub(was));
        }
        follow.last = Some(outside);
        follow.cap = follow.bound.saturating_sub(own);
        let target = held
            .saturating_add(free.checked_div(follow.shares).unwrap_or(0))
            .saturating_sub(follow.grew_most);
        let current = self.memory.unwrap_or(target);
        let budget = follow_step(target, current, held)
            .min(follow.cap)
            .max(floor);
        let Some(was) = self.memory.filter(|&m| m != budget) else {
            return;
        };
        self.memory = Some(budget);
        self.partition_memory();
        self.fit_kept(false);
        if budget < was {
            let over = self.store.cache_over();
            if over > 0 && !self.store.trim_cache(over) {
                self.trim_cache = 0;
            }
            if let Some(r) = self.records.as_mut() {
                let over = r.over();
                if over > 0 && !r.trim(over) {
                    self.trim_records = 0;
                }
            }
            // A trim names what it evicts in its cache's ghost, which the cache is charged for:
            // the floor is what that leaves, and the budget no less.
            let floor = self.floor_held();
            if budget < floor {
                self.memory = Some(floor);
                self.partition_memory();
            } else {
                self.grant();
            }
        }
    }

    /// The least a budget that follows the machine may be: what the shard cannot give back, its
    /// write memory (fixed reservations and the queue's share, which only a tuning step moves) and
    /// the caches' indexes and ghosts, charged to them whatever they hold.
    fn floor_held(&self) -> usize {
        let (cache_index, records_index) = self.index_bytes();
        self.memory_held()
            .1
            .saturating_add(cache_index)
            .saturating_add(records_index)
    }

    /// In an idle step, looks at the machine ([`Self::look_machine`]) whenever a worker's message
    /// has come back since the last look, if no client operation came since the shard's last idle
    /// step: a shard idle but for its maintenance (a flush after a fill, its consolidations growing
    /// on every worker) follows the memory the workers' jobs move, and gives memory back when the
    /// machine runs short with no work to pace a look by. While clients work, its looks are paced
    /// by their work ([`Self::look_when_due`]), and an idle step between their operations reads
    /// nothing for it.
    fn look_when_idle(&mut self) {
        let made = self.ops.wrapping_add(self.scans);
        let idle = made == self.idle_ops;
        self.idle_ops = made;
        let Some(follow) = self.follow.as_ref() else {
            return;
        };
        if idle && self.trunk.pool_accepted() != follow.accepted {
            self.look_machine();
        } else {
            self.look_when_due();
        }
    }

    /// Looks at the machine ([`Self::look_machine`]) once a cycle's worth of work has passed since
    /// the last look (`cycle_ops`, a memtable's worth of operations): the scans made and the
    /// entries the trunk merged, inline or on the workers, counted together. Rotations and gets'
    /// tuning cycles look at their own pace; a phase of scans, or of maintenance alone (a flush
    /// after a fill, its consolidations growing on every worker), follows the machine at the pace
    /// its work moves memory. Counted, not timed, so no operation reads the clock for it. Before a
    /// fill is measured only rotations look.
    fn look_when_due(&mut self) {
        let Some(follow) = self.follow.as_ref() else {
            return;
        };
        let work = self
            .scans
            .saturating_sub(follow.scans)
            .saturating_add(self.trunk.merged().saturating_sub(follow.merged));
        if work >= self.cycle_ops {
            self.look_machine();
        }
    }

    /// Gives the shard `bytes` of memory for its page cache and its write memory together,
    /// fixed output reservations charged first, then divided between cache, queued writes and
    /// records by measured marginal gains ([`tune`]; research/36). Refused unchanged when the
    /// owner, admitted worker capacity and retained output buffers cannot fit. Other Builder
    /// working runs, input spans, point/page buffers, memtables, branch metadata and packing
    /// feeds are separate, as are attachment/channel metadata and worker stacks.
    pub fn set_memory(&mut self, bytes: usize) -> Result<(), Error> {
        let needed = self
            .write_reserved
            .checked_add(self.store.warm_write_bytes())
            .ok_or_else(|| Self::write_limit(usize::MAX))?;
        let available = bytes
            .checked_sub(self.write_reserved)
            .ok_or_else(|| Self::write_limit(bytes))?;
        if bytes < needed {
            return Err(Self::write_limit(bytes));
        }
        // Validate before changing any share or cache: held output buffers cannot be reclaimed.
        // A budget given stands as given: it no longer follows the machine, and leaves the
        // kernel no share of it.
        self.follow = None;
        self.kernel_share = 0;
        self.memory = Some(bytes);
        self.write_share = self.store.warm_write_bytes();
        self.write_cap = available;
        self.store.set_write_budget(self.write_share);
        let remaining = available.saturating_sub(self.write_share);
        self.records_share = (available.saturating_mul(TUNE_STEP_PERCENT) / 100).min(remaining);
        self.records = Some(crate::records::RecordCache::new(
            self.records_share,
            self.store.page_size(),
        ));
        self.cache_share = remaining.saturating_sub(self.records_share);
        self.store.resize_cache(
            self.cache_share
                .checked_div(self.store.page_size())
                .unwrap_or(0),
        );
        self.tuned = self.store.io_stats();
        self.record_ghost_ns = 0;
        self.partition_memory();
        // A budget smaller than the kept memtables hold has them give memory back now.
        self.fit_kept(true);
        Ok(())
    }

    fn write_limit(bytes: usize) -> Error {
        Error::LimitExceeded {
            what: "reserved write buffers within the memory budget",
            limit: u64::try_from(bytes).unwrap_or(u64::MAX),
        }
    }

    fn queue_reservation(&self) -> usize {
        let queue = if self.memory.is_some() {
            self.write_share
        } else {
            self.store.write_budget()
        };
        queue.max(self.store.warm_write_bytes())
    }

    /// Current physically held cache regions remain charged while a new fixed reservation is
    /// admitted. Setup does not borrow credit from a cache that has not returned its buffers.
    fn check_write_reservation(&self, fixed: usize) -> Result<(), Error> {
        let write = fixed
            .checked_add(self.queue_reservation())
            .ok_or_else(|| Self::write_limit(usize::MAX))?;
        if let Some(memory) = self.memory {
            let (cache, _, records) = self.memory_held();
            let total = write
                .checked_add(cache)
                .and_then(|n| n.checked_add(records))
                .ok_or_else(|| Self::write_limit(memory))?;
            if total > memory {
                return Err(Self::write_limit(memory));
            }
        }
        Ok(())
    }

    /// Only the bytes beyond fixed output reservations move between cache, queue and records.
    fn partition_memory(&mut self) {
        let Some(memory) = self.memory else {
            return;
        };
        // All reservation changes validated this subtraction before mutating the shard.
        let available = memory.saturating_sub(self.write_reserved);
        self.write_share = self.write_share.max(self.store.warm_write_bytes());
        self.records_share = self
            .records_share
            .min(available.saturating_sub(self.write_share));
        self.kernel_share = self.kernel_share.min(
            available
                .saturating_sub(self.write_share)
                .saturating_sub(self.records_share),
        );
        self.cache_share = available
            .saturating_sub(self.write_share)
            .saturating_sub(self.records_share)
            .saturating_sub(self.kernel_share);
        // The shares changed: what each region holds above its new limit is trimmed afresh.
        self.trim_cache = 0;
        self.trim_records = 0;
        self.grant();
    }

    /// The bytes the memtables hold: the active one, the one packing and the spare kept for
    /// the next rotation, each as [`HashMem::memory`] counts it, with their mirrors, and the
    /// sorted packings' buffers, out with workers or kept for the next. They sit beside the budget
    /// [`Self::set_memory`] divides, as RocksDB's write buffers sit beside its block cache.
    pub fn memtable_bytes(&self) -> usize {
        self.mem
            .memory()
            .saturating_add(self.packing.as_ref().map_or(0, |p| p.mem.memory()))
            .saturating_add(
                self.frozen
                    .iter()
                    .map(|f| f.mem.memory().saturating_add(f.sorting))
                    .fold(0, usize::saturating_add),
            )
            .saturating_add(self.spare.as_ref().map_or(0, HashMem::memory))
            .saturating_add(
                self.sort_spares
                    .iter()
                    .map(|p| p.memory())
                    .fold(0, usize::saturating_add),
            )
    }

    /// The cache capacity, scoped write reservation and record capacity, in bytes. Writes
    /// include fixed owner/worker roles and retained queued buffers, not only queue admission.
    pub fn memory_split(&self) -> (usize, usize, usize) {
        let (pages, _) = self.store.cache_pages();
        (
            pages.saturating_mul(self.store.page_size()),
            self.write_reserved.saturating_add(self.queue_reservation()),
            self.records
                .as_ref()
                .map_or(0, crate::records::RecordCache::bytes),
        )
    }

    /// The memory the page cache and record cache hold now, with the index and ghost bytes
    /// their shares were last charged, and scoped write reservations, in bytes: within the budget as
    /// memory moves (`grant`). Indexes are charged at each grant, so a cache's data never takes
    /// what its index needs; between grants its index's own size is `index_bytes`.
    pub fn memory_held(&self) -> (usize, usize, usize) {
        let (cache_index, records_index) = self.charged;
        (
            self.store.cache_bytes().saturating_add(cache_index),
            self.write_reserved.saturating_add(self.queue_reservation()),
            self.records
                .as_ref()
                .map_or(0, crate::records::RecordCache::held_bytes)
                .saturating_add(records_index),
        )
    }

    /// Operations in a tuning cycle: a memtable's worth.
    pub fn cycle_ops(&self) -> u64 {
        self.cycle_ops
    }

    /// The trunk's filters as gets use them, against Monkey's allocation of the same bits
    /// (research/39).
    pub fn filter_plan(&self) -> crate::trunk::FilterPlan {
        self.trunk.filter_plan()
    }

    /// Whether a region is still being brought down to a smaller share (`trim`), or the kept
    /// memtables hold more than the budget leaves them while an index of theirs is out on a
    /// worker, which gives its memory back only when it returns: until then the regions and the
    /// kept memtables may hold more than the budget by what is left to give back.
    pub fn trimming(&self) -> bool {
        self.trim_cache > 0
            || self.trim_records > 0
            || (self.kept_out && self.kept_held() > self.kept_limit())
    }

    /// The bytes the page cache's and record cache's indexes and ghosts take.
    pub fn index_bytes(&self) -> (usize, usize) {
        (
            self.store.cache_index_bytes(),
            self.records
                .as_ref()
                .map_or(0, crate::records::RecordCache::index_bytes),
        )
    }

    /// At a rotation: the store's write budget from the cycle just ended, and with a memory
    /// budget, the cache and write memory divided again by what each saved per byte in it.
    fn rebudget(&mut self) {
        let io = self.store.io_stats();
        let pages = io.pages_written.saturating_sub(self.cycle_pages);
        self.cycle_pages = io.pages_written;
        let page = self.store.page_size();
        let written = usize::try_from(pages)
            .unwrap_or(usize::MAX)
            .saturating_mul(page);
        self.cycle_written = written;
        // A cycle is a memtable's worth of operations, puts or gets: a phase of reads alone
        // is divided again as often as one of writes.
        self.cycle_ops = u64::try_from(self.mem.len()).unwrap_or(u64::MAX).max(1);
        self.ops_since = 0;
        if self.memory.is_none() {
            self.store.set_write_budget(written.min(self.write_cap));
            return;
        }
        self.look_machine();
        self.retune();
        self.fit_kept(true);
    }

    /// Counts a get toward the tuning cycle, and divides the memory again at its end.
    fn count_get(&mut self) {
        if self.memory.is_none() {
            return;
        }
        let trimmed = self.trim();
        self.ops_since = self.ops_since.saturating_add(1);
        self.ops = self.ops.wrapping_add(1);
        let retuned = self.ops_since >= self.cycle_ops;
        if retuned {
            self.ops_since = 0;
            self.look_machine();
            self.retune();
        }
        // A tuning step may have moved shares, write memory's among them: the kept memtables give
        // way at once. With none made, the look the get's lookup ends with is the one it needs.
        if (trimmed || retuned) && self.kept_crowded() {
            self.fit_kept(false);
        }
    }

    /// Divides the memory budget again by what each region saved a byte since the last
    /// division (research/36), write memory held within the last write cycle's writes.
    fn retune(&mut self) {
        let Some(total) = self.memory else { return };
        let memory = total.saturating_sub(self.write_reserved);
        let io = self.store.io_stats();
        let page = self.store.page_size();
        let written = self.cycle_written;
        let last = std::mem::replace(&mut self.tuned, io);
        let reads = io.device_reads.saturating_sub(last.device_reads);
        let miss_ns = io
            .device_read_ns
            .saturating_sub(last.device_read_ns)
            .checked_div(reads)
            .unwrap_or(0);
        let (_, ghost_pages) = self.store.cache_pages();
        let read = Gain {
            saved_ns: io
                .ghost_misses
                .saturating_sub(last.ghost_misses)
                .saturating_mul(miss_ns),
            bytes: ghost_pages.saturating_mul(page),
        };
        let write = Gain {
            saved_ns: io.budget_wait_ns.saturating_sub(last.budget_wait_ns),
            bytes: self.write_share.max(self.store.run_bytes()),
        };
        // A record-cache ghost hit saves its trunk lookup: the lookups of the gets the ghost
        // named, each timed, are what a larger record cache would have saved this cycle.
        let records = Gain {
            saved_ns: std::mem::take(&mut self.record_ghost_ns),
            bytes: self.records_share,
        };
        // The kernel's page cache, while the budget follows the machine; a budget given stands
        // as given, and leaves the kernel nothing of it.
        let step = memory.saturating_mul(TUNE_STEP_PERCENT) / 100;
        let reuse = self.trunk.take_reuse();
        // What a share a step larger would have spared the workers' jobs taken back since the
        // last division: each job's waits on reads the OS did not hold, as many times over as its
        // reads a step past the share are of those past it (`Trunk::take_reuse`).
        let kernel = Gain {
            saved_ns: if self.follow.is_some() {
                reuse.saved_ns
            } else {
                0
            },
            bytes: step,
        };
        // Write memory the cycle did not use goes back at once: a share above the most queued
        // spared no wait, and the queue takes buffers only as runs wait.
        let warm = self.store.warm_write_bytes();
        self.write_share = self.write_share.min(self.store.take_queue_peak()).max(warm);
        let cache = memory
            .saturating_sub(self.write_share)
            .saturating_sub(self.records_share)
            .saturating_sub(self.kernel_share);
        let [cache, write_share, records_share, kernel_share] = tune4(
            memory,
            [
                cache,
                self.write_share,
                self.records_share,
                self.kernel_share,
            ],
            written,
            [read, write, records, kernel],
            &mut self.newton,
        );
        // Warm output buffers remain owned even when admission shrinks: the retained floor
        // cannot be reassigned to a cache before the store retires. It comes from the page
        // cache, then the kernel's share, then the record cache.
        let extra = warm.saturating_sub(write_share);
        let write_share = write_share.max(warm);
        let from_cache = extra.min(cache);
        let mut cache = cache.saturating_sub(from_cache);
        let extra = extra.saturating_sub(from_cache);
        let from_kernel = extra.min(kernel_share);
        let mut kernel_share = kernel_share.saturating_sub(from_kernel);
        let mut records_share = records_share.saturating_sub(extra.saturating_sub(from_kernel));
        // The record cache and the page cache keep one step each: with none, a ghost would
        // gather no evidence that its cache should grow. The record cache's comes from the page
        // cache, then the kernel's share; the page cache's from the kernel's share.
        let floor = step.min(memory.saturating_sub(write_share));
        if records_share < floor {
            let need = floor.saturating_sub(records_share);
            let from_cache = need.min(cache);
            cache = cache.saturating_sub(from_cache);
            kernel_share = kernel_share.saturating_sub(need.saturating_sub(from_cache));
            records_share = floor;
        }
        let floor = step.min(
            memory
                .saturating_sub(write_share)
                .saturating_sub(records_share),
        );
        if cache < floor {
            let need = floor.saturating_sub(cache).min(kernel_share);
            kernel_share = kernel_share.saturating_sub(need);
            cache = cache.saturating_add(need);
        }
        self.write_share = write_share;
        self.store.set_write_budget(write_share.min(self.write_cap));
        self.cache_share = cache;
        self.records_share = records_share;
        self.kernel_share = kernel_share;
        self.set_reuse_window();
        // The shares changed: what each region holds above its new limit is trimmed afresh.
        self.trim_cache = 0;
        self.trim_records = 0;
        self.grant();
    }

    /// Hands the trunk the window its workers' reads are counted against: the kernel's share
    /// and a tuning step more, in the store's extents ([`Trunk::set_reuse_window`]).
    fn set_reuse_window(&mut self) {
        let extent = self
            .store
            .page_size()
            .saturating_mul(usize::try_from(self.store.extent_pages()).unwrap_or(usize::MAX))
            .max(1);
        let step = self
            .memory
            .unwrap_or(0)
            .saturating_sub(self.write_reserved)
            .saturating_mul(TUNE_STEP_PERCENT)
            / 100;
        let extents = |bytes: usize| {
            u64::try_from(bytes.checked_div(extent).unwrap_or(0)).unwrap_or(u64::MAX)
        };
        self.trunk.set_reuse_window(
            extents(self.kernel_share),
            extents(self.kernel_share.saturating_add(step)),
        );
    }

    /// Sets the page cache's and the record cache's data limits from their shares, each less the
    /// index and ghost bytes it takes now, the charge `memory_held` counts until the next grant:
    /// a cache's data at its limit and that charge are within its share whatever either holds.
    /// A region whose limit fell is brought down to it by `trim`, a few pages an operation; a
    /// region whose share rose grows past what it holds only into the budget's room, which the
    /// other's trimming frees, and `trim` grants again after each of its steps. Trimming alone
    /// did not outpace a growing region's filling (a record cache took a 4 KiB page while the
    /// page cache still held 22 KiB above its share, research/50 §13), so memory moving between
    /// them now never holds more than the budget, or than it did when the move began.
    fn grant(&mut self) {
        let Some(budget) = self.memory else {
            return;
        };
        let page = self.store.page_size().max(1);
        let (cache_index, records_index) = self.index_bytes();
        self.charged = (cache_index, records_index);
        // A cache holds its index and ghost whatever pages it keeps, and a trim's ghost grows as
        // it evicts, past the cache's share at times: the kernel's share gives way to what each
        // cache holds that no trim gives back, so the regions and the share stay within the
        // budget except while a cache trims down to its share.
        let (cache_held, write_held, records_held) = self.memory_held();
        self.kernel_share = self.kernel_share.min(
            budget
                .saturating_sub(write_held)
                .saturating_sub(self.cache_share.max(cache_index))
                .saturating_sub(self.records_share.max(records_index)),
        );
        // A region grows past what it holds only into the budget's room now: while another still
        // holds what it is giving back (`trim`), the memory moves as it is freed, never held twice.
        let mut room = budget.saturating_sub(
            cache_held
                .saturating_add(write_held)
                .saturating_add(records_held)
                .saturating_add(self.kernel_share),
        );
        let cache = Self::sized(
            self.cache_share.saturating_sub(cache_index),
            cache_held.saturating_sub(cache_index),
            &mut room,
        );
        self.store
            .resize_cache(cache.checked_div(page).unwrap_or(0));
        if let Some(r) = self.records.as_mut() {
            let records = Self::sized(
                self.records_share.saturating_sub(records_index),
                r.held_bytes(),
                &mut room,
            );
            r.resize(records);
        }
        // A limit falls below what its region holds when the region's share fell, or when its
        // index grew since the last grant and is charged more: the region is trimmed down to it
        // either way. A record cache whose index outgrew its share by a page while the page
        // cache trimmed held that page above the budget with no trim of its own. What a region
        // holds above its limit leaves a few pages an operation, over half a cycle, so no
        // operation pays for the step and the memory moves within the cycle; a region already
        // trimming keeps the pace it started at.
        let half = usize::try_from(self.cycle_ops / 2)
            .unwrap_or(usize::MAX)
            .max(1);
        if self.trim_cache == 0 {
            self.trim_cache = self.store.cache_over().div_ceil(half);
        }
        if self.trim_records == 0 {
            self.trim_records = self
                .records
                .as_ref()
                .map_or(0, crate::records::RecordCache::over)
                .div_ceil(half);
        }
    }

    /// A region's size from its `share`: the share when it holds that much or more, which it
    /// trims down to; else what it `held` and as much more toward the share as `room` has, taken
    /// from `room`.
    fn sized(share: usize, held: usize, room: &mut usize) -> usize {
        if share <= held {
            return share;
        }
        let grow = share.saturating_sub(held).min(*room);
        *room = room.saturating_sub(grow);
        held.saturating_add(grow)
    }

    /// An operation's share of bringing shrunk regions down to their size; what they gave back
    /// the growing regions may take ([`Self::grant`]). Whether any region was still trimming.
    fn trim(&mut self) -> bool {
        // Its regions only: the kept memtables' part of `trimming` is given back by their index's
        // return, not here.
        if self.trim_cache == 0 && self.trim_records == 0 {
            return false;
        }
        if self.trim_cache > 0 && !self.store.trim_cache(self.trim_cache) {
            self.trim_cache = 0;
        }
        if self.trim_records > 0
            && !self
                .records
                .as_mut()
                .is_some_and(|r| r.trim(self.trim_records))
        {
            self.trim_records = 0;
        }
        self.grant();
        true
    }

    /// Gives point reads a cache of `bytes` of hot records (`records::RecordCache`), replacing
    /// any it had; none at 0.
    pub fn set_record_cache(&mut self, bytes: usize) {
        self.records =
            (bytes > 0).then(|| crate::records::RecordCache::new(bytes, self.store.page_size()));
    }

    /// Gives point reads a page cache of `pages` pages (`Store::set_cache`).
    pub fn set_cache(&mut self, pages: usize) {
        self.store.set_cache(pages);
    }

    /// Hands the store's writes to `issuer`, the device's, with up to `batches` out at once
    /// (`Store::attach`): a put that fills an extent goes on while the device writes it.
    pub fn attach(
        &mut self,
        issuer: &hyper_block::issuer::Issuer,
        batches: usize,
    ) -> Result<(), Error>
    where
        F: 'static,
    {
        if self.trunk.pool_workers().is_some_and(|(held, _)| held != 0) {
            return Err(Error::InvalidArgument {
                what: "changing device attachment after maintenance workers started",
            });
        }
        let owner = self
            .owner_write_reserved
            .max(self.store.write_reservation_for(Some(batches))?);
        let old_workers = self
            .write_reserved
            .checked_sub(self.owner_write_reserved)
            .ok_or(Error::InvalidArgument {
                what: "write reservation state",
            })?;
        let per = self.store.write_reservation_for(Some(issuer.depth()))?;
        let workers = self
            .trunk
            .pool_mut()
            .map_or(Ok(0), |pool| {
                per.checked_mul(pool.capacity())
                    .ok_or_else(|| Self::write_limit(usize::MAX))
            })?
            .max(old_workers);
        let reserved = owner
            .checked_add(workers)
            .ok_or_else(|| Self::write_limit(usize::MAX))?;
        self.check_write_reservation(reserved)?;
        self.store.attach(issuer, batches)?;
        // The maintenance workers' stores attach too, each on its own thread, with as many
        // batches out as the device serves at once (`Issuer::depth`, from the queue the OS
        // reports and the depth calibration measured throughput to stop growing at): fewer
        // serialize a worker behind its slowest write, and under a loaded kernel's buffered
        // writes two out held a worker long enough for a rotation to wait on its feed (stalls of
        // 0.23-1.09 s against 5-51 ms with the depth, benchmark-results/
        // mantle-depth-stall-repro-20261009); more cannot be in flight. A worker then holds at
        // most that many runs in write memory. The depth is one at least (`Issuer::start_for`).
        let worker = (issuer.attacher(), issuer.depth());
        if let Some(pool) = self.trunk.pool_mut() {
            pool.set_attach(worker.0.clone(), worker.1);
        }
        self.worker_attach = Some(worker);
        self.owner_write_reserved = owner;
        self.write_reserved = reserved;
        self.partition_memory();
        Ok(())
    }

    /// Waits for every write handed to the device's issuer to land (`Store::drain`).
    pub fn land(&mut self) -> Result<(), Error> {
        self.store.drain()
    }

    /// A terminal path must close every partial worker input before stopping its pool. Both
    /// synchronous and paced cleanup retain the inputs/grants until physical quiescence.
    fn close_worker_inputs(&mut self) {
        if let Err(error) = self.no_worker_failure() {
            self.terminal_error.get_or_insert(error);
        }
        if !self.stopping {
            self.stopping = true;
            if let Some(pool) = self.trunk.pool_mut() {
                for back in self.frozen.iter_mut().filter_map(|f| f.back.as_mut()) {
                    if let Some(error) = back.physical_error.take() {
                        pool.note_close_error(error);
                    }
                }
            }
            // A stopping shard keeps no memtable for gets: an index out on a worker comes back
            // with the pool's close and is dropped with it.
            self.give_back_kept();
            self.kept_out = false;
            self.kept_out_bytes = 0;
        }
    }

    /// Ends unfinished worker inputs without publishing partial branches. Grants and input
    /// buffers stay owned until all worker writes drain and their return channel closes.
    /// The active memtable is not flushed: stopping retains the last checkpoint's contract.
    pub(crate) fn stop_workers_paced(&mut self) -> Result<bool, Error> {
        self.close_worker_inputs();
        let Some(pool) = self.trunk.pool_mut() else {
            return Ok(true);
        };
        let closed = pool.close_paced(&mut self.store);
        if matches!(closed, Ok(false)) {
            return closed;
        }
        // EOF ends each Store/attachment, and close_paced then awaited the native
        // retirement receipt. Every thread and its TLS destructors have ended here.
        self.trunk.stop_workers();
        closed
    }

    /// A shard's terminal cleanup, driven by its runtime task. A canceled borrowed wait
    /// keeps the first error and every unfinished owner in the engine for the next wait.
    /// The result follows worker EOF and native retirement, owner drain and device-attachment retirement.
    pub async fn finish_async(&mut self) -> Result<(), Error> {
        let mut finish = std::pin::pin!(self.finish_inner());
        std::future::poll_fn(|cx| {
            let current = slates_rt::futures::current_task()
                .is_some_and(|task| slates_rt::waker::waker_for(task.0).will_wake(cx.waker()));
            if !current {
                return std::task::Poll::Ready(Err(Error::InvalidArgument {
                    what: "an async shard finish polled outside its runtime task",
                }));
            }
            std::future::Future::poll(finish.as_mut(), cx)
        })
        .await
    }

    async fn finish_inner(&mut self) -> Result<(), Error> {
        if self
            .trunk
            .pool_mut()
            .is_some_and(|pool| pool.workers() != 0 && !pool.retirement_owned())
        {
            return Err(Error::InvalidArgument {
                what: "runtime finish without adopted native worker retirement",
            });
        }
        if let Some(error) = self.checkpoint.as_ref().and_then(|c| c.error.as_ref()) {
            self.terminal_error.get_or_insert_with(|| error.clone());
        }
        while !self.terminal_done {
            loop {
                match self.stop_workers_paced() {
                    Ok(true) => break,
                    Err(error) => {
                        // Pool close reports its error only after EOF; it was dropped by
                        // stop_workers_paced, so no unfinished worker can reuse a grant.
                        self.terminal_error.get_or_insert(error);
                        break;
                    }
                    Ok(false) => {
                        if let Err(error) = self.wait_completion().await {
                            self.terminal_error.get_or_insert(error);
                        }
                    }
                }
            }
            loop {
                match self.store.drain_paced() {
                    Ok(true) => break,
                    Err(error) => {
                        // The Store preserves its first failure until every issued transfer
                        // has retired; detach must still run before this error is returned.
                        self.terminal_error.get_or_insert(error);
                        break;
                    }
                    Ok(false) => {
                        if self.store.io_outstanding() {
                            if let Err(error) = self.store.wait_completion().await {
                                self.terminal_error.get_or_insert(error);
                            }
                        } else {
                            slates_rt::futures::yield_now().await;
                        }
                    }
                }
            }
            // An interrupted checkpoint's unsubmitted pages and new metadata remain
            // owned until the accepted writes above have retired. Abandoning it never
            // publishes durability or permits a late write to a reused extent.
            loop {
                match self.store.abort_checkpoint_paced() {
                    Ok(true) => break,
                    Err(error) => {
                        self.terminal_error.get_or_insert(error);
                        break;
                    }
                    Ok(false) => {
                        if self.store.io_outstanding() {
                            if let Err(error) = self.store.wait_completion().await {
                                self.terminal_error.get_or_insert(error);
                            }
                        } else {
                            slates_rt::futures::yield_now().await;
                        }
                    }
                }
            }
            if let Err(error) = self.trunk.abort_save(&mut self.store) {
                self.terminal_error.get_or_insert(error);
            }
            if let Err(error) = self.store.finish_async().await {
                if !self.store.finished() {
                    return Err(error);
                }
                self.terminal_error.get_or_insert(error);
            }
            self.checkpoint = None;
            self.terminal_done = true;
        }
        self.terminal_error.clone().map_or(Ok(()), Err)
    }

    /// The actor retains no native file after this terminal check.
    pub(crate) fn actor_finished(&self) -> bool {
        self.terminal_done
            && self.store.finished()
            && self.store.original_retired()
            && self.trunk.pool_workers().is_none()
    }

    /// The store's file after worker retirement, and whether every submitted device write
    /// landed. Unfinished packing and the active memtable are not flushed; recovery keeps
    /// the last checkpoint's contract (`Store::into_file`).
    /// No device operation, receipt wait or native join occurs after this check.
    pub(crate) fn into_file_finished(mut self) -> IntoFile<Self, F> {
        if !self.terminal_done || !self.store.finished() || self.trunk.pool_workers().is_some() {
            return IntoFile::Refused {
                owner: self,
                error: Error::InvalidArgument {
                    what: "file extraction before shard finish",
                },
            };
        }
        match self.store.into_file_finished() {
            IntoFile::Finished { file, result } => IntoFile::Finished {
                file,
                result: self.terminal_error.take().map_or(result, Err),
            },
            IntoFile::Refused { owner, error } => {
                self.store = owner;
                IntoFile::Refused { owner: self, error }
            }
        }
    }

    pub fn into_file(mut self) -> IntoFile<Self, F> {
        if self.terminal_done {
            return self.into_file_finished();
        }
        if slates_rt::registry::current_shard().is_some() && !crate::store::blocking_permitted() {
            return IntoFile::Refused {
                owner: self,
                error: Error::InvalidArgument {
                    what: "unfinished shard consumed by a runtime",
                },
            };
        }
        self.close_worker_inputs();
        let mut first = self.terminal_error.take();
        if let Some(pool) = self.trunk.pool_mut()
            && let Err(error) = pool.close_blocking(&mut self.store)
        {
            first.get_or_insert(error);
        }
        self.trunk.stop_workers();
        match self.store.into_file() {
            IntoFile::Finished { file, result } => IntoFile::Finished {
                file,
                result: first.map_or(result, Err),
            },
            IntoFile::Refused { owner, error } => {
                self.store = owner;
                self.terminal_error = first;
                IntoFile::Refused { owner: self, error }
            }
        }
    }

    fn apply(&mut self, key: &[u8], op: Op, value: &[u8]) -> Result<(), Error> {
        self.no_worker_failure()?;
        self.no_checkpoint_mutation()?;
        if self.store.fenced() {
            return Err(Error::Io {
                op: "apply a shard entry",
                detail: "the store was fenced by a failed write or flush".into(),
            });
        }
        self.trim();
        // One hash of the key serves the record cache and the memtable.
        let h = crate::branch::filter::hash(key);
        // A write makes the key's cached record stale: it goes before the write is answered.
        if let Some(r) = self.records.as_mut() {
            r.invalidate(key, h);
        }
        let mut before = self.mem.bytes();
        let t = self.timed.then(std::time::Instant::now);
        match self.mem.insert_hashed(key, h, op, value) {
            Err(Error::LimitExceeded { .. }) if !self.mem.is_empty() => {
                if op == Op::Put && self.metadata_full() {
                    return Err(self.metadata_refusal());
                }
                let r = self.timed.then(std::time::Instant::now);
                self.rotate()?;
                let ns = ns_since(r);
                self.flush_stats.rotate_ns = self.flush_stats.rotate_ns.saturating_add(ns);
                before = self.mem.bytes();
                self.mem.insert_hashed(key, h, op, value)?;
            }
            other => other?,
        }
        let ns = ns_since(t);
        self.flush_stats.insert_ns = self.flush_stats.insert_ns.saturating_add(ns);
        self.pace(self.mem.bytes().saturating_sub(before), false)
    }

    /// A range's owned request remains unapplied when its rotation stops for work still out.
    /// HashMem's capacity refusal changes nothing; record invalidation follows insertion so a
    /// yielded request leaves the previous value and its cache entry reachable.
    fn apply_paced(&mut self, key: &[u8], op: Op, value: &[u8], keys: u64) -> Result<bool, Error> {
        self.calm = false;
        self.no_worker_failure()?;
        self.no_checkpoint_mutation()?;
        self.require_async_backend()?;
        if self.store.fenced() {
            return Err(Error::Io {
                op: "apply a shard entry",
                detail: "the store was fenced by a failed write or flush".into(),
            });
        }
        self.trunk.clear_io_wait();
        if self.rotation.is_some() && !self.rotate_paced(keys)? {
            return Ok(false);
        }
        let h = crate::branch::filter::hash(key);
        let mut before = self.mem.bytes();
        match self.mem.insert_hashed(key, h, op, value) {
            Err(Error::LimitExceeded { .. }) if !self.mem.is_empty() => {
                if op == Op::Put && self.metadata_full() {
                    return Err(self.metadata_refusal());
                }
                if !self.rotate_paced(keys)? {
                    return Ok(false);
                }
                before = self.mem.bytes();
                self.mem.insert_hashed(key, h, op, value)?;
            }
            other => other?,
        }
        self.trim();
        if let Some(r) = self.records.as_mut() {
            r.invalidate(key, h);
        }
        self.pace(self.mem.bytes().saturating_sub(before), true)?;
        Ok(true)
    }

    pub(crate) fn put_paced(&mut self, key: &[u8], value: &[u8], keys: u64) -> Result<bool, Error> {
        self.apply_paced(key, Op::Put, value, keys)
    }

    pub(crate) fn delete_paced(&mut self, key: &[u8], keys: u64) -> Result<bool, Error> {
        self.apply_paced(key, Op::Delete, &[], keys)
    }

    /// Records `key` holding `value`.
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        self.apply(key, Op::Put, value)
    }

    /// Records `key` deleted.
    pub fn delete(&mut self, key: &[u8]) -> Result<(), Error> {
        self.apply(key, Op::Delete, &[])
    }

    /// Makes `writes` (each key's value, or its deletion where `None`) ready to take effect
    /// together ([`Self::commit_batch`]), so a caller can make its own record of them durable in
    /// between: every step the engine may refuse runs here, and a refusal leaves every row as it
    /// was. A batch the active memtable has room for costs no I/O; one an empty memtable holds
    /// rotates the full one first; a larger one is packed into a branch of its own, the
    /// memtables before it flushed into the trunk first, so the branch is the newest source a
    /// read meets. A preparation not committed goes back through [`Self::abort_batch`]. Refused
    /// on a shard with an async writer attached, whose writes the blocking packing here does not
    /// order with.
    pub fn prepare_batch(
        &mut self,
        writes: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    ) -> Result<PreparedBatch, Error> {
        self.prepare_sorted_batch(writes)
    }

    /// Unified zero-copy preparation of any strictly ascending [`SortedBatch`], sharing every
    /// rotation, flush, metadata-limit, and branch-packing guarantee with [`Self::prepare_batch`].
    pub fn prepare_sorted_batch<B: SortedBatch>(
        &mut self,
        writes: &B,
    ) -> Result<PreparedBatch, Error> {
        self.no_worker_failure()?;
        self.no_checkpoint_mutation()?;
        if self.store.has_issuer() {
            return Err(Error::InvalidArgument {
                what: "a prepared batch on a shard with an attached async writer",
            });
        }
        if self.store.fenced() {
            return Err(Error::Io {
                op: "apply a shard entry",
                detail: "the store was fenced by a failed write or flush".into(),
            });
        }
        if writes.is_empty() {
            return Ok(PreparedBatch(Prepared::Empty));
        }
        let shape = BatchShape::of(writes)?;
        self.trim();
        if self.batch_fits_now(shape.bytes)? {
            return Ok(PreparedBatch(Prepared::Memtable {
                bytes: shape.bytes,
                len: shape.len,
            }));
        }
        if shape.puts && self.metadata_full() {
            return Err(self.metadata_refusal());
        }
        if self.batch_fits_rotated(shape.bytes)? {
            return Ok(PreparedBatch(Prepared::Memtable {
                bytes: shape.bytes,
                len: shape.len,
            }));
        }
        self.pack_batch(writes, &shape)
            .map(|branch| PreparedBatch(Prepared::Branch(branch)))
    }

    /// Whether a batch of `bytes`, no larger than a memtable, fits the memtable a rotation of
    /// the full one leaves ([`Self::batch_fits_now`]); a larger batch is not tried.
    fn batch_fits_rotated(&mut self, bytes: usize) -> Result<bool, Error> {
        if bytes > self.mem_limit {
            return Ok(false);
        }
        if !self.mem.is_empty() {
            self.rotate()?;
        }
        self.batch_fits_now(bytes)
    }

    /// Whether a batch of `bytes` fits the active memtable once the shares of the work its puts
    /// owe are paid (pacing, as [`Self::pace`] pays a put's), which happens only when it fits.
    fn batch_fits_now(&mut self, bytes: usize) -> Result<bool, Error> {
        if bytes > self.mem.room() {
            return Ok(false);
        }
        self.grow(false)?;
        self.pay_shares(bytes, self.mem.room().saturating_sub(bytes), false)?;
        Ok(bytes <= self.mem.room())
    }

    /// `writes` packed into a branch no trunk holds yet, after every memtable before them went
    /// into the trunk and its root has room for one more branch. A refusal mid-pack releases the
    /// extents the branch took.
    fn pack_batch<B: SortedBatch>(
        &mut self,
        writes: &B,
        shape: &BatchShape,
    ) -> Result<Branch, Error> {
        self.flush()?;
        // The flush put the memtables in the trunk, which may have crossed the metadata limit
        // [`Self::prepare_batch`] checked before it: a batch of puts is then refused here, before
        // its branch is packed (A-946 R22).
        if shape.puts && self.metadata_full() {
            return Err(self.metadata_refusal());
        }
        if !self.trunk.has_room() {
            self.trunk.make_room(&mut self.store)?;
        }
        // The batch's bytes in extents, and one for the last partial one, as a packing's grant.
        let run = self.store.run_bytes().max(1);
        let extents = crate::util::div_ceil_usize(shape.bytes, run)
            .unwrap_or(0)
            .saturating_add(1);
        self.grow_for(u64::try_from(extents).unwrap_or(u64::MAX))?;
        let mut builder = Builder::new(&mut self.store, Keys::Exactly(shape.keys))?;
        if let Err(error) = fill_batch(&mut builder, &mut self.store, writes) {
            builder.abort(&mut self.store)?;
            return Err(error);
        }
        builder.into_branch(&mut self.store)
    }

    /// Makes the prepared `writes` take effect, the same `writes` [`Self::prepare_batch`] was
    /// given: entries into the memtable it found room in, or its branch into the trunk as the
    /// newest, the memtables kept for reads given back, since they are read before the trunk
    /// and may hold older values of its keys. Refused only for a batch not the one prepared.
    pub fn commit_batch(
        &mut self,
        prepared: PreparedBatch,
        writes: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    ) -> Result<(), Error> {
        self.commit_sorted_batch(prepared, writes)
    }

    /// Unified zero-copy commit of a [`SortedBatch`] prepared by [`Self::prepare_sorted_batch`].
    pub fn commit_sorted_batch<B: SortedBatch>(
        &mut self,
        prepared: PreparedBatch,
        writes: &B,
    ) -> Result<(), Error> {
        match prepared.0 {
            Prepared::Empty => Ok(()),
            Prepared::Memtable { bytes, len } => self.insert_batch(writes, (len, bytes)),
            Prepared::Branch(branch) => {
                if let Some(records) = self.records.as_mut()
                    && let Err(error) = writes.visit(|key, _, h| {
                        records.invalidate(key, h);
                        Ok(())
                    })
                {
                    branch.release_extents(&mut self.store)?;
                    return Err(error);
                }
                self.give_back_kept();
                self.kept_whole = false;
                self.trunk.add(branch);
                self.metadata_look = None;
                self.ops = self
                    .ops
                    .wrapping_add(u64::try_from(writes.len()).unwrap_or(u64::MAX));
                self.flush_stats.flushes = self.flush_stats.flushes.saturating_add(1);
                Ok(())
            }
        }
    }

    /// `writes` into the active memtable, which [`Self::prepare_sorted_batch`] found room for
    /// with each put's share of work already paid: installs a multi-entry sorted batch directly as
    /// a completed sorted run without re-running the tail's radix sort.
    fn insert_batch<B: SortedBatch>(
        &mut self,
        writes: &B,
        (len, bytes): (usize, usize),
    ) -> Result<(), Error> {
        if writes.len() != len {
            return Err(Error::InvalidArgument {
                what: "a batch whose length differs from what was prepared",
            });
        }
        let Some((first_key, last_key)) = writes.bounds() else {
            return Err(Error::InvalidArgument {
                what: "a batch whose bounds do not match its length",
            });
        };
        let t = self.timed.then(std::time::Instant::now);
        let ordered = self.order_paced || !self.mem.mirrored();
        let records = &mut self.records;
        let moved = self.mem.insert_sorted_batch(
            (len, bytes),
            (first_key, last_key),
            (ordered, self.order_bound),
            |emit| {
                writes.visit(|key, value, h| {
                    let (op, val) = match value {
                        Some(val) => (Op::Put, val),
                        None => (Op::Delete, &[][..]),
                    };
                    if let Some(r) = records.as_mut() {
                        r.invalidate(key, h);
                    }
                    emit(key, op, val, h)
                })
            },
        )?;
        self.ops = self.ops.wrapping_add(u64::try_from(len).unwrap_or(u64::MAX));
        let f = &mut self.flush_stats;
        f.order_moves = f
            .order_moves
            .saturating_add(u64::try_from(moved).unwrap_or(u64::MAX));
        let ns = ns_since(t);
        self.flush_stats.insert_ns = self.flush_stats.insert_ns.saturating_add(ns);
        Ok(())
    }

    /// Gives back a preparation not committed: a packed branch's extents released.
    pub fn abort_batch(&mut self, prepared: PreparedBatch) -> Result<(), Error> {
        match prepared.0 {
            Prepared::Empty | Prepared::Memtable { .. } => Ok(()),
            Prepared::Branch(branch) => branch.release_extents(&mut self.store),
        }
    }

    /// The value `key` holds, into `value`; false when it holds none.
    pub fn get(&mut self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        self.count_get();
        self.lookup(key, value)
    }

    /// [`Self::get`] using a precomputed `hash` ([`key_hash`]) so callers that already hashed
    /// `key` for an overlay probe avoid hashing the key twice.
    pub fn get_hashed(
        &mut self,
        key: &[u8],
        hash: u64,
        value: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        self.count_get();
        self.lookup_hashed(key, hash, value)
    }

    /// [`Self::get`] made only if it can finish without waiting for the device or for a write
    /// still out over a page it needs: `Some` of its answer, or `None` when a page it needs is
    /// not in memory now, with `value` left empty, for the caller to take the paced path
    /// ([`Self::get_async`]), which counts the get.
    pub(crate) fn get_now(
        &mut self,
        key: &[u8],
        value: &mut Vec<u8>,
    ) -> Result<Option<bool>, Error> {
        if let Some(found) = self.get_calm(key, value)? {
            return Ok(Some(found));
        }
        self.calm = false;
        self.store.begin_no_wait();
        let found = self.lookup(key, value);
        let refused = self.store.end_no_wait();
        match found {
            Ok(found) => {
                self.count_get();
                Ok(Some(found))
            }
            Err(_) if refused => {
                value.clear();
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// [`Self::scan`] made only if it can finish without waiting for the device or for a write
    /// still out over a page it needs: `Some` of its answer, or `None` when a page it needs is
    /// not in memory now, the rows it took and `next` back as they were and the scan uncounted,
    /// for the caller to take the paced path ([`Self::scan_async`]).
    pub(crate) fn scan_now(
        &mut self,
        from: &[u8],
        end: Option<&[u8]>,
        limit: usize,
        out: &mut Rows,
        next: &mut Vec<u8>,
    ) -> Result<Option<bool>, Error> {
        self.calm = false;
        let rows = out.len();
        let counted = (self.scans, self.scan_segments, self.scan_listed);
        self.store.begin_no_wait();
        let scanned = self.scan(from, end, limit, out, next);
        let refused = self.store.end_no_wait();
        match scanned {
            Ok(more) => Ok(Some(more)),
            Err(_) if refused => {
                out.truncate(rows);
                next.clear();
                (self.scans, self.scan_segments, self.scan_listed) = counted;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// A get the memtables and the kept memtables answer whole, with nothing of the kept
    /// memtables out or to tend, no region trimming and the tuning cycle not ending: it reads
    /// the device for nothing and changes nothing the memory budget or maintenance looks at, so
    /// neither looks again after it, and the last look's answer stands ([`Self::calm`]). Every
    /// operation, maintenance step and turn ends with those looks, and between them only an
    /// operation changes the engine. `None`, the get not made, when any of that does not hold
    /// or a key of the same hash leaves the trunk to answer: the full path ([`Self::lookup`]).
    fn get_calm(&mut self, key: &[u8], value: &mut Vec<u8>) -> Result<Option<bool>, Error> {
        let cycle_ends =
            self.memory.is_some() && self.ops_since.saturating_add(1) >= self.cycle_ops;
        if !self.kept_whole
            || self.kept.is_empty()
            || self.kept_out
            || !self.kept_lists.is_empty()
            || self.trim_cache > 0
            || self.trim_records > 0
            || cycle_ends
        {
            return Ok(None);
        }
        let hash = crate::branch::filter::hash(key);
        let mut found = None;
        if !self.mem.is_empty() {
            found = self.mem.get_hashed(key, hash, value)?;
        }
        if found.is_none()
            && let Some(p) = &self.packing
        {
            found = p.mem.get_hashed(key, hash, value)?;
        }
        for f in self.frozen.iter().rev() {
            if found.is_some() {
                break;
            }
            found = f.mem.get_hashed(key, hash, value)?;
        }
        if found.is_none() {
            match self.kept_get(key, hash, value)? {
                KeptAnswer::Found(op) => {
                    found = Some(op);
                    self.kept_hits = self.kept_hits.saturating_add(1);
                }
                KeptAnswer::Absent => {
                    self.kept_absent = self.kept_absent.saturating_add(1);
                    value.clear();
                }
                KeptAnswer::Unknown => return Ok(None),
            }
        }
        if self.memory.is_some() {
            self.ops_since = self.ops_since.saturating_add(1);
            self.ops = self.ops.wrapping_add(1);
        }
        self.calm = true;
        Ok(Some(found == Some(Op::Put)))
    }

    /// Whether the last operation made inline was a calm get ([`Self::get_calm`]).
    pub(crate) fn calm(&self) -> bool {
        self.calm
    }

    fn lookup(&mut self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        self.lookup_hashed(key, crate::branch::filter::hash(key), value)
    }

    fn lookup_hashed(
        &mut self,
        key: &[u8],
        hash: u64,
        value: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        // An empty memtable holds no key: its index is not probed.
        let mut found = if self.mem.is_empty() {
            None
        } else {
            self.mem.get_hashed(key, hash, value)?
        };
        if found.is_none()
            && let Some(p) = &self.packing
        {
            found = p.mem.get_hashed(key, hash, value)?;
        }
        // The frozen memtables, newest first.
        for f in self.frozen.iter().rev() {
            if found.is_some() {
                break;
            }
            found = f.mem.get_hashed(key, hash, value)?;
        }
        // Then the kept memtables, packed but readable, newest first. When they hold every record
        // the trunk does, a key none holds is held by none.
        if found.is_none() && !self.kept.is_empty() {
            self.tend_kept()?;
            match self.kept_get(key, hash, value)? {
                KeptAnswer::Found(op) => {
                    found = Some(op);
                    self.kept_hits = self.kept_hits.saturating_add(1);
                }
                KeptAnswer::Absent if self.kept_whole => {
                    self.kept_absent = self.kept_absent.saturating_add(1);
                    value.clear();
                    if self.kept_crowded() {
                        self.fit_kept(false);
                    }
                    return Ok(false);
                }
                KeptAnswer::Absent | KeptAnswer::Unknown => {}
            }
        }
        let mut ghost = false;
        if found.is_none()
            && let Some(r) = self.records.as_mut()
        {
            match r.lookup(key, hash) {
                crate::records::Lookup::Hit(cached) => {
                    value.clear();
                    value.extend_from_slice(cached);
                    return Ok(true);
                }
                crate::records::Lookup::Miss { ghost: named } => ghost = named,
            }
        }
        if found.is_none() {
            // A miss the ghost named is timed: a larger record cache would have served it, so
            // its trunk lookup is what growing the cache saves (the tuner's marginal gain,
            // research/36). Other misses' lookups price nothing, and are not timed.
            let t = ghost.then(std::time::Instant::now);
            found = self.trunk.get_hashed(&mut self.store, key, hash, value)?;
            if let Some(r) = self.records.as_mut() {
                self.record_ghost_ns = self.record_ghost_ns.saturating_add(ns_since(t));
                if found == Some(Op::Put) {
                    r.insert(key, hash, value);
                }
            }
        }
        // The get may have grown the caches: the kept memtables give way before it returns.
        if self.kept_crowded() {
            self.fit_kept(false);
        }
        Ok(found == Some(Op::Put))
    }

    /// A runtime lookup keeps its source borrows until the owned request is answered.
    /// Memtable and record hits complete immediately; device demand reads yield.
    pub(crate) async fn get_async(
        &mut self,
        key: &[u8],
        value: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        self.require_async_backend()?;
        self.count_get();
        // The key's filter hash, once for the memtables and every branch on its path.
        let hash = crate::branch::filter::hash(key);
        let mut found = self.mem.get_hashed(key, hash, value)?;
        if found.is_none()
            && let Some(p) = &self.packing
        {
            found = p.mem.get_hashed(key, hash, value)?;
        }
        // The frozen memtables, newest first.
        for f in self.frozen.iter().rev() {
            if found.is_some() {
                break;
            }
            found = f.mem.get_hashed(key, hash, value)?;
        }
        // Then the kept memtables, packed but readable, newest first. When they hold every record
        // the trunk does, a key none holds is held by none.
        if found.is_none() && !self.kept.is_empty() {
            self.tend_kept()?;
            match self.kept_get(key, hash, value)? {
                KeptAnswer::Found(op) => {
                    found = Some(op);
                    self.kept_hits = self.kept_hits.saturating_add(1);
                }
                KeptAnswer::Absent if self.kept_whole => {
                    self.kept_absent = self.kept_absent.saturating_add(1);
                    value.clear();
                    if self.kept_crowded() {
                        self.fit_kept(false);
                    }
                    return Ok(false);
                }
                KeptAnswer::Absent | KeptAnswer::Unknown => {}
            }
        }
        let mut ghost = false;
        if found.is_none()
            && let Some(r) = self.records.as_mut()
        {
            match r.lookup(key, hash) {
                crate::records::Lookup::Hit(cached) => {
                    value.clear();
                    value.extend_from_slice(cached);
                    return Ok(true);
                }
                crate::records::Lookup::Miss { ghost: named } => ghost = named,
            }
        }
        if found.is_none() {
            // A miss the ghost named is timed: a larger record cache would have served it, so
            // its trunk lookup is what growing the cache saves (the tuner's marginal gain,
            // research/36). Other misses' lookups price nothing, and are not timed.
            let t = ghost.then(std::time::Instant::now);
            found = self
                .trunk
                .get_hashed_async(&mut self.store, key, hash, value)
                .await?;
            if let Some(r) = self.records.as_mut() {
                self.record_ghost_ns = self.record_ghost_ns.saturating_add(ns_since(t));
                if found == Some(Op::Put) {
                    r.insert(key, hash, value);
                }
            }
        }
        // The get may have grown the caches: the kept memtables give way before it returns.
        if self.kept_crowded() {
            self.fit_kept(false);
        }
        Ok(found == Some(Op::Put))
    }

    /// A page of the range `[from, end)` (to the end with no `end`): up to `limit` keys that
    /// hold values, in key order, appended to `out`; true when the page filled before the range
    /// ended, with the key to continue from in `next`. The continuation is the next key any
    /// source holds, which may be one a deletion hides: the next page then starts there and
    /// reads it as absent. As S3's listings page, so no scan state lives across writes. Each key
    /// reads its newest entry: the memtable, the one being packed, then the trunk leaf by leaf
    /// (`Trunk::segments`); a deletion hides the key. A row costs no allocation once `out`,
    /// `next` and the shard's own scan buffer have grown.
    pub fn scan(
        &mut self,
        from: &[u8],
        end: Option<&[u8]>,
        limit: usize,
        out: &mut Rows,
        next: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        let more = self.scan_inner(from, end, limit, out, next);
        self.look_when_due();
        // A scan may have read pages into the cache: the kept memtables give way before it
        // returns.
        if self.kept_crowded() {
            self.fit_kept(false);
        }
        more
    }

    fn scan_inner(
        &mut self,
        from: &[u8],
        end: Option<&[u8]>,
        limit: usize,
        out: &mut Rows,
        next: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        next.clear();
        if limit == 0 {
            next.extend_from_slice(from);
            return Ok(true);
        }
        // A walk of a memtable sees its sorted runs: what arrived since the last scan is sorted
        // into one first, and a packing memtable's sort, if unfinished, is finished.
        self.mem.seal();
        if let Some(p) = self.packing.as_mut() {
            p.mem.seal();
        }
        // A frozen memtable a worker sorts kept no order of its own: its first scan sorts it,
        // once, as nothing writes it after. Scans from here have the active memtable ordered
        // as it fills, so the next seals sort little.
        for f in &mut self.frozen {
            f.mem.seal();
        }
        self.order_paced = true;
        let mut active = std::mem::replace(&mut self.scan_active, MemCursor::empty());
        // A seek of the runs is timed when they are many: the price of the comparisons they add.
        let (many, one) = self.mem.seek_comparisons();
        let step_extra = self.mem.step_comparisons();
        let t = (many > one).then(std::time::Instant::now);
        active.seek(&self.mem, from)?;
        let seek_ns = ns_since(t);
        let seek_timed = t.is_some() && active.walk.run_work().0 > 0;
        let mut packing = match &self.packing {
            Some(p) => {
                let mut c = std::mem::replace(&mut self.scan_packing, MemCursor::empty());
                c.seek(&p.mem, from)?;
                Some(c)
            }
            None => None,
        };
        // A cursor a frozen memtable, newest first; each sealed above, so none changes under the
        // scan.
        let mut frozen = std::mem::take(&mut self.scan_frozen);
        frozen.resize_with(self.frozen.len(), MemCursor::empty);
        for (c, f) in frozen.iter_mut().zip(self.frozen.iter().rev()) {
            c.seek(&f.mem, from)?;
        }
        self.scans = self.scans.saturating_add(1);
        let trunk = &self.trunk;
        let store = &mut self.store;
        let key = &mut self.scan_key;
        let scan_segments = &mut self.scan_segments;
        let scan_listed = &mut self.scan_listed;
        // The trunk's leaf segments, found one at a time from the seek's key: a segment's
        // sources (a branch each), and where the next starts.
        let seg_from = &mut self.scan_from;
        let seg_end = &mut self.scan_end;
        seg_from.clear();
        seg_from.extend_from_slice(from);
        let mut sources: Vec<Source<'_>> = reuse(std::mem::take(&mut self.scan_sources));
        let passed = &mut self.scan_passed;
        let charges = &mut self.scan_charges;
        charges.clear();
        let mut trunk_done = false;
        let mut merge: ScanMerge<'_> = std::mem::take(&mut self.scan_merge).recycle(store);
        let before_end = |k: &[u8]| end.is_none_or(|e| k < e);
        let mut taken = 0usize;
        // Every error ends the walk here, so the merge gives its sources' pages and spans back to
        // the store before the scan returns it (`ScanMerge::close`): a scan refused a page that
        // would wait ([`Self::scan_now`]) holds none of the store's buffers after.
        let walked: Result<bool, Error> = 'walk: loop {
            // The trunk's next key: from the segment open, or the next segment's first.
            while merge.entry().is_none() {
                if trunk_done || !before_end(seg_from) {
                    break;
                }
                let bounded = match trunk.segment_at(seg_from, &mut sources, seg_end, passed) {
                    Ok(bounded) => bounded,
                    Err(error) => break 'walk Err(error),
                };
                *scan_segments = scan_segments.saturating_add(1);
                *scan_listed =
                    scan_listed.saturating_add(u64::try_from(sources.len()).unwrap_or(u64::MAX));
                // Each segment ends past its start, so the walk moves a leaf a step and ends.
                if bounded && seg_end.as_slice() <= seg_from.as_slice() {
                    break 'walk Err(Error::Corruption {
                        what: "a trunk segment's bounds",
                        why: crate::error::Malformed::OutOfOrder,
                    });
                }
                let hi = match (bounded, end) {
                    (true, Some(e)) if e < seg_end.as_slice() => Some(e),
                    (true, _) => Some(seg_end.as_slice()),
                    (false, e) => e,
                };
                // Sources are timed only when the descent gave more than the one a consolidated
                // path keeps: what earns rent.
                let spare = crate::trunk::earns_rent(passed);
                if let Err(error) = merge.open(store, &sources, seg_from, hi, end.is_some(), spare)
                {
                    break 'walk Err(error);
                }
                // Each pivot's rent: the measured time its sources took to open, all an index
                // pivot gave, all but the dearest of the deepest that gave any (research/50 §14).
                crate::trunk::rents(passed, merge.open_ns(), charges);
                if bounded {
                    std::mem::swap(seg_from, seg_end);
                } else {
                    trunk_done = true;
                }
            }
            // The smallest key any source holds next, copied so the sources can move.
            let tree = merge.entry().map(|(k, _, _)| k);
            let mem_a = active.key().filter(|k| before_end(k));
            let mem_p = packing
                .as_ref()
                .and_then(MemCursor::key)
                .filter(|k| before_end(k));
            let mem_f = frozen
                .iter()
                .filter_map(MemCursor::key)
                .filter(|k| before_end(k))
                .min();
            let mem_least = [mem_a, mem_p, mem_f].into_iter().flatten().min();
            // The trunk's one source holds the next keys, before any a memtable holds: its rows
            // go out in a run, with no merge of sources a row. A run moves the source at least
            // once (its first key is before every bound), so the walk goes round again, opening
            // the next segment where the run ended this one: a run of deletions to a segment's
            // end pushes nothing and must not end the scan. A merge of several sources takes the
            // step below.
            if taken < limit && tree.is_some_and(|t| mem_least.is_none_or(|m| t < m)) {
                match merge.push_run(store, limit.saturating_sub(taken), mem_least, out) {
                    Ok(Some(n)) => {
                        taken = taken.saturating_add(n);
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) => break Err(error),
                }
            }
            let tree = merge.entry().map(|(k, _, _)| k);
            let Some(least) = [mem_a, mem_p, mem_f, tree].into_iter().flatten().min() else {
                break Ok(false);
            };
            key.clear();
            key.extend_from_slice(least);
            if taken == limit {
                next.extend_from_slice(key);
                break Ok(true);
            }
            // The newest source holding the key decides; every source holding it moves past it.
            let mut decided = false;
            if active.key() == Some(key.as_slice()) {
                decided = true;
                if active.op == Op::Put {
                    out.push(key, &active.value);
                    taken = taken.saturating_add(1);
                }
                if let Err(error) = active.advance(&self.mem) {
                    break Err(error);
                }
            }
            if let (Some(c), Some(p)) = (packing.as_mut(), self.packing.as_ref())
                && c.key() == Some(key.as_slice())
            {
                if !decided {
                    decided = true;
                    if c.op == Op::Put {
                        out.push(key, &c.value);
                        taken = taken.saturating_add(1);
                    }
                }
                if let Err(error) = c.advance(&p.mem) {
                    break Err(error);
                }
            }
            for (c, f) in frozen.iter_mut().zip(self.frozen.iter().rev()) {
                if c.key() != Some(key.as_slice()) {
                    continue;
                }
                if !decided {
                    decided = true;
                    if c.op == Op::Put {
                        out.push(key, &c.value);
                        taken = taken.saturating_add(1);
                    }
                }
                if let Err(error) = c.advance(&f.mem) {
                    break 'walk Err(error);
                }
            }
            if let Some((k, op, v)) = merge.entry()
                && k == key.as_slice()
            {
                if !decided && op == Op::Put {
                    out.push(key, v);
                    taken = taken.saturating_add(1);
                }
                if let Err(error) = merge.next(store) {
                    break Err(error);
                }
            }
        };
        let more = match walked {
            Ok(more) => more,
            Err(error) => {
                merge.close(store);
                return Err(error);
            }
        };
        let (skipped, opened) = merge.counts();
        self.scan_merge = merge.recycle(store);
        self.scan_sources = reuse(sources);
        self.scan_skipped = self.scan_skipped.saturating_add(skipped);
        self.scan_opened = self.scan_opened.saturating_add(opened);
        self.scan_active = active;
        if let Some(c) = packing {
            self.scan_packing = c;
        }
        self.scan_frozen = frozen;
        // What the walks merged from the runs stays merged for the next seek of that range.
        if !self.scan_charges.is_empty() {
            let (read_ns, write_ns) = self.store.page_costs();
            let pages = crate::trunk::PageCosts {
                read_ns,
                write_ns,
                extent_pages: u64::from(self.store.extent_pages()),
            };
            self.trunk.charge(&self.scan_charges, pages);
        }
        let (run_seeks, run_steps) = self.scan_active.walk.run_work();
        self.mem.adopt(&mut self.scan_active.walk);
        if let Some(p) = self.packing.as_mut() {
            p.mem.adopt(&mut self.scan_packing.walk);
        }
        if many > one {
            let seek_ns = if seek_timed { Some(seek_ns) } else { None };
            self.charge_runs(seek_ns, many, one, run_seeks, run_steps, step_extra);
        }
        Ok(more)
    }

    /// A runtime scan owns its complete page while source borrows yield for demand reads.
    /// The merge guard returns every cursor and its buffers on completion, error or cancel.
    pub(crate) async fn scan_async(
        &mut self,
        from: &[u8],
        end: Option<&[u8]>,
        limit: usize,
        out: &mut Rows,
        next: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        let more = self.scan_async_inner(from, end, limit, out, next).await;
        self.look_when_due();
        // A scan may have read pages into the cache: the kept memtables give way before it
        // returns.
        if self.kept_crowded() {
            self.fit_kept(false);
        }
        more
    }

    async fn scan_async_inner(
        &mut self,
        from: &[u8],
        end: Option<&[u8]>,
        limit: usize,
        out: &mut Rows,
        next: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        self.require_async_backend()?;
        next.clear();
        if limit == 0 {
            next.extend_from_slice(from);
            return Ok(true);
        }
        // A walk of a memtable sees its sorted runs: what arrived since the last scan is sorted
        // into one first, and a packing memtable's sort, if unfinished, is finished.
        self.mem.seal();
        if let Some(p) = self.packing.as_mut() {
            p.mem.seal();
        }
        // A frozen memtable a worker sorts kept no order of its own: its first scan sorts it,
        // once, as nothing writes it after. Scans from here have the active memtable ordered
        // as it fills, so the next seals sort little.
        for f in &mut self.frozen {
            f.mem.seal();
        }
        self.order_paced = true;
        let mut active = std::mem::replace(&mut self.scan_active, MemCursor::empty());
        // A seek of the runs is timed when they are many: the price of the comparisons they add.
        let (many, one) = self.mem.seek_comparisons();
        let step_extra = self.mem.step_comparisons();
        let t = (many > one).then(std::time::Instant::now);
        active.seek(&self.mem, from)?;
        let seek_ns = ns_since(t);
        let seek_timed = t.is_some() && active.walk.run_work().0 > 0;
        let mut packing = match &self.packing {
            Some(p) => {
                let mut c = std::mem::replace(&mut self.scan_packing, MemCursor::empty());
                c.seek(&p.mem, from)?;
                Some(c)
            }
            None => None,
        };
        // A cursor a frozen memtable, newest first; each sealed above, so none changes under the
        // scan.
        let mut frozen = std::mem::take(&mut self.scan_frozen);
        frozen.resize_with(self.frozen.len(), MemCursor::empty);
        for (c, f) in frozen.iter_mut().zip(self.frozen.iter().rev()) {
            c.seek(&f.mem, from)?;
        }
        self.scans = self.scans.saturating_add(1);
        let trunk = &mut self.trunk;
        let key = &mut self.scan_key;
        let scan_segments = &mut self.scan_segments;
        let scan_listed = &mut self.scan_listed;
        // The trunk's leaf segments, found one at a time from the seek's key: a segment's
        // sources (a branch each), and where the next starts.
        let seg_from = &mut self.scan_from;
        let seg_end = &mut self.scan_end;
        seg_from.clear();
        seg_from.extend_from_slice(from);
        let mut sources: Vec<Source<'_>> = reuse(std::mem::take(&mut self.scan_sources));
        let passed = &mut self.scan_passed;
        let charges = &mut self.scan_charges;
        charges.clear();
        let mut trunk_done = false;
        let mut merge = BorrowedScanMerge::new(&mut self.scan_merge, &mut self.store);
        let before_end = |k: &[u8]| end.is_none_or(|e| k < e);
        let mut taken = 0usize;
        let more = loop {
            // The trunk's next key: from the segment open, or the next segment's first.
            while merge.entry().is_none() {
                if trunk_done || !before_end(seg_from) {
                    break;
                }
                let bounded = trunk.segment_at(seg_from, &mut sources, seg_end, passed)?;
                *scan_segments = scan_segments.saturating_add(1);
                *scan_listed =
                    scan_listed.saturating_add(u64::try_from(sources.len()).unwrap_or(u64::MAX));
                // Each segment ends past its start, so the walk moves a leaf a step and ends.
                if bounded && seg_end.as_slice() <= seg_from.as_slice() {
                    merge.close();
                    return Err(Error::Corruption {
                        what: "a trunk segment's bounds",
                        why: crate::error::Malformed::OutOfOrder,
                    });
                }
                let hi = match (bounded, end) {
                    (true, Some(e)) if e < seg_end.as_slice() => Some(e),
                    (true, _) => Some(seg_end.as_slice()),
                    (false, e) => e,
                };
                // Sources are timed only when the descent gave more than the one a consolidated
                // path keeps: what earns rent.
                let spare = crate::trunk::earns_rent(passed);
                merge
                    .open(&sources, seg_from, hi, end.is_some(), spare)
                    .await?;
                // Each pivot's rent: the measured time its sources took to open, all an index
                // pivot gave, all but the dearest of the deepest that gave any (research/50 §14).
                crate::trunk::rents(passed, merge.open_ns(), charges);
                if bounded {
                    std::mem::swap(seg_from, seg_end);
                } else {
                    trunk_done = true;
                }
            }
            // The smallest key any source holds next, copied so the sources can move.
            let tree = merge.entry().map(|(k, _, _)| k);
            let mem_a = active.key().filter(|k| before_end(k));
            let mem_p = packing
                .as_ref()
                .and_then(MemCursor::key)
                .filter(|k| before_end(k));
            let mem_f = frozen
                .iter()
                .filter_map(MemCursor::key)
                .filter(|k| before_end(k))
                .min();
            let Some(least) = [mem_a, mem_p, mem_f, tree].into_iter().flatten().min() else {
                break false;
            };
            key.clear();
            key.extend_from_slice(least);
            if taken == limit {
                next.extend_from_slice(key);
                break true;
            }
            // The newest source holding the key decides; every source holding it moves past it.
            let mut decided = false;
            if active.key() == Some(key.as_slice()) {
                decided = true;
                if active.op == Op::Put {
                    out.push(key, &active.value);
                    taken = taken.saturating_add(1);
                }
                active.advance(&self.mem)?;
            }
            if let (Some(c), Some(p)) = (packing.as_mut(), self.packing.as_ref())
                && c.key() == Some(key.as_slice())
            {
                if !decided {
                    decided = true;
                    if c.op == Op::Put {
                        out.push(key, &c.value);
                        taken = taken.saturating_add(1);
                    }
                }
                c.advance(&p.mem)?;
            }
            for (c, f) in frozen.iter_mut().zip(self.frozen.iter().rev()) {
                if c.key() != Some(key.as_slice()) {
                    continue;
                }
                if !decided {
                    decided = true;
                    if c.op == Op::Put {
                        out.push(key, &c.value);
                        taken = taken.saturating_add(1);
                    }
                }
                c.advance(&f.mem)?;
            }
            if let Some((k, op, v)) = merge.entry()
                && k == key.as_slice()
            {
                if !decided && op == Op::Put {
                    out.push(key, v);
                    taken = taken.saturating_add(1);
                }
                merge.next().await?;
            }
        };
        let (skipped, opened) = merge.counts();
        drop(merge);
        self.scan_sources = reuse(sources);
        self.scan_skipped = self.scan_skipped.saturating_add(skipped);
        self.scan_opened = self.scan_opened.saturating_add(opened);
        self.scan_active = active;
        if let Some(c) = packing {
            self.scan_packing = c;
        }
        self.scan_frozen = frozen;
        // What the walks merged from the runs stays merged for the next seek of that range.
        if !self.scan_charges.is_empty() {
            let (read_ns, write_ns) = self.store.page_costs();
            let pages = crate::trunk::PageCosts {
                read_ns,
                write_ns,
                extent_pages: u64::from(self.store.extent_pages()),
            };
            self.trunk.charge(&self.scan_charges, pages);
        }
        let (run_seeks, run_steps) = self.scan_active.walk.run_work();
        self.mem.adopt(&mut self.scan_active.walk);
        if let Some(p) = self.packing.as_mut() {
            p.mem.adopt(&mut self.scan_packing.walk);
        }
        if many > one {
            let seek_ns = if seek_timed { Some(seek_ns) } else { None };
            self.charge_runs(seek_ns, many, one, run_seeks, run_steps, step_extra);
        }
        Ok(more)
    }

    /// A put that took `bytes` of the memtable does its share of each debt (the module's
    /// pacing).
    /// A packing's grant: the memtable's bytes in extents, and one for the last partial one.
    fn packing_extents(&self) -> u64 {
        let run = self.store.run_bytes().max(1);
        let n = crate::util::div_ceil_usize(self.mem_limit, run)
            .unwrap_or(0)
            .saturating_add(1);
        u64::try_from(n).unwrap_or(u64::MAX)
    }

    /// A file kept as segments, cold (created, opened, no workers yet): a segment recovered past
    /// the admitted extents written whole again, and one segment's reserve admitted ahead, here
    /// and now. A segment is a packing's grant at first, the unit a fill grows by, and grows to
    /// the largest grant asked ([`Self::grow`]).
    fn grow_cold(&mut self) -> Result<(), Error> {
        let Some(seg) = self.store.segments() else {
            return Ok(());
        };
        self.segment_extents = self.packing_extents();
        self.store.set_growth_extents(self.segment_extents);
        if seg.pending.is_some() {
            self.store.grow_now(self.segment_extents)?;
        }
        if self.store.capacity() < self.segment_extents {
            self.store.grow_now(self.segment_extents)?;
        }
        Ok(())
    }

    /// Grows a file kept as segments ahead of its allocations (docs/research/48 §5): takes a
    /// growth back from its worker, waiting for it when `wait`, admits its segment and answers the
    /// asks for extents that waited for it; then, with fewer extents left than a segment and the
    /// lead, or than any grant waiting wants, books the next segment and hands it to a worker to
    /// add and write whole: a free one, or, when every seat is held, the worker whose ask for
    /// extents waits longest ([`Pool::send_growth`]). A segment is as large as the largest grant asked; the lead is the most
    /// the allocations took from the time a growth came due to its segment's admission, the wait
    /// for a free worker and any grant that waited included, so the next growth starts that far
    /// ahead. A larger segment would not help: it takes the longer to write. Without workers it
    /// grows in place, where the shard may wait. Returns whether it did anything.
    fn grow(&mut self, wait: bool) -> Result<bool, Error> {
        if self.store.segments().is_none() {
            return Ok(false);
        }
        if let Some(error) = &self.growth_failed {
            return Err(error.clone());
        }
        let mut did = false;
        if let Some((ticket, start, extents)) = self.growth {
            let pool = self.trunk.pool_mut().ok_or(Error::InvalidArgument {
                what: "a growth out with no workers",
            })?;
            if let Some(back) = pool.take(&mut self.store, Owner::Grow, wait)? {
                if back.ticket != ticket {
                    return Err(Error::InvalidArgument {
                        what: "a growth result for another growth",
                    });
                }
                // Its result is taken once: the failure stays, the growth no longer out.
                if let Some(error) = back
                    .physical_error
                    .or_else(|| back.result.as_ref().err().cloned())
                {
                    self.growth = None;
                    self.growth_failed = Some(error.clone());
                    return Err(error);
                }
                self.growth = None;
                self.store.growth_added();
                self.note_lead();
                self.store.admit(start, extents)?;
                did = true;
            }
        }
        let asked = self
            .trunk
            .take_capacity_wanted()
            .max(std::mem::take(&mut self.packing_wanted));
        let wanted = asked.max(self.trunk.pool_mut().map_or(0, |p| p.needs_wanted()));
        if let Some(pool) = self.trunk.pool_mut() {
            pool.answer_needs(&mut self.store)?;
        }
        if wanted > self.store.capacity() {
            self.growth_waited = self.growth_waited.max(wanted);
        }
        // What waits for room now: the asks declared since the last look, and the workers' asks
        // the admitted room could not answer. `growth_waited` keeps the most that waited since the
        // last booking, for the next segment's size and lead.
        let short = asked.max(self.trunk.pool_mut().map_or(0, |p| p.needs_wanted()))
            > self.store.capacity();
        if self.growth.is_some() || (!self.growth_due() && !short) {
            return Ok(did);
        }
        // Due ahead of need, nothing waiting for room, a growth leaves the last free seat to a
        // packing held for one: the packing fits the room admitted, the writer waits on it, and
        // the idle step hands it off next; the growth is booked at a later look.
        if !short
            && self.packing.as_ref().is_some_and(|p| p.sort.is_some())
            && self.trunk.pool_mut().is_some_and(|pool| pool.idle() <= 1)
        {
            return Ok(did);
        }
        // Due from now, if it was not already: the lead counts from the first look that found it.
        self.growth_due_at.get_or_insert(self.store.capacity());
        let waited = std::mem::take(&mut self.growth_waited);
        if waited > self.segment_extents {
            self.segment_extents = waited;
            self.store.set_growth_extents(self.segment_extents);
        }
        let Some(p) = self.store.begin_growth(self.segment_extents)? else {
            return Ok(did);
        };
        // Where the shard may wait it grows here, so no growth is out on a worker while its own
        // allocations need one ([`Store::grows_in_place`]); a runtime's shard hands it to one.
        if self.store.grows_in_place() {
            return self.grow_in_place_booked(p);
        }
        let Some(pool) = self.trunk.pool_mut() else {
            self.store.growth_abandoned();
            return Ok(did);
        };
        let job = Box::new(Job {
            work: Work::Grow(Growth {
                start: p.start,
                extents: p.extents,
                add: !p.added,
            }),
            grant: Vec::new(),
            file_end: self.store.end(),
            generation: self.store.generation(),
            keep: None,
        });
        let sent = pool.send_growth(&mut self.store, job);
        match sent {
            Ok(Ok(ticket)) => {
                self.growth = Some((ticket, p.start, p.extents));
                Ok(true)
            }
            Ok(Err(_)) => {
                pool.want_message();
                if self.store.grows_in_place() {
                    // Every worker is occupied and the shard may wait: grown here.
                    return self.grow_in_place_booked(p);
                }
                // The next look books it again.
                self.store.growth_abandoned();
                Ok(did)
            }
            Err((error, _)) => {
                self.store.growth_abandoned();
                Err(error)
            }
        }
    }

    fn grow_in_place_booked(&mut self, p: crate::store::Pending) -> Result<bool, Error> {
        let grown = self
            .store
            .grow_segment(p.start, p.extents, !p.added)
            .and_then(|()| {
                self.store.growth_added();
                self.note_lead();
                self.store.admit(p.start, p.extents)
            });
        if let Err(error) = grown {
            self.store.growth_abandoned();
            return Err(error);
        }
        Ok(true)
    }

    /// Room found short at a runtime task's idle step: a packing's hand-off, a ready job's grant
    /// or a worker's ask wanted more extents than the file has admitted. The growth that brings
    /// them is booked now, where none is out and a worker is free ([`Self::grow`], which waits
    /// for a worker to free where none is), so it runs from the moment the room was wanted. A
    /// growth that landed meanwhile is progress, and the task passes again, its waiters taking
    /// the room; otherwise, while a growth is out, the task waits for a worker's message, that
    /// growth's result among them, rather than trying again at every pass. Called once the room's
    /// owners are held where a failure leaves them (`self.packing`, the trunk's tasks), from the
    /// step whose failure the range keeps as its fault.
    fn wait_for_room(&mut self) -> Result<(), Error> {
        let out = self.growth.map(|(ticket, ..)| ticket);
        self.grow(false)?;
        let landed = out.is_some() && self.growth.map(|(ticket, ..)| ticket) != out;
        if landed {
            // Its room may meet a wait declared before it, whichever message that wait named:
            // the task passes again, each waiter declaring afresh what it still waits for.
            self.room_came = true;
            self.trunk.clear_io_wait();
        } else if self.growth.is_some()
            && let Some(pool) = self.trunk.pool_mut()
        {
            pool.want_message();
        }
        Ok(())
    }

    /// Grows a file kept as segments until `extents` can be handed out, waiting for each growth:
    /// for the shard's own allocations where it may wait.
    fn grow_for(&mut self, extents: u64) -> Result<(), Error> {
        if self.store.segments().is_none() {
            return Ok(());
        }
        while self.store.capacity() < extents {
            self.packing_wanted = self.packing_wanted.max(extents);
            if !self.grow(true)? && self.growth.is_none() {
                return Err(Error::LimitExceeded {
                    what: "extents a store's file could be grown by",
                    limit: extents,
                });
            }
        }
        Ok(())
    }

    fn pace(&mut self, bytes: usize, paced: bool) -> Result<(), Error> {
        self.ops = self.ops.wrapping_add(1);
        if !paced {
            self.grow(false)?;
        }
        let room = self.mem.room();
        // A memtable a worker will sort orders itself only for scans (research/40 §4); one the
        // shard packs sorts its own entries as it fills, in chunks of at most `order_bound`
        // entries paid by the puts that write them, so its packing owes the walk alone, and a
        // scan after any burst of puts sorts at most two chunks (HashMem::order_put).
        if self.order_paced || !self.mem.mirrored() {
            let t = self.timed.then(std::time::Instant::now);
            let moved = self.mem.order_put(1, self.order_bound, room);
            let ns = ns_since(t);
            let f = &mut self.flush_stats;
            f.order_ns = f.order_ns.saturating_add(ns);
            f.order_moves = f
                .order_moves
                .saturating_add(u64::try_from(moved).unwrap_or(u64::MAX));
        }
        if paced {
            // A range's task pays its turn's puts' shares at the turn, with the workers' results
            // ([`Self::take_results`]): one pass of the trunk's maintenance a turn, not a put
            // (research/52).
            self.turn_bytes = self.turn_bytes.saturating_add(bytes);
            return Ok(());
        }
        self.pay_shares(bytes, room, false)
    }

    /// Pays `bytes` of puts' shares of the work owed, `room` left in the memtable after them: the
    /// packing memtable's (or the workers' branches taken), the cache's forgetting and the
    /// trunk's maintenance, each a share of its debt by `bytes` over the room it is paced over.
    fn pay_shares(&mut self, bytes: usize, room: usize, paced: bool) -> Result<(), Error> {
        let left = self.pack_left();
        if left > 0 {
            // The memtable rotates when a put no longer fits, before its room reaches nothing:
            // packing is paced over the room as many bytes again leave, so it ends first.
            let room = room.saturating_sub(bytes);
            let w = share(left, bytes, room, &mut self.pack_carry);
            self.flush_stats.pack_share_most = self.flush_stats.pack_share_most.max(w);
            // Refused for want of extents, a put that may wait pays the trunk's maintenance
            // first and packs again ([`Self::making_room`]), as a flush does: a compaction paused
            // holding extents is finished or given up, never kept while every put is refused
            // (A-946). A range's paced turn spends no budget on the trunk here: its own step
            // does.
            let budget = if paced { 0 } else { u64::MAX };
            self.making_room(budget, |db| db.pack_some(w, false))?;
        } else if !self.frozen.is_empty() {
            self.take_packs(false)?;
        }
        let waiting = self.trunk.fanout().saturating_sub(self.trunk.pending());
        let trunk_room = room.saturating_add(waiting.saturating_mul(self.mem_limit));
        // The cache's freed pages, forgotten over the same room as the trunk's work that freed
        // them.
        let forget = self.store.forget_debt();
        if forget > 0 {
            let w = share(forget, bytes, trunk_room, &mut self.forget_carry);
            if w > 0 {
                let t = self.timed.then(std::time::Instant::now);
                self.store.forget_some(w);
                let ns = ns_since(t);
                self.flush_stats.forget_ns = self.flush_stats.forget_ns.saturating_add(ns);
            }
        }
        let debt = self.trunk.debt();
        if debt > 0 {
            let room = trunk_room;
            let w = share(debt, bytes, room, &mut self.trunk_carry);
            self.flush_stats.trunk_share_most = self.flush_stats.trunk_share_most.max(w);
            if w > 0 {
                let t = self.timed.then(std::time::Instant::now);
                // A compaction may stop for an input read still in flight while a rotation can
                // still pass without a stall: the work it leaves is paid by the puts of the
                // memtables still to fill. Once the next rotation would stall (a packed
                // memtable for every slot the trunk has), nothing is left to absorb it, and
                // each put waits for its reads and pays its share, so a device that cannot
                // keep up slows puts in step rather than leave the whole debt to one rotation.
                let last = self.trunk.pending().saturating_add(1) >= self.trunk.fanout();
                if last && !paced {
                    self.trunk.step(&mut self.store, w)?;
                    self.flush_stats.waited_steps = self.flush_stats.waited_steps.saturating_add(1);
                } else {
                    self.trunk.step_paced(&mut self.store, w)?;
                }
                self.note_trunk(ns_since(t));
            }
        } else if self.trunk.maintaining() && self.trunk.has_pool() {
            // Maintenance's compactions are out on the workers: a step takes whatever results
            // have come and hands out what they let go, waiting for none.
            if paced {
                self.trunk.step_paced(&mut self.store, 1)?;
            } else {
                self.trunk.step(&mut self.store, 1)?;
            }
        }
        // A trunk step may have kept a compaction's pages in the cache: the kept memtables give
        // way at once. The index out on a worker is taken back at the next rotation, get or idle
        // step, not polled for by every put.
        if self.kept_crowded() {
            self.fit_kept(false);
        }
        Ok(())
    }

    /// The index over kept memtables, tended between operations: taken back if its worker is
    /// done, sent out if it lacks a list and a worker is free; a flag's look when neither.
    fn tend_kept(&mut self) -> Result<(), Error> {
        if self.kept_out {
            self.take_kept()?;
            // The index home may hold more than it did when it went: the kept memtables look
            // again at once.
            if self.kept_crowded() {
                self.fit_kept(false);
            }
        } else if !self.kept_lists.is_empty() {
            self.extend_kept()?;
        }
        Ok(())
    }

    /// Packs `w` keys' worth of the packing memtable: one waiting for a worker is handed to the
    /// first free; one the shard packs pays its order, then entries, then its filter pages at
    /// their worth in keys, its branch going to the trunk once whole. Workers' branches back are
    /// taken.
    fn pack_some(&mut self, w: u64, wait: bool) -> Result<(), Error> {
        if self.packing.as_ref().is_some_and(|p| p.sort.is_some()) {
            self.hand_off_sorted()?;
        }
        if w == 0 || self.packing.as_ref().is_none_or(|p| p.sort.is_some()) {
            // No share this put, or nothing the shard packs: a worker's branch is taken if it
            // is back, waited for when `wait`.
            return self.take_packs(wait);
        }
        let t = self.timed.then(std::time::Instant::now);
        let w = self.pay_packing_order(w);
        if w == 0 {
            return Ok(());
        }
        self.packing_builder_made()?;
        let whole = match self.pack_entries(w) {
            Ok(whole) => whole,
            Err(error) => {
                self.abort_packing()?;
                return Err(error);
            }
        };
        self.note_pack(ns_since(t));
        if whole {
            self.finish_packing()?;
        }
        Ok(())
    }

    /// Pays up to `w` keys' worth of the packing memtable's order work (its sort and merges),
    /// opening its walk once none is owed: the worth left for its entries.
    fn pay_packing_order(&mut self, w: u64) -> u64 {
        let Some(p) = self.packing.as_mut() else {
            return 0;
        };
        let mut w = w;
        if p.mem.debt() > 0 {
            let paid = p.mem.pay(usize::try_from(w).unwrap_or(usize::MAX));
            w = w.saturating_sub(u64::try_from(paid).unwrap_or(u64::MAX));
        }
        if p.mem.debt() == 0 && p.walk.is_none() {
            p.walk = Some(p.mem.walk_start());
        }
        w
    }

    /// `w` keys' worth of the packing memtable's entries walked into its builder, then its
    /// filter's pages at their worth in keys once every entry is in: whether its branch is whole.
    fn pack_entries(&mut self, w: u64) -> Result<bool, Error> {
        let Some(Packing {
            mem,
            walk: Some(walk),
            builder: Some(builder),
            packed,
            ..
        }) = self.packing.as_mut()
        else {
            return Ok(false);
        };
        let store = &mut self.store;
        let entries = u64::try_from(mem.len().saturating_sub(*packed)).unwrap_or(u64::MAX);
        let walked = w.min(entries);
        if walked > 0 {
            let limit = usize::try_from(walked).unwrap_or(usize::MAX);
            let visited = mem.walk_some_hashed(walk, limit, |k, op, v, h| {
                builder.add_hashed(store, k, op, v, h)
            })?;
            *packed = packed.saturating_add(visited);
        }
        let over = w.saturating_sub(walked);
        if *packed < mem.len() || over == 0 {
            return Ok(false);
        }
        builder.seal(store)?;
        let pages = over.checked_div(builder.page_keys()).unwrap_or(1).max(1);
        builder.write_filter(store, pages)
    }

    /// The packing memtable's builder, made once the shard packs it: when its worker's copy is
    /// given up (the memtable closed, its order then the shard's to pay, and a file kept as
    /// segments grown first for its bytes, waited for as the shard's own allocations may), or
    /// again after a refusal gave the last one back ([`Self::abort_packing`]). The growth is asked
    /// whenever a builder is to be made, so a growth refused is asked again by the next call
    /// (A-946 R22).
    fn packing_builder_made(&mut self) -> Result<(), Error> {
        let Some(p) = self.packing.as_mut() else {
            return Ok(());
        };
        if let Some(pack) = p.sort.take() {
            p.mem.close();
            self.keep_sort_pack(pack);
        }
        let Some(p) = self.packing.as_ref().filter(|p| p.builder.is_none()) else {
            return Ok(());
        };
        // The memtable's bytes in extents, and one for the last partial one.
        let run = self.store.run_bytes().max(1);
        let extents = crate::util::div_ceil_usize(p.mem.bytes(), run)
            .unwrap_or(0)
            .saturating_add(1);
        self.grow_for(u64::try_from(extents).unwrap_or(u64::MAX))?;
        let Some(p) = self.packing.as_mut() else {
            return Ok(());
        };
        p.builder = Some(packing_builder(&mut self.store, &p.mem)?);
        Ok(())
    }

    /// Gives the packing memtable's branch up after a refusal mid-pack: its builder's extents
    /// released and its walk to begin again, the memtable kept as the packing one, read as
    /// before, for the next share or finish to pack from its first entry with a new builder.
    fn abort_packing(&mut self) -> Result<(), Error> {
        let Some(p) = self.packing.as_mut() else {
            return Ok(());
        };
        p.walk = None;
        p.packed = 0;
        match p.builder.take() {
            Some(builder) => builder.abort(&mut self.store),
            None => Ok(()),
        }
    }

    /// The packing memtable waiting for a worker goes to one free now, frozen and read until its
    /// branch is back: whether one took it. Refused, it stays the packing memtable, closed for
    /// the shard to pack, as one no worker took.
    fn hand_off_sorted(&mut self) -> Result<bool, Error> {
        let Some(mut p) = self.packing.take() else {
            return Ok(false);
        };
        let Some(pack) = p.sort.take() else {
            self.packing = Some(p);
            return Ok(false);
        };
        match self.sort_off(p.mem, pack, p.since) {
            Ok(None) => Ok(true),
            Ok(Some((mem, pack))) => {
                p.mem = mem;
                p.sort = Some(pack);
                self.packing = Some(p);
                Ok(false)
            }
            Err((error, mut mem)) => {
                mem.close();
                p.mem = mem;
                self.packing = Some(p);
                Err(error)
            }
        }
    }

    /// The packing still to do: the packing memtable's ([`Packing::left`]).
    fn pack_left(&self) -> u64 {
        self.packing.as_ref().map_or(0, Packing::left)
    }

    /// Takes the packing workers' branches that are back, waiting for one when `wait` and a
    /// memtable is frozen: each goes to its memtable, and those whose older memtables' are all
    /// in go to the trunk as pending, oldest first ([`Self::retire`]).
    ///
    /// One that may wait first takes the results already back, then packs the oldest frozen
    /// memtable here when its job was refused ([`Self::pack_refused_front`]), and waits only
    /// while a job is out: a refused job's memtable has none to wait for, so a wait on it never
    /// ended.
    fn take_packs(&mut self, wait: bool) -> Result<(), Error> {
        let taken = (|| {
            if wait {
                self.take_backs(false)?;
                self.pack_refused_front(true)?;
            }
            self.take_backs(wait)
        })();
        if wait && taken.is_err() {
            self.abandon_frozen();
        }
        taken
    }

    /// The loop of [`Self::take_packs`]: the results back are given to their memtables and the
    /// ready ones retired, waiting for one when `wait` and a job is out.
    fn take_backs(&mut self, wait: bool) -> Result<(), Error> {
        let mut wait = wait;
        loop {
            // Results already in are retired whether or not another comes.
            self.retire_ready()?;
            let out = self.frozen.iter().any(Frozen::out);
            let Some(pool) = self.trunk.pool_mut() else {
                return Ok(());
            };
            let Some(back) = pool.take(&mut self.store, Owner::Pack, wait && out)? else {
                if pool.out_for(Owner::Pack) && out {
                    pool.want_message();
                }
                return Ok(());
            };
            wait = false;
            self.give_back(back)?;
        }
    }

    /// A packing worker's result, given to the frozen memtable whose job it is.
    fn give_back(&mut self, back: Back) -> Result<(), Error> {
        let Some(f) = self
            .frozen
            .iter_mut()
            .find(|f| f.ticket == Some(back.ticket))
        else {
            return Err(Error::InvalidArgument {
                what: "a packed branch for no frozen memtable",
            });
        };
        f.back = Some(back);
        Ok(())
    }

    /// Retires the frozen memtables at the front that are ready, oldest first, once every job
    /// back failed, wherever it is in the queue, is failed in its place
    /// ([`Self::fail_failed_frozen`]) and every job refused for want of extents is put back for
    /// the shard to pack ([`Self::requeue_where`]): its extents are free for the oldest's packing
    /// at once. A failure found is the answer even while an older memtable waits to be packed.
    fn retire_ready(&mut self) -> Result<(), Error> {
        let failed = self.fail_failed_frozen();
        self.requeue_where(refused_for_extents)?;
        let retired = self.retire_front();
        if failed.is_err() || retired.is_err() {
            // Nothing retires past a failure: each job behind it, back with nothing lost, gives
            // its extents back now, its memtable read as before.
            self.requeue_where(packs_again)?;
        }
        retired.and(failed)
    }

    /// Retires the ready frozen memtables at the front, oldest first, up to the first not ready
    /// or failed ([`Self::retire`]).
    fn retire_front(&mut self) -> Result<(), Error> {
        while self.frozen.front().is_some_and(Frozen::ready) {
            if let Some(f) = self.frozen.pop_front() {
                self.retire(f)?;
            }
        }
        Ok(())
    }

    /// Fails in its place every frozen memtable whose packing job came back lost on the device
    /// or refused for other than want of extents ([`packs_again`]), wherever it is in the queue
    /// ([`Self::fail_frozen`]). An older memtable put back for the shard to pack retires nothing
    /// past it, so it would otherwise hide the younger failure, the extents that job held and
    /// the latch that refuses later writes (A-946 R26 b2). The first failure found, if any.
    fn fail_failed_frozen(&mut self) -> Result<(), Error> {
        let mut frozen = std::mem::take(&mut self.frozen);
        let mut first = None;
        for f in &mut frozen {
            if let Some(error) = f.error.as_ref() {
                first.get_or_insert_with(|| error.clone());
                continue;
            }
            let failed = f
                .back
                .as_ref()
                .filter(|back| !packs_again(back))
                .and_then(back_failure);
            if let Some(error) = failed {
                first.get_or_insert_with(|| error.clone());
                self.fail_frozen(f, error);
            }
        }
        self.frozen = frozen;
        first.map_or(Ok(()), Err)
    }

    /// Waits for every remaining in-flight packing job and gives back every frozen memtable's
    /// extents after a blocking drain or pack failed: each failed job is failed in place and
    /// each job back with nothing lost is put back readable with its grant and top-ups released
    /// (A-946 R26 b2).
    fn abandon_frozen(&mut self) {
        while self.frozen.iter().any(Frozen::out) {
            let Some(pool) = self.trunk.pool_mut() else {
                break;
            };
            match pool.take(&mut self.store, Owner::Pack, true) {
                Ok(Some(back)) => {
                    if let Err(error) = self.give_back(back) {
                        self.terminal_error.get_or_insert(error);
                        break;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    self.terminal_error.get_or_insert(error);
                    break;
                }
            }
        }
        if let Err(error) = self.fail_failed_frozen() {
            self.terminal_error.get_or_insert(error);
        }
        if let Err(error) = self.requeue_where(packs_again) {
            self.terminal_error.get_or_insert(error);
        }
    }

    /// Fails a frozen memtable in its place on `error`, its packing worker's failure: the cache
    /// room its packing kept and its sorted buffers given back, its grant and the extents topped
    /// up to it released, and the failure latched on it and on the shard, the first failure
    /// first. A release refused is latched after it, its extent left named where it was and not
    /// released again. The memtable stays readable and retires nothing ([`Self::retire`]).
    fn fail_frozen(&mut self, f: &mut Frozen, error: Error) {
        if let Some(back) = f.back.as_mut() {
            if let Some(kept) = back.kept.take() {
                self.store.unlend_pages(*kept);
            }
            if let Some(pack) = back.sorted.take() {
                f.sorting = 0;
                self.keep_sort_pack(pack);
            }
        }
        let terminal = &mut self.terminal_error;
        terminal.get_or_insert_with(|| error.clone());
        let store = &mut self.store;
        let mut release = |extent: &u64| match store.release(*extent) {
            Ok(()) => false,
            Err(cleanup) => {
                terminal.get_or_insert(cleanup);
                true
            }
        };
        f.grant.retain(&mut release);
        if let Some(back) = f.back.as_mut() {
            back.topped.retain(&mut release);
        }
        f.error.get_or_insert(error);
    }

    /// A frozen memtable's branch goes to the trunk as pending, the memtable is kept cleared for
    /// a later fill, and the packing's latency is measured ([`Self::frozen_most`]).
    ///
    /// A worker failure is reported after its physical drain; the memtable remains readable.
    /// No shard-owned Builder repeats the failed job, and nothing younger retires past it.
    /// A job refused for want of extents is no failure, and never retires: [`Self::retire_ready`]
    /// put it back for the shard to pack first.
    fn retire(&mut self, mut f: Frozen) -> Result<(), Error> {
        if f.error.is_none()
            && let Some(error) = f.back.as_ref().and_then(back_failure)
        {
            self.fail_frozen(&mut f, error);
        }
        let mut keys = None;
        let mut cuts = Vec::new();
        // The cache's room the packing kept its pages in: the trunk's to adopt with its branches,
        // given back on any failure.
        let kept = f.back.as_mut().and_then(|b| b.kept.take());
        let retired = (|| {
            if let Some(error) = f.error.clone() {
                return Err(error);
            }
            let back = f.back.as_mut().ok_or(Error::InvalidArgument {
                what: "a frozen input with no worker result",
            })?;
            if let Some(mut pack) = back.sorted.take() {
                f.sorting = 0;
                keys = Some(std::mem::take(&mut pack.keys));
                cuts = std::mem::take(&mut pack.cuts);
                self.keep_sort_pack(pack);
            }
            let out = back.result.as_mut().map_err(|error| error.clone())?;
            let mut cleanup_error = None;
            // Mark each unused extent only after its individual return succeeds, so a
            // partial allocator refusal cannot make an owned extent disappear.
            out.unused.retain(
                |extent| match self.store.grant_back(std::slice::from_ref(extent)) {
                    Ok(()) => {
                        f.grant.retain(|held| held != extent);
                        back.topped.retain(|held| held != extent);
                        false
                    }
                    Err(error) => {
                        cleanup_error.get_or_insert(error);
                        true
                    }
                },
            );
            if let Some(error) = cleanup_error {
                return Err(error);
            }
            // A branch for each root pivot the memtable held keys of, each named by the pivot key
            // it begins at; one over every key when the packing had no cuts.
            if out.parts.is_empty() || (cuts.is_empty() && out.parts.len() != 1) {
                return Err(Error::InvalidArgument {
                    what: "a packing worker's result of other than its parts",
                });
            }
            let parts = std::mem::take(&mut out.parts);
            self.store.extend_end(out.end);
            Ok(parts)
        })();
        let parts = match retired {
            Ok(parts) => parts,
            Err(error) => {
                if let Some(kept) = kept {
                    self.store.unlend_pages(*kept);
                }
                f.error.get_or_insert_with(|| error.clone());
                self.terminal_error.get_or_insert_with(|| error.clone());
                self.frozen.push_front(f);
                return Err(error);
            }
        };
        let Frozen { mem, since, .. } = f;
        if cuts.is_empty() {
            if let Some(kept) = kept {
                self.store.unlend_pages(*kept);
            }
            for (_, branch) in parts {
                self.trunk.add(branch);
            }
        } else {
            let mut placed = Vec::with_capacity(parts.len());
            for (key, branch) in parts {
                let Ok(j) = cuts.binary_search(&key) else {
                    if let Some(kept) = kept {
                        self.store.unlend_pages(*kept);
                    }
                    return Err(Error::InvalidArgument {
                        what: "a packed part named by no pivot key it was cut at",
                    });
                };
                placed.push((j, branch));
            }
            self.trunk.add_parts(cuts, placed, kept);
        }
        self.pack_ns = u64::try_from(
            std::time::Instant::now()
                .saturating_duration_since(since)
                .as_nanos(),
        )
        .unwrap_or(u64::MAX);
        self.flush_stats.fed = self.flush_stats.fed.saturating_add(1);
        let t = self.timed.then(std::time::Instant::now);
        self.keep(mem, keys)?;
        let ns = ns_since(t);
        self.flush_stats.retire_ns = self.flush_stats.retire_ns.saturating_add(ns);
        self.flush_stats.flushes = self.flush_stats.flushes.saturating_add(1);
        Ok(())
    }

    /// Puts back, for the shard to pack, every frozen memtable whose job is back with a result
    /// `back_is` accepts and no failure of its own ([`Self::requeue`]): how many.
    fn requeue_where(&mut self, back_is: fn(&Back) -> bool) -> Result<usize, Error> {
        let mut frozen = std::mem::take(&mut self.frozen);
        let mut requeued = 0usize;
        let mut released = Ok(());
        for f in &mut frozen {
            if f.error.is_none() && f.back.as_ref().is_some_and(back_is) {
                released = self.requeue(f);
                if released.is_err() {
                    break;
                }
                requeued = requeued.saturating_add(1);
            }
        }
        self.frozen = frozen;
        released.map(|()| requeued)
    }

    /// A frozen memtable whose packing worker's job is back with nothing lost on the device,
    /// refused for want of extents or packed, put back in its place for the shard to pack
    /// ([`Self::pack_refused_front`]): its grant and the extents topped up to it released, a
    /// packed branch's among them, its packing's buffers kept among the spares, and it closed,
    /// read as before, with no job out. No failure is latched: later writes, a one-key delete
    /// among them, are admitted while the trunk can free extents (A-946). A release refused is
    /// the shard's failure, latched as a worker's is, the memtable keeping its result.
    fn requeue(&mut self, f: &mut Frozen) -> Result<(), Error> {
        let Some(mut back) = f.back.take() else {
            return Err(Error::InvalidArgument {
                what: "a refused packing with no worker result",
            });
        };
        if let Some(kept) = back.kept.take() {
            self.store.unlend_pages(*kept);
        }
        if let Some(pack) = back.sorted.take() {
            self.keep_sort_pack(pack);
        }
        if let Ok(out) = &back.result {
            self.store.extend_end(out.end);
        }
        let mut cleanup = None;
        let store = &mut self.store;
        let mut release = |extent: &u64| match store.release(*extent) {
            Ok(()) => false,
            Err(error) => {
                cleanup.get_or_insert(error);
                true
            }
        };
        f.grant.retain(&mut release);
        back.topped.retain(&mut release);
        if let Some(error) = cleanup {
            self.terminal_error.get_or_insert_with(|| error.clone());
            f.error = Some(error.clone());
            f.back = Some(back);
            return Err(error);
        }
        f.ticket = None;
        f.sorting = 0;
        f.mem.close();
        Ok(())
    }

    /// Packs the oldest frozen memtable here when its job was refused ([`Self::requeue`]). Refused
    /// for want of extents while younger memtables hold some, each younger job is taken back,
    /// waited for when `wait`, and put back for the shard to pack after it, a packed branch given
    /// up, and the packing memtable's builder given back; the oldest is then packed again with
    /// what they held ([`Self::requeue_younger`]), so no younger memtable keeps extents the oldest
    /// needs while it waits (A-946).
    fn pack_refused_front(&mut self, wait: bool) -> Result<(), Error> {
        match self.pack_front_here() {
            Err(error) if error.wants_extents() && self.requeue_younger(wait)? => {
                self.pack_front_here()
            }
            packed => packed,
        }
    }

    /// The younger memtables' hold on extents given up for the oldest's packing
    /// ([`Self::pack_refused_front`]): the packing memtable's builder given back, every frozen
    /// job out taken back when `wait`, and each back put back for the shard to pack. Whether
    /// anything was given up. A job back failed is failed in its place
    /// ([`Self::fail_failed_frozen`]) and answered once every other is put back, so the oldest's
    /// refusal hides no younger failure and no job back keeps its extents past it.
    fn requeue_younger(&mut self, wait: bool) -> Result<bool, Error> {
        let built = self.packing.as_ref().is_some_and(|p| p.builder.is_some());
        self.abort_packing()?;
        while wait && self.frozen.iter().any(Frozen::out) {
            let Some(pool) = self.trunk.pool_mut() else {
                break;
            };
            let Some(back) = pool.take(&mut self.store, Owner::Pack, true)? else {
                break;
            };
            self.give_back(back)?;
        }
        let failed = self.fail_failed_frozen();
        let requeued = self.requeue_where(packs_again)?;
        failed.map(|()| built || requeued > 0)
    }

    /// Packs the oldest frozen memtable here when no job is out for it: built as the packing
    /// memtable is, in its slot ([`Self::packing_builder_made`], [`Self::packed_branch`]), its
    /// branch added to the trunk before any younger memtable's, and the memtable kept for gets.
    /// Refused, every extent its branch took is given back and it stays the oldest frozen
    /// memtable, read as before. The packing memtable, younger, is back in its slot either way.
    fn pack_front_here(&mut self) -> Result<(), Error> {
        if !self
            .frozen
            .front()
            .is_some_and(|f| f.ticket.is_none() && !f.ready())
        {
            return Ok(());
        }
        let Some(Frozen { mem, since, .. }) = self.frozen.pop_front() else {
            return Ok(());
        };
        let younger = self.packing.replace(Packing {
            mem,
            sort: None,
            walk: None,
            builder: None,
            packed: 0,
            since,
        });
        let built = self.packing_builder_made().and_then(|()| {
            if let Some(p) = self.packing.as_mut() {
                p.mem.pay(usize::MAX);
                p.walk.get_or_insert_with(|| p.mem.walk_start());
            }
            self.packed_branch()
        });
        let Some(Packing { mem, .. }) = std::mem::replace(&mut self.packing, younger) else {
            return Err(Error::InvalidArgument {
                what: "a refused packing lost from its slot",
            });
        };
        match built {
            Ok(branch) => {
                self.trunk.add(branch);
                self.keep(mem, None)?;
                self.flush_stats.flushes = self.flush_stats.flushes.saturating_add(1);
                Ok(())
            }
            Err(error) => {
                self.frozen.push_front(Frozen {
                    mem,
                    ticket: None,
                    grant: Vec::new(),
                    back: None,
                    since,
                    error: None,
                    sorting: 0,
                });
                Err(error)
            }
        }
    }

    /// A packed memtable, its branch in the trunk, with its key list when a worker packed it:
    /// kept readable for gets, newest last, the oldest given back while they hold more than
    /// [`Self::fit_kept`] allows, and its keys sent to the indexes over kept memtables. It is read
    /// through its index alone, so its entry buffers go to the next memtable a fill starts new.
    /// Without a memory budget, or without workers to build the indexes, none is kept, and none
    /// older stays: a get's probes would grow with the memtables kept (research/51 §7).
    fn keep(&mut self, mut mem: HashMem, keys: Option<crate::kept::KeyList>) -> Result<(), Error> {
        if self.memory.is_none() || !self.trunk.has_pool() {
            // A packed memtable not kept: the trunk holds records no kept one does.
            self.kept_whole = false;
            self.give_back_kept();
            if let Some(list) = keys {
                self.free_list(list);
            }
            self.recycle(mem);
            return Ok(());
        }
        let list = match keys {
            Some(list) => list,
            None => {
                // Packed on the shard: its list made here, from its index.
                let mut list = self.kept_free.pop().unwrap_or_default();
                if mem.key_list(&mut list).is_err() {
                    // An entry it cannot read is not kept: nor is any older.
                    self.kept_whole = false;
                    self.give_back_kept();
                    self.free_list(list);
                    self.recycle(mem);
                    return Ok(());
                }
                list
            }
        };
        self.kept_shed = Some(mem.shed());
        let number = self.kept_next;
        self.kept_next = number.wrapping_add(1);
        self.kept_bytes = self
            .kept_bytes
            .saturating_add(mem.memory())
            .saturating_add(list.bytes());
        let keys = u64::try_from(list.len()).unwrap_or(u64::MAX);
        self.kept.push_back(KeptMem { mem, number, keys });
        self.kept_lists.push_back((number, list));
        self.fit_kept(true);
        // The index out on a worker comes back here, a rotation's look, before the next goes.
        self.tend_kept()
    }

    /// Gives every kept memtable back, and the indexes over them: the trunk then holds records
    /// none does, if one was given back.
    fn give_back_kept(&mut self) {
        while let Some(k) = self.kept.pop_front() {
            self.kept_gone = self.kept_gone.saturating_add(k.keys);
            self.kept_whole = false;
            self.recycle(k.mem);
        }
        self.kept_bytes = 0;
        while let Some((_, list)) = self.kept_lists.pop_front() {
            self.free_list(list);
        }
        self.kept_index = None;
        self.kept_spare = None;
    }

    /// A key list no index needs: kept for the next packing's or list's, at most one a worker
    /// and the shard's own.
    fn free_list(&mut self, mut list: crate::kept::KeyList) {
        let most = self
            .trunk
            .pool_workers()
            .map_or(0, |(held, _)| held)
            .saturating_add(1);
        if self.kept_free.len() < most && list.bytes() > 0 {
            list.clear();
            self.kept_free.push(list);
        }
    }

    /// Sends the index that is home out to a free worker to take the key lists it lacks, oldest
    /// first: the spare, or a new one while there are fewer than two. One is out at a time.
    fn extend_kept(&mut self) -> Result<(), Error> {
        if self.kept_out || self.kept_lists.is_empty() || self.kept.is_empty() {
            return Ok(());
        }
        let newest = self.kept_lists.back().map(|(n, _)| *n);
        let lacks = |i: &crate::kept::KeptIndex| {
            newest.is_some_and(|n| i.covers().is_none_or(|c| crate::kept::older(c, n)))
        };
        // The spare when it lacks a list; with fewer than two indexes, a new one, which takes
        // every list home (none is freed before both indexes have it).
        let index = match self.kept_spare.take() {
            Some(spare) if lacks(&spare) => spare,
            Some(spare) => {
                self.kept_spare = Some(spare);
                return Ok(());
            }
            None => crate::kept::KeptIndex::new(),
        };
        // Within the pool's bound, as a packing is: the index is owed maintenance a get waits
        // on, not work the measured need for compactions sizes.
        let admitted = match self.trunk.pool_mut() {
            Some(pool) => pool.can_take(&mut self.store, true),
            None => Ok(false),
        };
        let Some(pool) = self
            .trunk
            .pool_mut()
            .filter(|_| matches!(admitted, Ok(true)))
        else {
            self.kept_spare = Some(index);
            return admitted.map(|_| ());
        };
        let oldest = self.kept.front().map_or(self.kept_next, |k| k.number);
        // Swept when the entries given back since its last sweep are more than half it holds.
        let stale = self.kept_gone.saturating_sub(index.swept_at());
        let sweep = stale.saturating_mul(2) > u64::try_from(index.len()).unwrap_or(u64::MAX);
        let bytes = index.bytes();
        let mut job = Box::new(crate::trunk::pool::IndexJob {
            index,
            lists: self.kept_lists.drain(..).collect(),
            oldest,
            sweep,
        });
        if sweep {
            job.index.set_swept_at(self.kept_gone);
        }
        let lists_bytes = job
            .lists
            .iter()
            .map(|(_, l)| l.bytes())
            .fold(0, usize::saturating_add);
        let job = Box::new(Job {
            work: Work::Index(job),
            grant: Vec::new(),
            file_end: self.store.end(),
            generation: self.store.generation(),
            keep: None,
        });
        match pool.send(job, Owner::Index, true) {
            Ok(Ok(_)) => {
                self.kept_out = true;
                self.kept_out_bytes = bytes.saturating_add(lists_bytes);
                self.kept_bytes = self.kept_bytes.saturating_sub(lists_bytes);
            }
            Ok(Err(job)) | Err((_, job)) => {
                // Not taken: everything back where it was.
                if let Work::Index(job) = job.work {
                    let crate::trunk::pool::IndexJob { index, lists, .. } = *job;
                    self.kept_lists = lists.into();
                    self.kept_spare = Some(index);
                }
            }
        }
        Ok(())
    }

    /// Takes the index back from its worker, if it is back: it serves gets when it covers newer
    /// memtables than the one serving, which becomes the spare; lists both have taken are freed,
    /// and the spare goes out again when lists remain that it lacks.
    fn take_kept(&mut self) -> Result<(), Error> {
        self.take_kept_waiting(false)
    }

    /// [`Self::take_kept`], waiting for the index when `wait` (where the shard may wait).
    fn take_kept_waiting(&mut self, wait: bool) -> Result<(), Error> {
        if !self.kept_out {
            return Ok(());
        }
        let Some(pool) = self.trunk.pool_mut() else {
            return Ok(());
        };
        let Some(back) = pool.take(&mut self.store, Owner::Index, wait)? else {
            return Ok(());
        };
        self.kept_out = false;
        self.kept_out_bytes = 0;
        back.result?;
        let Some(job) = back.indexed else {
            return Err(Error::InvalidArgument {
                what: "an index job's result with no index",
            });
        };
        let crate::trunk::pool::IndexJob { index, lists, .. } = *job;
        // The lists out with the index come before those kept since.
        let mut all: std::collections::VecDeque<_> = lists.into();
        all.extend(self.kept_lists.drain(..));
        let returned = all
            .iter()
            .map(|(_, l)| l.bytes())
            .fold(0, usize::saturating_add);
        self.kept_bytes = self.kept_bytes.saturating_add(returned);
        self.kept_lists = all;
        if self.kept.is_empty() {
            // Every memtable it covers was given back while it was out.
            self.give_back_kept();
            return Ok(());
        }
        let newer =
            |a: &crate::kept::KeptIndex, b: &crate::kept::KeptIndex| match (a.covers(), b.covers())
            {
                (Some(x), Some(y)) => crate::kept::older(y, x),
                (Some(_), None) => true,
                _ => false,
            };
        match self.kept_index.take() {
            Some(serving) if newer(&index, &serving) => {
                self.kept_index = Some(index);
                self.kept_spare = Some(serving);
            }
            Some(serving) => {
                self.kept_index = Some(serving);
                self.kept_spare = Some(index);
            }
            None => self.kept_index = Some(index),
        }
        self.prune_lists();
        self.extend_kept()
    }

    /// Frees the key lists both indexes have taken, and those of memtables given back.
    fn prune_lists(&mut self) {
        let oldest = self.kept.front().map(|k| k.number);
        let both = match (
            self.kept_index
                .as_ref()
                .and_then(crate::kept::KeptIndex::covers),
            self.kept_spare
                .as_ref()
                .and_then(crate::kept::KeptIndex::covers),
        ) {
            (Some(a), Some(b)) => Some(if crate::kept::older(a, b) { a } else { b }),
            _ => None,
        };
        while let Some(&(n, _)) = self.kept_lists.front() {
            let taken = both.is_some_and(|b| !crate::kept::older(b, n));
            let gone = oldest.is_none_or(|o| crate::kept::older(n, o));
            if !(taken || gone) {
                break;
            }
            if let Some((_, list)) = self.kept_lists.pop_front() {
                self.kept_bytes = self.kept_bytes.saturating_sub(list.bytes());
                self.free_list(list);
            }
        }
    }

    /// Gives kept memtables back, oldest first: while they hold more than the budget's idle
    /// memory ([`Self::kept_limit`]); one when the page cache was refused the machine's memory
    /// since the last look; and, with `machine` (a reading of the machine, made at rotations, not
    /// gets), while the next fill would take a new memtable and the machine has not twice its
    /// bytes free, the rule the page cache takes memory by (`Cache::machine_spares`). Without a
    /// memory budget none is kept.
    fn fit_kept(&mut self, machine: bool) {
        if machine {
            // Between two looks a get grows the page cache by at most a chunk and the record
            // cache by at most a page; a put's growth is looked at as its pacing ends.
            self.kept_step = self
                .store
                .cache_next_chunk_bytes()
                .saturating_add(self.store.page_size());
        }
        let refused = self.store.cache_refused();
        let mut short = refused > self.kept_refused;
        self.kept_refused = refused;
        let limit = self.kept_limit();
        let mut gave = false;
        while !self.kept.is_empty() {
            let over = self.kept_held() > limit;
            let machine_short = machine && self.spare.is_none() && !self.machine_spares();
            if !(over || short || machine_short) {
                break;
            }
            short = false;
            if let Some(k) = self.kept.pop_front() {
                self.kept_bytes = self.kept_bytes.saturating_sub(k.mem.memory());
                self.kept_gone = self.kept_gone.saturating_add(k.keys);
                self.recycle(k.mem);
                self.kept_whole = false;
                gave = true;
            }
        }
        if self.kept.is_empty() {
            // Nothing kept: the indexes home and the lists go too; one out on a worker is dropped
            // when it comes back.
            self.give_back_kept();
        } else if gave {
            self.prune_lists();
        }
        self.kept_seen = self.regions_held();
        self.kept_seen_held = self.kept_held();
    }

    /// What kept memtables, their key lists and their indexes hold, the index out on a worker
    /// counted as it went.
    fn kept_held(&self) -> usize {
        self.kept_bytes
            .saturating_add(
                self.kept_index
                    .as_ref()
                    .map_or(0, crate::kept::KeptIndex::bytes),
            )
            .saturating_add(
                self.kept_spare
                    .as_ref()
                    .map_or(0, crate::kept::KeptIndex::bytes),
            )
            .saturating_add(self.kept_out_bytes)
    }

    /// What the budget's regions hold together ([`Self::memory_held`]): a put's trunk step, a
    /// get and a tuning step grow them between rotations.
    fn regions_held(&self) -> usize {
        let (cache, write, records) = self.memory_held();
        cache.saturating_add(write).saturating_add(records)
    }

    /// Whether memtables are kept and, since their last look, a region or the kept memtables'
    /// indexes and lists took memory, or the page cache was refused the machine's: a few loads,
    /// made after each put, get and scan.
    fn kept_crowded(&self) -> bool {
        !self.kept.is_empty()
            && (self.regions_held() > self.kept_seen
                || self.kept_held() > self.kept_seen_held
                || self.store.cache_refused() > self.kept_refused)
    }

    /// The memory kept memtables may hold: the budget less what its regions hold, the kernel's
    /// share and the most a get grows the caches by ([`Self::kept_step`]), so after any
    /// operation the regions and the kept memtables together hold no more than the budget leaves
    /// them; none without a budget.
    fn kept_limit(&self) -> usize {
        let Some(budget) = self.memory else {
            return 0;
        };
        let (cache, write, records) = self.memory_held();
        budget
            .saturating_sub(cache)
            .saturating_sub(write)
            .saturating_sub(records)
            .saturating_sub(self.kernel_share)
            .saturating_sub(self.kept_step)
    }

    /// Whether the machine has twice a memtable's bytes free, a new memtable's arena: true
    /// without a reading.
    fn machine_spares(&self) -> bool {
        self.store.machine_free().is_none_or(|free| {
            u64::try_from(self.mem_limit)
                .ok()
                .and_then(|b| b.checked_mul(2))
                .is_some_and(|need| free >= need)
        })
    }

    /// A memtable no longer read: cleared for the next fill when none is spare, else dropped,
    /// its memory back to the machine.
    fn recycle(&mut self, mut mem: HashMem) {
        if self.spare.is_none() {
            mem.clear();
            self.spare = Some(mem);
        }
    }

    /// The newest entry of `key` among the kept memtables: those the index a get probes does not
    /// cover, newest first, each through its own index, then the index, whose entry is checked:
    /// its memtable still kept, its key the one asked. Every probe's first group is read before
    /// any is probed, their misses overlapped.
    fn kept_get(&self, key: &[u8], hash: u64, value: &mut Vec<u8>) -> Result<KeptAnswer, Error> {
        let index = self.kept_index.as_ref();
        let covered = index.and_then(crate::kept::KeptIndex::covers);
        let uncovered = |k: &&KeptMem| covered.is_none_or(|c| crate::kept::older(c, k.number));
        // The index covers the newest kept memtable, and so every one: it is read alone.
        let alone = index.is_some() && self.kept.back().is_none_or(|k| !uncovered(&k));
        let found = if let (true, Some(index)) = (alone, index) {
            index.get_touched(hash)
        } else {
            let mut touched = index.map_or(0, |i| i.touch(hash));
            for k in self.kept.iter().rev().take_while(uncovered) {
                touched ^= k.mem.touch(hash);
            }
            std::hint::black_box(touched);
            for k in self.kept.iter().rev().take_while(uncovered) {
                if let Some(op) = k.mem.get_hashed(key, hash, value)? {
                    return Ok(KeptAnswer::Found(op));
                }
            }
            index.and_then(|i| i.get(hash))
        };
        let (Some(_), Some(oldest)) = (index, self.kept.front()) else {
            // No index: every kept memtable was probed above.
            return Ok(KeptAnswer::Absent);
        };
        let Some((number, offset)) = found else {
            return Ok(KeptAnswer::Absent);
        };
        if crate::kept::older(number, oldest.number) {
            // Its memtable was given back: the trunk holds the record.
            return Ok(KeptAnswer::Unknown);
        }
        let at = usize::try_from(number.wrapping_sub(oldest.number)).unwrap_or(usize::MAX);
        match self.kept.get(at) {
            Some(k) if k.number == number => Ok(k
                .mem
                .get_at(offset, key, value)?
                // Another key of its hash: the trunk answers.
                .map_or(KeptAnswer::Unknown, KeptAnswer::Found)),
            _ => Ok(KeptAnswer::Unknown),
        }
    }

    /// The frozen memtables a rotation may leave in flight: the packings whose lifetimes reach
    /// past it. A packing lasts `pack_ns` from its rotation to its branch and a memtable fills
    /// in `fill_ns` (Little's law, L = λW: λ a memtable each `fill_ns`, W `pack_ns`). A packing
    /// that lasts any part of a fill reaches the rotation that freezes it, so the overlap is
    /// rounded up, `ceil(pack_ns / fill_ns)`: rounded down, a packing a little shorter than its
    /// last measure counted none, and every rotation it outlasted fed it whole and waited for it.
    /// With no measure yet, none. At most the pool's admitted capacity, each packing a worker's.
    fn frozen_most(&self) -> usize {
        if !self.trunk.has_pool() {
            return 0;
        }
        let overlap = crate::util::div_ceil(self.pack_ns, self.fill_ns).unwrap_or(0);
        usize::try_from(overlap)
            .unwrap_or(usize::MAX)
            .min(self.trunk.pool_capacity())
    }

    /// Takes every frozen memtable's branch, waiting for each: the front retires once ready, and
    /// one not ready has its worker's result coming, which the wait takes. On any failure, every
    /// other job still out is waited for and its extents released before the failure returns.
    fn drain_frozen(&mut self) -> Result<(), Error> {
        let drained = (|| {
            loop {
                self.retire_ready()?;
                if self.frozen.is_empty() {
                    return Ok(());
                }
                // The frozen memtables pack in parallel on their workers: a wait is the slowest's.
                self.take_packs(true)?;
            }
        })();
        if drained.is_err() {
            self.abandon_frozen();
        }
        drained
    }

    /// Charges a scan's `run_seeks` seeks of the runs, each `many` comparisons where one run would
    /// make `one`, and its `run_steps` heap steps, each `step_extra` comparisons more than one
    /// run's, to the rent the runs being many have cost, at the measured price of a seek's
    /// comparison; `seek_ns`, when its first seek was of the runs, measures it again.
    fn charge_runs(
        &mut self,
        seek_ns: Option<u64>,
        many: usize,
        one: usize,
        run_seeks: u64,
        run_steps: u64,
        step_extra: usize,
    ) {
        let wide = |n: usize| u128::from(u64::try_from(n).unwrap_or(u64::MAX));
        if let Some(ns) = seek_ns {
            self.seek_ns = self.seek_ns.saturating_add(ns);
            self.seek_cmps = self
                .seek_cmps
                .saturating_add(u64::try_from(many).unwrap_or(u64::MAX));
        }
        let extra = u128::from(run_seeks)
            .saturating_mul(wide(many.saturating_sub(one)))
            .saturating_add(u128::from(run_steps).saturating_mul(wide(step_extra)));
        let rent = u128::from(self.seek_ns)
            .saturating_mul(extra)
            .checked_div(u128::from(self.seek_cmps))
            .unwrap_or(0);
        self.tidy_rent_ns = self
            .tidy_rent_ns
            .saturating_add(u64::try_from(rent).unwrap_or(u64::MAX));
    }

    /// Whether scans have paid for merging the active memtable's runs to one: their rent covers
    /// its moves at the measured price of one ([`Self::tidy_rent_ns`]).
    fn tidy_paid(&self) -> bool {
        if self.tidy_rent_ns == 0 || !self.mem.untidy() {
            return false;
        }
        let Some(moves) = self.mem.collapse_moves() else {
            return false;
        };
        let (ns, units) = if self.tidy_moves > 0 {
            (self.tidy_ns, self.tidy_moves)
        } else {
            (self.seek_ns, self.seek_cmps)
        };
        if units == 0 {
            return false;
        }
        let moves = u128::from(u64::try_from(moves).unwrap_or(u64::MAX));
        u128::from(self.tidy_rent_ns).saturating_mul(u128::from(units))
            >= moves.saturating_mul(u128::from(ns))
    }

    /// Whether maintenance is owed: a memtable packing, the trunk's work or a consolidation, the
    /// active memtable's runs to merge, freed pages the cache has yet to forget, or cache slots
    /// to reserve.
    pub fn owed(&self) -> bool {
        self.owed_with(false)
    }

    /// A range's idle work: finish admitted order jobs without repeatedly rebuilding an
    /// active memtable's larger run for each new partial tail; its runs are merged only once
    /// scans have paid for it ([`Self::tidy_paid`]).
    pub(crate) fn idle_owed(&self) -> bool {
        if self.checkpoint_frozen() {
            return false;
        }
        self.owed_with(true)
    }

    fn checkpoint_frozen(&self) -> bool {
        self.checkpoint
            .as_ref()
            .is_some_and(|c| !matches!(c.phase, CheckpointPhase::Flush))
    }

    pub(crate) fn checkpoint_failed(&self) -> bool {
        self.checkpoint.as_ref().is_some_and(|c| c.error.is_some())
    }

    fn owed_with(&self, paced: bool) -> bool {
        self.growth.is_some()
            || self.growth_due()
            || self.packing.is_some()
            || !self.frozen.is_empty()
            || self.trunk.debt() > 0
            || !self.trunk.is_idle()
            || self.trunk.consolidation_owed()
            || (if paced {
                self.mem.debt() > 0
            } else {
                self.mem.untidy()
            })
            || self.tidy_paid()
            || self.store.forget_debt() > 0
            || self.store.cache_unreserved() > 0
            || self.kept_out
            || !self.kept_lists.is_empty()
            || self.quiet_unconsolidated()
    }

    /// The shard is quiet with a layout to consolidate that its writes have paid for: its
    /// memtable empty since a flush, no packing out or frozen, the trunk owing nothing, its
    /// layout not consolidated since branches last entered the root, and the writes since the
    /// last whole consolidation at least what one rewrites ([`Trunk::writes_cover_consolidation`]).
    /// A fill keeps its memtable full, so none is quiet while one runs.
    fn quiet_unconsolidated(&self) -> bool {
        self.mem.is_empty()
            && self.packing.is_none()
            && self.frozen.is_empty()
            && self.trunk.debt() == 0
            && self.trunk.is_idle()
            && self.trunk.unconsolidated()
            && self.trunk.writes_cover_consolidation()
    }

    /// Pays up to `keys` work units of maintenance owed, for the shard's idle time (SILK: the
    /// flush first, since a full memtable stops puts; then the trunk's work; then the
    /// consolidations seeks paid for; then the active memtable's order; then the cache's
    /// forgetting and its slots). Returns the work done, 0 once nothing is owed.
    pub fn idle_step(&mut self, keys: u64) -> Result<u64, Error> {
        self.idle_step_with(keys, false)
    }

    /// A range task's turn: what the workers sent back since its last turn is taken, a growth
    /// back or booked once due and packed branches retired, their needs answered, and the shares
    /// of the work owed that the turn's puts wrote paid, once a turn rather than at every put
    /// (research/52). Nothing while a checkpoint holds the trunk still.
    pub(crate) fn take_results(&mut self) -> Result<(), Error> {
        self.room_came = false;
        self.require_async_backend()?;
        if self.checkpoint_frozen() {
            return Ok(());
        }
        self.grow(false)?;
        let bytes = std::mem::take(&mut self.turn_bytes);
        if bytes > 0 {
            let room = self.mem.room();
            return self.pay_shares(bytes, room, true);
        }
        if !self.frozen.is_empty() {
            self.take_packs(false)?;
        }
        // A retired branch's pages may have gone to the cache: the kept memtables give way.
        if self.kept_crowded() {
            self.fit_kept(false);
        }
        Ok(())
    }

    /// A runtime task's idle slice: a required trunk read that has not landed leaves its
    /// work owed, so the task can await an attachment completion or another request.
    pub(crate) fn idle_paced_step(&mut self, keys: u64) -> Result<u64, Error> {
        self.require_async_backend()?;
        if self.checkpoint_frozen() {
            return Ok(0);
        }
        self.trunk.clear_io_wait();
        let done = self.idle_step_with(keys, true)?;
        // A hand-off, a grant or an ask left waiting for room: its growth is booked before the task
        // can wait, and the wait is for that growth's result.
        if self.packing_wanted > 0 || self.trunk.wants_room() {
            self.wait_for_room()?;
        }
        let f = &mut self.flush_stats;
        f.idle_slices = f.idle_slices.saturating_add(1);
        f.idle_units = f.idle_units.saturating_add(done);
        Ok(done)
    }

    pub(crate) fn waiting_for_io(&self) -> bool {
        !self.room_came
            && (self.trunk.waiting_for_worker()
                || ((self.stopping
                    || self.rotation.is_some()
                    || self.checkpoint.is_some()
                    || self.trunk.waiting_for_io())
                    && self.store.io_outstanding()))
    }

    pub(crate) async fn wait_completion(&mut self) -> Result<bool, Error> {
        let Some(pool) = self.trunk.pool_mut().filter(|p| p.waiting()) else {
            return self.store.wait_completion().await;
        };
        if self.store.io_outstanding() {
            match slates_rt::futures::race2(pool.receive(), self.store.wait_completion()).await {
                slates_rt::futures::Either::First(message) => match message? {
                    Some(message) => pool.accept(&mut self.store, message),
                    None => Ok(true),
                },
                slates_rt::futures::Either::Second(answer) => answer,
            }
        } else {
            match pool.receive().await? {
                Some(message) => pool.accept(&mut self.store, message),
                None => Ok(true),
            }
        }
    }

    /// Whether a file kept as segments has fewer extents left than a segment and the lead, and no
    /// growth out.
    fn growth_due(&self) -> bool {
        self.growth.is_none()
            && self.store.segments().is_some()
            && self.store.capacity() < self.segment_extents.saturating_add(self.growth_lead)
    }

    /// A growth's segment is about to be admitted: what the allocations took since it came due,
    /// and the most any grant asked of the extents left while it was out, is the lead the next
    /// is booked ahead of, if it is the most yet.
    fn note_lead(&mut self) {
        if let Some(due_at) = self.growth_due_at.take() {
            let took = due_at
                .saturating_sub(self.store.capacity())
                .saturating_add(self.growth_waited);
            self.growth_lead = self.growth_lead.max(took);
        }
    }

    fn idle_step_with(&mut self, keys: u64, paced: bool) -> Result<u64, Error> {
        self.check_writable("step shard maintenance")?;
        let done = self.idle_step_inner(keys, paced)?;
        self.look_when_idle();
        // Idle work may have kept a compaction's pages or a page read: the kept memtables give
        // way before the step returns.
        if self.kept_crowded() {
            self.fit_kept(false);
        }
        Ok(done)
    }

    fn idle_step_inner(&mut self, keys: u64, paced: bool) -> Result<u64, Error> {
        // A file kept as segments grows first: the room every allocation after needs.
        if (self.growth.is_some() || self.growth_due()) && self.grow(!paced)? {
            return Ok(1);
        }
        let left = self.pack_left();
        let trunk_owed = self.trunk.debt() > 0 || !self.trunk.is_idle();
        let packed = if left > 0 || self.packing.is_some() {
            // At least one: a memtable packed whole with no filter page left still has its
            // branch to finish.
            let w = keys.min(left).max(1);
            Some(self.pack_some(w, !paced).map(|()| w))
        } else if !self.frozen.is_empty() {
            // Only workers' branches owed: the oldest packed here if its job was refused, and an
            // idle shard that may wait waits for the oldest out ([`Self::take_packs`]). A paced
            // turn may not wait, and packs the oldest itself.
            let refused = if paced {
                self.take_backs(false)
                    .and_then(|()| self.pack_refused_front(false))
            } else {
                Ok(())
            };
            Some(refused.and_then(|()| self.take_packs(!paced)).map(|()| 1))
        } else {
            None
        };
        match packed {
            // Refused for want of extents with the trunk's maintenance owed: the trunk's step
            // below finishes or gives up what holds them, and a later step packs again, so a
            // paused compaction never keeps its extents while every idle step is refused
            // (A-946).
            Some(Err(error)) if trunk_owed && error.wants_extents() => {}
            Some(done) => return done,
            None => {}
        }
        if trunk_owed {
            let t = self.timed.then(std::time::Instant::now);
            let used = if paced {
                self.trunk.step_paced(&mut self.store, keys)?
            } else {
                self.trunk.idle_step(&mut self.store, keys)?
            };
            if self.timed {
                self.note_trunk(ns_since(t));
            }
            return Ok(used.max(1));
        }
        if self.kept_out || !self.kept_lists.is_empty() {
            // The index over kept memtables: back from its worker, waited for where the shard may
            // wait, or sent out with the lists it lacks. With no worker free, the work below
            // goes on, its results freeing one.
            if self.kept_out {
                let out = self.kept_out;
                self.take_kept_waiting(!paced)?;
                if out != self.kept_out {
                    return Ok(1);
                }
            } else {
                self.extend_kept()?;
                if self.kept_out {
                    return Ok(1);
                }
            }
        }
        if self.quiet_unconsolidated() {
            // Nothing written since a flush emptied the memtable, nothing else owed, and the
            // writes since the last whole consolidation have paid for one: the whole trunk
            // consolidates now rather than pivot by pivot as seeks pay (research/53 §11).
            self.trunk.consolidate_all();
        }
        if self.trunk.consolidation_owed() {
            // Seeks paid for consolidating leaves: one consolidation, in bulk, flushes and settles
            // them.
            let t = self.timed.then(std::time::Instant::now);
            let used = self.trunk.consolidate_step(&mut self.store, keys, paced)?;
            if self.timed {
                self.note_trunk(ns_since(t));
            }
            return Ok(used.max(1));
        }
        let ordering = if paced {
            self.mem.debt() > 0
        } else {
            self.mem.untidy()
        };
        if ordering {
            // Puts admit bounded sorts and same-level counter merges. Active idle finishes
            // those jobs; explicit maintenance can still consolidate every run for seeks.
            let budget = usize::try_from(keys).unwrap_or(usize::MAX);
            let done = if paced {
                self.mem.pay(budget)
            } else {
                self.mem.tidy(budget)
            };
            return Ok(u64::try_from(done).unwrap_or(u64::MAX));
        }
        if self.tidy_paid() {
            // The active memtable's runs merged to one, so a seek searches one, once the scans
            // that searched them have paid for it; the time spent comes off what they paid.
            let budget = usize::try_from(keys).unwrap_or(usize::MAX);
            let t = std::time::Instant::now();
            let done = u64::try_from(self.mem.tidy(budget)).unwrap_or(u64::MAX);
            let ns = ns_since(Some(t));
            self.tidy_ns = self.tidy_ns.saturating_add(ns);
            self.tidy_moves = self.tidy_moves.saturating_add(done);
            self.tidy_rent_ns = self.tidy_rent_ns.saturating_sub(ns);
            return Ok(done);
        }
        if self.store.forget_debt() > 0 {
            return Ok(self.store.forget_some(keys));
        }
        // Last, the cache's slots up to its limit, a page a unit: a read that misses then takes
        // a buffer already mapped, no allocation or first-touch fault on its path.
        let pages = usize::try_from(keys).unwrap_or(usize::MAX);
        Ok(u64::try_from(self.store.reserve_cache(pages)).unwrap_or(u64::MAX))
    }

    fn note_pack(&mut self, ns: u64) {
        let f = &mut self.flush_stats;
        f.pack_ns = f.pack_ns.saturating_add(ns);
        f.pack_max_ns = f.pack_max_ns.max(ns);
    }

    fn note_trunk(&mut self, ns: u64) {
        let f = &mut self.flush_stats;
        f.incorporate_ns = f.incorporate_ns.saturating_add(ns);
        f.incorporate_max_ns = f.incorporate_max_ns.max(ns);
    }

    /// Packs the rest of the packing memtable and takes every frozen one's branch, all going to
    /// the trunk as pending in age order, and keeps a memtable, cleared, for the next fill. A
    /// refusal mid-pack keeps the packing memtable, every row in it still read, and gives back
    /// every extent its branch took ([`Self::abort_packing`]), so a later finish packs it again.
    fn finish_packing(&mut self) -> Result<(), Error> {
        // One waiting for a worker goes to one free now; with none free, the shard packs it.
        if self.packing.as_ref().is_some_and(|p| p.sort.is_some()) && self.handed_off_to_finish()? {
            return self.drain_frozen();
        }
        if self.packing.is_none() {
            return self.drain_frozen();
        }
        let t = self.timed.then(std::time::Instant::now);
        // Built here: after every older memtable's branch, pending in age order. Its builder is
        // made once they are in, since their packing may give a builder back for the extents it
        // holds ([`Self::pack_refused_front`]); a refused drain gives back one made earlier.
        if let Err(error) = self.drain_frozen() {
            self.abort_packing()?;
            return Err(error);
        }
        self.packing_builder_made()?;
        if let Some(p) = self.packing.as_mut() {
            // The order work left, whole, then the walk from where packing left it.
            p.mem.pay(usize::MAX);
            if p.walk.is_none() {
                p.walk = Some(p.mem.walk_start());
            }
        }
        let branch = self.packed_branch()?;
        let ns = ns_since(t);
        self.note_pack(ns);
        self.flush_stats.pack_finish_ns = self.flush_stats.pack_finish_ns.saturating_add(ns);
        self.trunk.add(branch);
        let t = self.timed.then(std::time::Instant::now);
        if let Some(p) = self.packing.take() {
            self.keep(p.mem, None)?;
        }
        let ns = ns_since(t);
        self.flush_stats.retire_ns = self.flush_stats.retire_ns.saturating_add(ns);
        self.pack_carry = 0;
        self.flush_stats.flushes = self.flush_stats.flushes.saturating_add(1);
        Ok(())
    }

    /// The packing memtable's branch: the rest of its walk added, then its tree sealed and its
    /// filter written whole ([`Builder::finish`]). Refused, its builder is given back and its
    /// walk begins again ([`Self::abort_packing`]), the memtable still the packing one.
    fn packed_branch(&mut self) -> Result<Branch, Error> {
        let Some(Packing {
            mem,
            walk: Some(walk),
            builder: Some(builder),
            ..
        }) = self.packing.as_mut()
        else {
            return Err(Error::InvalidArgument {
                what: "a packing finished with no builder",
            });
        };
        let store = &mut self.store;
        let walked = mem.walk_some_hashed(walk, usize::MAX, |k, op, v, h| {
            builder.add_hashed(store, k, op, v, h)
        });
        // Walked whole, the builder leaves the packing for its branch: `finish` gives back what
        // it took if refused. A refused walk leaves it for `abort_packing` to give back.
        let branch = walked
            .and_then(|_| {
                self.packing
                    .as_mut()
                    .and_then(|p| p.builder.take())
                    .ok_or(Error::InvalidArgument {
                        what: "a packing finished with no builder",
                    })
            })
            .and_then(|builder| builder.finish(&mut self.store));
        if branch.is_err() {
            self.abort_packing()?;
        }
        branch
    }

    /// The memtable the next fill takes: the spare one, else a new one, given a mirror when
    /// workers will pack it ([`Self::give_mirror`]).
    fn fresh_mem(&mut self) -> Result<HashMem, Error> {
        let mut fresh = match self.spare.take() {
            Some(m) => m,
            // Sized for the entries the memtable it follows holds, with the entry buffers a kept
            // memtable shed: it fills without its index or buffers growing, as a cleared spare
            // refills.
            None => {
                let mut fresh = HashMem::new_for(self.mem_limit, self.mem.len())?;
                if let Some(bufs) = self.kept_shed.take() {
                    fresh.take_shed(bufs);
                }
                fresh
            }
        };
        self.give_mirror(&mut fresh);
        Ok(fresh)
    }

    /// Gives an empty memtable a copy of its arena to keep for the worker that will sort and
    /// pack it (research/40 §4), when the shard has workers: a spare packing's buffer, else a new
    /// one. Refused its room, the memtable fills without one and the shard packs it.
    fn give_mirror(&mut self, mem: &mut HashMem) {
        if mem.mirrored() || !self.trunk.has_pool() {
            return;
        }
        let buf = self.mirror_buffer();
        if let Err(buf) = mem.mirror_into(buf) {
            self.spare_mirror(buf);
        }
    }

    /// A spare packing's arena buffer, else a new one.
    fn mirror_buffer(&mut self) -> Vec<u8> {
        self.sort_spares
            .iter_mut()
            .find(|p| p.arena.capacity() > 0)
            .map(|p| std::mem::take(&mut p.arena))
            .unwrap_or_default()
    }

    /// Keeps an arena buffer a memtable did not take in a spare packing that has none.
    fn spare_mirror(&mut self, buf: Vec<u8>) {
        if let Some(p) = self
            .sort_spares
            .iter_mut()
            .find(|p| p.arena.capacity() == 0)
        {
            p.arena = buf;
        }
    }

    /// Keeps a sorted packing back from its worker for the next, emptied: no more spares than a
    /// worker's packing each, and the active memtable's.
    fn keep_sort_pack(&mut self, mut pack: SortPack) {
        let most = self
            .trunk
            .pool_workers()
            .map_or(0, |(held, _)| held)
            .saturating_add(1);
        if self.sort_spares.len() < most {
            pack.arena.clear();
            pack.entries = 0;
            self.sort_spares.push(pack);
        }
    }

    /// A full memtable goes to its packing: to a worker that sorts the copy of its arena it kept
    /// (or one made now, for a memtable filled before the shard had workers), frozen at once and
    /// read until its branch is back; with none free now, it waits as the packing memtable for
    /// the first free ([`Self::hand_off_sorted`]). Without workers, or with the copy's memory
    /// refused, the shard packs it, its order a debt paid a slice at a time. Scans since the last rotation have the next memtable ordered as it fills.
    /// Refused before it is frozen or packing, `full` comes back with the refusal, every row in
    /// it, open to puts ([`Self::rotate_full`]).
    fn pack_full(&mut self, mut full: HashMem) -> Result<(), (Error, HashMem)> {
        let since = std::time::Instant::now();
        let arena = match full.take_mirror() {
            Some(arena) => Some(arena),
            // Filled before the shard had workers, or its copy's room refused as it began: its
            // arena copied now, once, so a worker still sorts it; the shard packs a memtable
            // only without workers, or with this copy's memory refused too.
            None if self.trunk.has_pool() => {
                let mut buf = self.mirror_buffer();
                match full.copy_arena(&mut buf) {
                    Ok(()) => Some(buf),
                    Err(_) => {
                        self.spare_mirror(buf);
                        None
                    }
                }
            }
            None => None,
        };
        if let Some(arena) = arena {
            let mut pack = self.sort_spares.pop().unwrap_or_default();
            pack.entries = u64::try_from(full.len()).unwrap_or(u64::MAX);
            pack.skip = full.skip();
            pack.arena = arena;
            if let Some((mem, pack)) = self.sort_off(full, pack, since)? {
                self.packing = Some(Packing {
                    mem,
                    sort: Some(pack),
                    walk: None,
                    builder: None,
                    packed: 0,
                    since,
                });
            }
            return Ok(());
        }
        // The builder before the memtable closes: refused, it is still the active one.
        let builder = match packing_builder(&mut self.store, &full) {
            Ok(builder) => builder,
            Err(error) => return Err((error, full)),
        };
        full.close();
        self.packing = Some(Packing {
            mem: full,
            sort: None,
            walk: None,
            builder: Some(builder),
            packed: 0,
            since,
        });
        Ok(())
    }

    /// The full active memtable goes to its packing ([`Self::pack_full`]) and a cleared one takes
    /// the puts. Refused, the full one stays the active memtable, every row in it still read and
    /// open to puts, and the cleared one goes back as the spare; the pacing the rotation resets
    /// is reset only once it happened (A-946 R22).
    fn rotate_full(&mut self) -> Result<(), Error> {
        let fresh = self.fresh_mem()?;
        let full = std::mem::replace(&mut self.mem, fresh);
        let Err((error, full)) = self.pack_full(full) else {
            // Rent paid on one memtable's runs buys no merge of the next's, and scans since the
            // last rotation have the next memtable ordered as it fills.
            self.tidy_rent_ns = 0;
            self.order_paced = self.scans != self.scans_at_rotation;
            self.scans_at_rotation = self.scans;
            return Ok(());
        };
        let fresh = std::mem::replace(&mut self.mem, full);
        if self.spare.is_none() {
            self.spare = Some(fresh);
        }
        Err(error)
    }

    /// Hands `full` and its arena's copy in `pack` to a worker that sorts and packs it, the
    /// memtable frozen at once, read until its branch is back: None. Both back when no worker
    /// takes it now, or the file must grow first; `full` back with a refusal, every row in it.
    fn sort_off(
        &mut self,
        full: HashMem,
        pack: SortPack,
        since: std::time::Instant,
    ) -> Result<Option<(HashMem, SortPack)>, (Error, HashMem)> {
        let (ticket, grant, sorting) = match self.offer_sort(full.bytes(), pack) {
            Ok(SortOffer::Taken {
                ticket,
                grant,
                sorting,
            }) => (ticket, grant, sorting),
            Ok(SortOffer::Kept(pack)) => return Ok(Some((full, pack))),
            Err(error) => return Err((error, full)),
        };
        self.frozen.push_back(Frozen {
            mem: full,
            ticket: Some(ticket),
            grant,
            back: None,
            since,
            error: None,
            sorting,
        });
        let held = u64::try_from(self.frozen.len()).unwrap_or(u64::MAX);
        self.flush_stats.frozen_most = self.flush_stats.frozen_most.max(held);
        self.pack_carry = 0;
        Ok(None)
    }

    /// Offers a sorted packing of a memtable of `bytes` to the first free worker
    /// ([`Self::sort_off`]). Refused, `pack` is kept among the spares ([`Self::keep_sort_pack`]),
    /// its arena's room with it, rather than dropped (A-946 R22).
    fn offer_sort(&mut self, bytes: usize, mut pack: SortPack) -> Result<SortOffer, Error> {
        // The packing ends a branch at each of the root's pivot keys, each branch then that
        // pivot's (research/57 §7), and each branch begins an extent.
        self.trunk.root_cuts(&mut pack.cuts);
        let run = self.store.run_bytes().max(1);
        let extents = crate::util::div_ceil_usize(bytes, run)
            .unwrap_or(0)
            .saturating_add(1)
            .saturating_add(pack.cuts.len());
        let asked = u64::try_from(extents).unwrap_or(u64::MAX);
        // The seat first: taking what the workers sent answers their asks for extents, which
        // take from the extents counted next.
        let admitted = match self
            .trunk
            .pool_mut()
            .map(|pool| pool.can_take(&mut self.store, true))
        {
            Some(Ok(admitted)) => admitted,
            Some(Err(error)) => return Err(self.refuse_sort(error, pack)),
            None => false,
        };
        if self.store.segments().is_some() && self.store.capacity() < asked {
            self.packing_wanted = self.packing_wanted.max(asked);
            return Ok(SortOffer::Kept(pack));
        }
        let Some(pool) = self.trunk.pool_mut().filter(|_| admitted) else {
            if let Some(pool) = self.trunk.pool_mut() {
                // Every worker busy: a completion frees the one this packing needs.
                pool.want_message();
            }
            return Ok(SortOffer::Kept(pack));
        };
        let grant = match self.store.grant(extents) {
            Ok(grant) => grant,
            Err(error) => return Err(self.refuse_sort(error, pack)),
        };
        let sorting = pack.memory();
        // A packing cut at the root's pivot keys may become their bundles' branches as written,
        // so it keeps its pages in the cache's room as a compaction does, at most its grant's.
        let keep = if pack.cuts.is_empty() {
            None
        } else {
            let pages = usize::try_from(self.store.extent_pages()).unwrap_or(usize::MAX);
            self.store.lend_pages(extents.saturating_mul(pages))
        };
        let job = Box::new(Job {
            work: Work::Sort(pack),
            grant: grant.clone(),
            file_end: self.store.end(),
            generation: self.store.generation(),
            keep,
        });
        let sent = match pool.send(job, Owner::Pack, true) {
            Ok(sent) => sent,
            Err((error, job)) => {
                let pack = self.take_back_sort(*job)?;
                return Err(self.refuse_sort(error, pack));
            }
        };
        let ticket = match sent {
            Ok(ticket) => ticket,
            Err(job) => return Ok(SortOffer::Kept(self.take_back_sort(*job)?)),
        };
        Ok(SortOffer::Taken {
            ticket,
            grant,
            sorting,
        })
    }

    /// A sorted packing's job no worker took, back: its lent pages and granted extents returned
    /// to the store, and its packing.
    fn take_back_sort(&mut self, job: Job) -> Result<SortPack, Error> {
        let Job {
            work, grant, keep, ..
        } = job;
        if let Some(kept) = keep {
            self.store.unlend_pages(*kept);
        }
        self.store.grant_back(&grant)?;
        let Work::Sort(pack) = work else {
            return Err(Error::InvalidArgument {
                what: "a sorted packing's job came back as other work",
            });
        };
        Ok(pack)
    }

    /// `error`, a refused offer's, with its packing `pack` kept among the spares.
    fn refuse_sort(&mut self, error: Error, pack: SortPack) -> Error {
        self.keep_sort_pack(pack);
        error
    }

    /// The same rotation as the blocking API, paid in the task's existing slice budget.
    /// Only old packing and maintenance state changes before it returns true; the caller's entry
    /// remains unapplied, and every old memtable remains reachable by reads.
    fn rotate_paced(&mut self, keys: u64) -> Result<bool, Error> {
        self.require_async_backend()?;
        if self.rotation.is_none() {
            self.rebudget();
            let now = std::time::Instant::now();
            if let Some(r) = self.rotated {
                self.fill_ns =
                    u64::try_from(now.saturating_duration_since(r).as_nanos()).unwrap_or(u64::MAX);
            }
            let finish_packing = self.packing.is_some();
            self.rotation = Some(Rotation {
                started: now,
                finish_packing,
                most: None,
                stalled: finish_packing,
            });
        }
        if self.rotation.as_ref().is_some_and(|r| r.finish_packing) {
            if self.packing.is_some() {
                // Still packing at the rotation that needs its place: one waiting for a worker
                // goes to the first free, results already in taken first to free theirs; one the
                // shard packs pays its slices. The measured overlap below decides what else is
                // waited for.
                self.take_packs(false)?;
                self.pack_some(keys.max(1), false)?;
                if self.packing.is_some() {
                    return Ok(false);
                }
            }
            if let Some(r) = self.rotation.as_mut() {
                r.finish_packing = false;
            }
        }
        let most = match self.rotation.as_ref().and_then(|r| r.most) {
            Some(most) => most,
            None => {
                let most = self.frozen_most();
                if let Some(r) = self.rotation.as_mut() {
                    r.most = Some(most);
                }
                most
            }
        };
        if self.frozen.len() > most {
            if let Some(r) = self.rotation.as_mut() {
                r.stalled = true;
            }
            self.take_packs(false)?;
            if self.frozen.len() > most {
                return Ok(false);
            }
        }
        if !self.trunk.has_room() {
            if let Some(r) = self.rotation.as_mut() {
                r.stalled = true;
            }
            if self.trunk.packing_blocks_dispatch(&mut self.store)? {
                // Packings hold every seat: their results free them. Take any back before
                // waiting on maintenance's worker capacity.
                self.pack_some(keys.max(1), false)?;
                self.take_packs(false)?;
                if self.trunk.packing_blocks_dispatch(&mut self.store)? {
                    return Ok(false);
                }
            }
            if !self.trunk.make_room_paced(&mut self.store, keys.max(1))? {
                return Ok(false);
            }
        }
        self.rotate_full()?;
        // Counted once it happened, as [`Self::rotate`] counts (A-946 R23).
        self.flush_stats.rotations = self.flush_stats.rotations.saturating_add(1);
        let r = self.rotation.take().ok_or(Error::InvalidArgument {
            what: "a resumed rotation with no initial state",
        })?;
        let ns = if self.timed {
            u64::try_from(r.started.elapsed().as_nanos()).unwrap_or(u64::MAX)
        } else {
            0
        };
        self.flush_stats.rotate_ns = self.flush_stats.rotate_ns.saturating_add(ns);
        if r.stalled {
            let f = &mut self.flush_stats;
            f.stalls = f.stalls.saturating_add(1);
            f.stall_ns = f.stall_ns.saturating_add(ns);
            f.stall_max_ns = f.stall_max_ns.max(ns);
        }
        self.rotated = Some(std::time::Instant::now());
        Ok(true)
    }

    /// Packs every memtable and finishes its maintenance before a range starts durability.
    /// A false result owns all unfinished work.
    pub(crate) fn flush_paced(&mut self, keys: u64) -> Result<bool, Error> {
        self.check_writable("flush a shard")?;
        self.trunk.clear_io_wait();
        self.require_async_backend()?;
        // A job the file's admitted extents cannot hold waits for growth, which only this
        // drives while the flush steps the trunk.
        self.grow(false)?;
        if self.rotation.is_some() && !self.rotate_paced(keys)? {
            return Ok(false);
        }
        if self.packing.is_some() || !self.frozen.is_empty() {
            self.pack_some(keys.max(1), false)?;
            self.take_packs(false)?;
            return Ok(false);
        }
        if !self.mem.is_empty() {
            self.rotate_full()?;
            return Ok(false);
        }
        if !self.trunk.is_idle() {
            self.trunk.step_paced(&mut self.store, keys.max(1))?;
            return Ok(false);
        }
        self.trunk_carry = 0;
        Ok(true)
    }

    /// The memtable is full: it becomes the packing one and a cleared one takes the puts. A debt
    /// still owed is paid first, whole, and counted a stall: the packing memtable's, and the
    /// trunk's maintenance when its root has no room for more branches.
    fn rotate(&mut self) -> Result<(), Error> {
        self.rebudget();
        let now = std::time::Instant::now();
        // The fill lasts from the last rotation's end: a stall there is not the fill's time,
        // which would lower the measured overlap and make the next rotation wait for more.
        if let Some(r) = self.rotated {
            self.fill_ns =
                u64::try_from(now.saturating_duration_since(r).as_nanos()).unwrap_or(u64::MAX);
        }
        let t = if self.timed { Some(now) } else { None };
        let mut stalled = false;
        if self.packing.is_some() {
            // To a worker free now; with none free, or one the shard packs, built here, its
            // branch after the older ones'. Either refused for want of extents, the trunk's
            // maintenance is paid first ([`Self::making_room`]), so the put is not refused while
            // the trunk holds what it lacks (A-946).
            let packed = self.flush_stats.flushes;
            self.making_room(u64::MAX, Self::hand_off_or_pack)?;
            stalled = self.flush_stats.flushes != packed;
        }
        // Whatever froze them (this rotation, or a put's share that fed one whole), no more stay
        // frozen than the measure says overlap: the oldest are waited for.
        let most = self.frozen_most();
        while self.frozen.len() > most {
            // The oldest's branch on its way into the trunk: one whose job was refused is packed
            // here, the trunk's maintenance paid first if it lacks the extents, as for the
            // packing memtable above.
            self.making_room(u64::MAX, |db| db.take_packs(true))?;
            stalled = true;
        }
        if !self.trunk.has_room() {
            if self.trunk.packing_blocks_dispatch(&mut self.store)? {
                // The root's compactions cannot admit a job until a packing seat is free: the
                // oldest packing's result frees one.
                self.take_packs(true)?;
            }
            self.trunk.make_room(&mut self.store)?;
            stalled = true;
        }
        if stalled {
            let ns = ns_since(t);
            let f = &mut self.flush_stats;
            f.stalls = f.stalls.saturating_add(1);
            f.stall_ns = f.stall_ns.saturating_add(ns);
            f.stall_max_ns = f.stall_max_ns.max(ns);
        }
        self.making_room(u64::MAX, Self::rotate_full)?;
        // Counted once it happened: a refused rotation leaves the memtable active, no rotation.
        self.flush_stats.rotations = self.flush_stats.rotations.saturating_add(1);
        self.rotated = Some(std::time::Instant::now());
        Ok(())
    }

    /// The packing memtable to a worker free now ([`Self::hand_off_sorted`]), else packed here
    /// ([`Self::finish_packing`]).
    fn hand_off_or_pack(&mut self) -> Result<(), Error> {
        if self.handed_off_to_finish()? {
            return Ok(());
        }
        self.finish_packing()
    }

    /// [`Self::hand_off_sorted`] where the packing is to be finished: refused the extents to hand
    /// it off, the packing memtable is the shard's to pack, as one no worker took, after every
    /// older memtable's branch ([`Self::drain_frozen`]), so the refusal never skips the frozen
    /// memtables ([`Self::finish_packing`], A-946 R26 suggestion 3).
    fn handed_off_to_finish(&mut self) -> Result<bool, Error> {
        match self.hand_off_sorted() {
            Err(error) if error.wants_extents() => Ok(false),
            handed => handed,
        }
    }

    /// `op`, a step that puts a memtable's branch on its way into the trunk (its packing
    /// finished, or the full memtable rotated to its packing). Refused for want of extents while
    /// the trunk has maintenance owed, the trunk's is paid first, up to `budget` work units (to
    /// its end at `u64::MAX`), and `op` tried again: every branch the trunk holds is older than
    /// every memtable, so paying it first keeps the order of ages, and a compaction it finishes
    /// frees its dead inputs' extents, one it gives up those its parts took. Refused instead,
    /// a compaction paused holding extents stayed paused, every later flush, maintenance and
    /// checkpoint refused at this step before the trunk could free them (A-946 R24).
    /// Returns the units the trunk took, and whether `op` happened: not only when a finite
    /// budget went on the trunk and its maintenance is still owed.
    fn making_room(
        &mut self,
        budget: u64,
        mut op: impl FnMut(&mut Self) -> Result<(), Error>,
    ) -> Result<(u64, bool), Error> {
        match op(self) {
            Err(error) if error.wants_extents() && budget > 0 && !self.trunk.is_idle() => {}
            done => return done.map(|()| (0, true)),
        }
        let used = if budget == u64::MAX {
            self.trunk.drain(&mut self.store)?;
            0
        } else {
            self.trunk.step(&mut self.store, budget)?
        };
        match op(self) {
            Err(error) if error.wants_extents() && budget < u64::MAX && !self.trunk.is_idle() => {
                Ok((used, false))
            }
            done => done.map(|()| (used, true)),
        }
    }

    /// Pays maintenance owed, for the shard's idle time: the packing memtable's whole, then up
    /// to `budget` work units of the trunk's (initial leaf moves, merged keys and filter pages),
    /// then the cache's freed pages with the budget left. The packing refused for want of
    /// extents, the trunk's maintenance is paid first ([`Self::making_room`]).
    /// Returns the work done, less than `budget` only once nothing is owed.
    pub fn maintain(&mut self, budget: u64) -> Result<u64, Error> {
        self.check_writable("maintain a shard")?;
        self.no_checkpoint_mutation()?;
        let (paid, packed) = self.making_room(budget, Self::finish_packing)?;
        if !packed {
            // The budget went on the trunk, whose maintenance frees the packing's room.
            return Ok(paid.max(budget));
        }
        let t = self.timed.then(std::time::Instant::now);
        let mut used = self
            .trunk
            .step(&mut self.store, budget.saturating_sub(paid))?
            .saturating_add(paid);
        if self.timed {
            self.note_trunk(ns_since(t));
        }
        // Then a consolidation of every pivot of several sources, each step at least one unit
        // while owed: a drain settles the layout so each seek opens one source, as bulk
        // preparation measured 3.6x the seeks of the layout it replaces (Codex's
        // mantle-bounded-consolidation-experiment-20261008).
        self.trunk.consolidate_all();
        while used < budget && (self.trunk.consolidation_owed() || self.trunk.maintaining()) {
            // A drain's whole budget stays whole, so each step waits for the workers'
            // compactions rather than return to be called again.
            let left = if budget == u64::MAX {
                u64::MAX
            } else {
                budget.saturating_sub(used)
            };
            let done = self.trunk.consolidate_step(&mut self.store, left, false)?;
            used = used.saturating_add(done.max(1));
        }
        // Then the active memtable's runs merged to one, each step at least one unit while owed.
        while used < budget && self.mem.untidy() {
            let left = usize::try_from(budget.saturating_sub(used)).unwrap_or(usize::MAX);
            let done = u64::try_from(self.mem.tidy(left)).unwrap_or(u64::MAX);
            used = used.saturating_add(done.max(1));
        }
        // Then the cache's freed pages, at most the budget left.
        if used < budget && self.store.forget_debt() > 0 {
            used = used.saturating_add(self.store.forget_some(budget.saturating_sub(used)));
        }
        // Then the cache's slots reserved up to its limit, a page a unit.
        if used < budget {
            let pages = usize::try_from(budget.saturating_sub(used)).unwrap_or(usize::MAX);
            let made = self.store.reserve_cache(pages);
            used = used.saturating_add(u64::try_from(made).unwrap_or(u64::MAX));
        }
        Ok(used)
    }

    /// Packs every memtable into the trunk and runs its maintenance to the end. A packing or
    /// rotation refused for want of extents runs the trunk's maintenance first
    /// ([`Self::making_room`]). Refused, at the packing or at the trunk's drain, every task the
    /// trunk holds is given up with the extents its parts took ([`Self::abandon_trunk_tasks`]):
    /// a task paused part-way kept them past the refusal, named by no branch (A-946 R28 b1).
    pub fn flush(&mut self) -> Result<(), Error> {
        self.no_checkpoint_mutation()?;
        if let Err(error) = self.check_writable("flush a shard") {
            self.abandon_in_flight();
            return Err(error);
        }
        let packed = (|| {
            self.making_room(u64::MAX, Self::finish_packing)?;
            if !self.mem.is_empty() {
                self.making_room(u64::MAX, Self::rotate_full)?;
                self.making_room(u64::MAX, Self::finish_packing)?;
            }
            Ok(())
        })();
        if let Err(error) = packed {
            self.abandon_in_flight();
            return Err(error);
        }
        let t = self.timed.then(std::time::Instant::now);
        if let Err(error) = self.trunk.drain(&mut self.store) {
            self.abandon_trunk_tasks();
            return Err(error);
        }
        self.note_trunk(ns_since(t));
        self.trunk_carry = 0;
        Ok(())
    }

    /// Drains any in-flight packing workers, aborts any local packing builder, and gives up every
    /// task the trunk holds so no refused flush or checkpoint leaves unnamed extents behind.
    fn abandon_in_flight(&mut self) {
        self.abandon_frozen();
        if let Err(cleanup) = self.abort_packing() {
            self.terminal_error.get_or_insert(cleanup);
        }
        self.abandon_trunk_tasks();
    }

    /// Gives up every task the trunk holds after a refused flush, releasing the extents each
    /// holds; a release refused is latched as the shard's failure ([`Self::no_worker_failure`]).
    fn abandon_trunk_tasks(&mut self) {
        if let Err(cleanup) = self.trunk.abandon_all(&mut self.store) {
            self.terminal_error.get_or_insert(cleanup);
        }
    }

    /// The flushes' time, the trunk's maintenance, and the store's I/O since the engine started.
    pub fn stats(&self) -> (FlushStats, crate::trunk::TrunkStats, crate::store::IoStats) {
        let mut flush = self.flush_stats;
        let as_u64 = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        if let Some(r) = self.records.as_ref() {
            (flush.record_hits, flush.record_misses) = r.stats();
            flush.record_ghost_hits = r.ghost_hits();
            flush.record_held = as_u64(r.held_bytes());
            flush.record_bytes = as_u64(r.bytes());
        }
        flush.kept = as_u64(self.kept.len());
        flush.kept_bytes = as_u64(self.kept_held());
        flush.kept_hits = self.kept_hits;
        flush.kept_absent = self.kept_absent;
        let covered = self
            .kept_index
            .as_ref()
            .and_then(crate::kept::KeptIndex::covers);
        flush.kept_covered = as_u64(
            self.kept
                .iter()
                .filter(|k| covered.is_some_and(|c| !crate::kept::older(c, k.number)))
                .count(),
        );
        let mut trunk = self.trunk.stats();
        trunk.scans = self.scans;
        trunk.scan_segments = self.scan_segments;
        trunk.scan_sources = self.scan_listed;
        trunk.scan_skipped = self.scan_skipped;
        trunk.scan_opened = self.scan_opened;
        (flush, trunk, self.store.io_stats())
    }

    /// Shadow mode for the store's resident reads' kept answers, for measurement
    /// ([`Store::set_residency_shadow`]).
    pub fn set_residency_shadow(&mut self, on: bool) {
        self.store.set_residency_shadow(on);
    }

    /// The most of each pooled kind the store ever had out at once.
    pub fn pool_peaks(&self) -> crate::store::PoolPeaks {
        self.store.pool_peaks()
    }

    /// The bytes the trunk's branches hold in memory.
    pub fn memory(&self) -> crate::trunk::Memory {
        self.trunk.memory()
    }

    /// Trunk sources scans have passed over by their range filters, and those they opened.
    pub fn scan_filtered(&self) -> (u64, u64) {
        (self.scan_skipped, self.scan_opened)
    }

    /// The trunk's shape: height, nodes, leaves.
    pub fn shape(&self) -> Result<(usize, usize, usize), Error> {
        self.trunk.shape()
    }

    /// The branches the trunk names and the extents they hold ([`crate::trunk::Trunk::branch_counts`]).
    pub fn branch_counts(&self) -> (u64, u64) {
        self.trunk.branch_counts()
    }
}

#[cfg(test)]
mod tune_tests {
    use super::{Gain, tune};

    const MIB: usize = 1 << 20;

    fn gain(saved_ns: u64, bytes: usize) -> Gain {
        Gain { saved_ns, bytes }
    }

    #[test]
    fn memory_moves_toward_the_region_whose_bytes_saved_more() {
        let m = 100 * MIB;
        // Write memory saved 10 ns a byte where the cache saved 1: write takes a step, 5% of
        // the budget, the cache giving no more than 10% of its own.
        assert_eq!(
            tune(m, 0, m, gain(1_000, 1_000), gain(10_000, 1_000)),
            5 * MIB
        );
        // The cache saved more: write gives back at most 10% of its share.
        assert_eq!(
            tune(m, 20 * MIB, m, gain(10_000, 1_000), gain(1_000, 1_000)),
            18 * MIB
        );
        // Equal gains, or nothing saved: no change.
        assert_eq!(tune(m, 20 * MIB, m, gain(5, 10), gain(10, 20)), 20 * MIB);
        assert_eq!(tune(m, 20 * MIB, m, gain(0, 10), gain(0, 20)), 20 * MIB);
        // A small cache gives at most 10% of itself: 98 MiB of write leaves 2 MiB of cache,
        // which gives up 0.2 MiB.
        assert_eq!(
            tune(m, 98 * MIB, m, gain(0, 1), gain(1, 1)),
            98 * MIB + 2 * MIB / 10
        );
    }

    #[test]
    fn regions_move_memory_from_the_least_to_the_most_saved() {
        let m = 100 * MIB;
        // Records saved most, write least: write gives, at most 10% of its 20 MiB.
        assert_eq!(
            super::tune4(
                m,
                [70 * MIB, 20 * MIB, 10 * MIB, 0],
                m,
                [gain(5, 1), gain(1, 1), gain(9, 1), gain(0, 1)],
                &mut super::Newton::default()
            ),
            [70 * MIB, 18 * MIB, 12 * MIB, 0]
        );
        // The least saving region holds nothing: the donor is the least among the rest.
        assert_eq!(
            super::tune4(
                m,
                [90 * MIB, 0, 10 * MIB, 0],
                m,
                [gain(1, 1), gain(0, 1), gain(9, 1), gain(0, 1)],
                &mut super::Newton::default()
            ),
            [85 * MIB, 0, 15 * MIB, 0]
        );
        // All equal: nothing moves.
        assert_eq!(
            super::tune4(
                m,
                [50 * MIB, 25 * MIB, 25 * MIB, 0],
                m,
                [gain(1, 1), gain(1, 1), gain(1, 1), gain(0, 1)],
                &mut super::Newton::default()
            ),
            [50 * MIB, 25 * MIB, 25 * MIB, 0]
        );
        // Write past the cycle's writes: the excess goes to the page cache.
        assert_eq!(
            super::tune4(
                m,
                [50 * MIB, 30 * MIB, 20 * MIB, 0],
                10 * MIB,
                [gain(1, 1), gain(1, 1), gain(1, 1), gain(0, 1)],
                &mut super::Newton::default()
            ),
            [70 * MIB, 10 * MIB, 20 * MIB, 0]
        );
    }

    #[test]
    fn a_followed_budget_moves_by_a_step_or_to_give_memory_back() {
        let step = |current: usize| current * super::TUNE_STEP_PERCENT / 100;
        let (budget, held) = (100 * MIB, 50 * MIB);
        // Within a step either way: the budget stays.
        assert_eq!(
            super::follow_step(budget + step(budget) - 1, budget, held),
            budget
        );
        assert_eq!(
            super::follow_step(budget - step(budget) + 1, budget, held),
            budget
        );
        // A step either way: to the target.
        assert_eq!(
            super::follow_step(budget + step(budget), budget, held),
            budget + step(budget)
        );
        assert_eq!(
            super::follow_step(budget - step(budget), budget, held),
            budget - step(budget)
        );
        // Below what the shard holds: to the target at once, though within a step.
        assert_eq!(super::follow_step(budget - 1, budget, budget), budget - 1);
        // At the extremes nothing overflows.
        assert_eq!(super::follow_step(usize::MAX, usize::MAX, 0), usize::MAX);
        assert_eq!(super::follow_step(0, usize::MAX, 0), 0);
    }

    #[test]
    fn the_kernels_page_cache_takes_memory_the_engines_regions_save_least_with() {
        let m = 100 * MIB;
        // A fill with no gets: the page cache saved nothing, and the workers waited on reads a
        // kernel's share a window larger would have held. The page cache gives a step, 5% of the
        // budget, within 10% of its own.
        assert_eq!(
            super::tune4(
                m,
                [95 * MIB, 0, 5 * MIB, 0],
                m,
                [
                    gain(0, 90 * MIB),
                    gain(0, 1),
                    gain(0, 5 * MIB),
                    gain(1_000, 5 * MIB)
                ],
                &mut super::Newton::default()
            ),
            [90 * MIB, 0, 5 * MIB, 5 * MIB]
        );
        // Gets come: the page cache saves the most a byte and the kernel's share the least, which
        // gives at most 10% of its own.
        assert_eq!(
            super::tune4(
                m,
                [55 * MIB, 0, 5 * MIB, 40 * MIB],
                m,
                [gain(10_000, MIB), gain(0, 1), gain(5, MIB), gain(1, MIB)],
                &mut super::Newton::default()
            ),
            [59 * MIB, 0, 5 * MIB, 36 * MIB]
        );
        // A budget that fell: the kernel's share keeps no more than write memory and records
        // leave, and the page cache what is left after it.
        assert_eq!(
            super::tune4(
                80 * MIB,
                [10 * MIB, 50 * MIB, 20 * MIB, 20 * MIB],
                80 * MIB,
                [gain(1, 1), gain(1, 1), gain(1, 1), gain(1, 1)],
                &mut super::Newton::default()
            ),
            [0, 50 * MIB, 20 * MIB, 10 * MIB]
        );
    }

    #[test]
    fn the_newton_step_moves_to_where_the_fitted_gains_meet() {
        // The first region saved 90 ns a MiB more at 10 MiB, 80 more at 20 MiB: on that line
        // the gains meet at 100 MiB, 80 MiB on from 20.
        let mut n = super::Newton::default();
        assert_eq!(n.step((0, 2), 10 * MIB, 90), None);
        assert_eq!(n.step((0, 2), 20 * MIB, 80), Some(80 * 1_048_576));
        // Another pair starts over.
        assert_eq!(n.step((1, 2), 20 * MIB, 80), None);
        // Returns that grow with memory give no Newton step: the fixed step is taken.
        assert_eq!(n.step((1, 2), 30 * MIB, 90), None);
        // A third sample keeps the last three; the fourth drops the first.
        let mut n = super::Newton::default();
        for (x, d) in [(1, 0), (10, 90), (20, 80), (30, 70)] {
            n.step((0, 1), x * MIB, d);
        }
        assert_eq!(n.samples.len(), super::TUNE_SAMPLES);
        assert_eq!(n.step((0, 1), 40 * MIB, 60), Some(60 * 1_048_576));
    }

    #[test]
    fn the_tuner_takes_the_newton_step_within_the_donor_bound() {
        let m = 1000 * MIB;
        let mut n = super::Newton::default();
        // Records at 10 MiB saved 2 ns a byte, the page cache 1: the fixed step, 5% of 1000.
        let first = super::tune4(
            m,
            [990 * MIB, 0, 10 * MIB, 0],
            m,
            [gain(990, 990), gain(0, 1), gain(20, 10), gain(0, 1)],
            &mut n,
        );
        assert_eq!(first, [940 * MIB, 0, 60 * MIB, 0]);
        // At 60 MiB records saved 1.5 a byte: the line meets the cache's 1 at 110 MiB, 50 on.
        let second = super::tune4(
            m,
            first,
            m,
            [gain(940, 940), gain(0, 1), gain(90, 60), gain(0, 1)],
            &mut n,
        );
        assert_eq!(second, [890 * MIB, 0, 110 * MIB, 0]);
        // The page cache saved 1001 ns a MiB more at 99 MiB and 1000 more at 100: the line
        // meets at 1100 MiB, past the records' 10%, so the step is 90 MiB.
        let mut n = super::Newton::default();
        n.step((0, 2), 99 * MIB, 1001);
        let next = super::tune4(
            m,
            [100 * MIB, 0, 900 * MIB, 0],
            m,
            [gain(1000, MIB), gain(0, 1), gain(0, MIB), gain(0, 1)],
            &mut n,
        );
        assert_eq!(next, [190 * MIB, 0, 810 * MIB, 0]);
    }

    #[test]
    fn write_memory_never_passes_a_cycles_writes() {
        let m = 100 * MIB;
        // Write wins, but the last cycle wrote 3 MiB: a longer queue spares no wait.
        assert_eq!(tune(m, 0, 3 * MIB, gain(0, 1), gain(1, 1)), 3 * MIB);
        // A cycle that wrote less than the share brings it down at once.
        assert_eq!(tune(m, 50 * MIB, 8 * MIB, gain(0, 1), gain(0, 1)), 8 * MIB);
    }

    #[test]
    fn gains_compare_exactly_at_the_extremes() {
        let m = 1 << 40;
        // u64::MAX ns over two bytes against u64::MAX - 1 over one: products past u64 compared
        // in u128, never divided or overflowed; write saved slightly less a byte.
        assert_eq!(
            tune(m, m / 2, m, gain(u64::MAX - 1, 1), gain(u64::MAX, 2)),
            m / 2 - m / 20
        );
        // And exactly equal a byte across the extremes: no change.
        assert_eq!(
            tune(m, m / 2, m, gain(1, 1), gain(u64::MAX, usize::MAX)),
            m / 2
        );
    }
}

// slates: `room_seats` tests the left-out `ranges` and stays upstream (vendor/mantle/README.md, local change 2).

#[cfg(test)]
mod grant_tests {
    //! The budget's grant charges each cache's share what the cache's index and ghost take now,
    //! so an index that grew lowers its cache's limit: a region a grant leaves above its limit
    //! is trimming, and the regions hold more than the budget only while one trims down.
    use super::*;
    use hyper_block::buf::Alignment;
    use hyper_block::file::{CachingRequest, DeviceFile};

    const STORE: Config = Config {
        page_size: 4096,
        extent_pages: 8,
        max_extents: 1 << 16,
    };
    const TRUNK: TrunkConfig = TrunkConfig {
        fanout: 3,
        leaf_entries: 96,
    };
    const MEM: usize = 8 * 1024;

    /// Records taken at the record cache's limit evict its head pages into its ghost, which
    /// grows: after each, a grant, and whenever the grant leaves the record cache above its
    /// limit, the record cache trims and the budget's check sees it trimming.
    #[test]
    fn a_cache_whose_index_grew_past_its_limit_trims_down_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let file = DeviceFile::open(
            &path,
            true,
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
        )
        .unwrap();
        let mut db = ShardDb::create(file, STORE, MEM, TRUNK).unwrap();
        db.set_memory(512 * STORE.page_size).unwrap();
        let value = [7u8; 100];
        let (mut over_seen, mut index_grew) = (0u32, false);
        let index_first = db.index_bytes().1;
        for k in 0..20_000u64 {
            let key = format!("k{k:08}").into_bytes();
            let hash = crate::branch::filter::hash(&key);
            db.records.as_mut().unwrap().insert(&key, hash, &value);
            db.grant();
            index_grew |= db.index_bytes().1 > index_first;
            let over = db.records.as_ref().unwrap().over();
            if over > 0 {
                over_seen += 1;
                assert!(
                    db.trim_records > 0 && db.trimming(),
                    "key {k}: {over} pages over, no trim"
                );
                // The trim the next operations make, all of it at once.
                while db.trim() {}
                assert_eq!(db.records.as_ref().unwrap().over(), 0, "key {k}");
            }
        }
        assert!(index_grew, "the record cache's index never grew");
        assert!(
            over_seen > 0,
            "no grant left the record cache above its limit"
        );
    }
}

#[cfg(test)]
mod kernel_share_tests {
    //! The kernel's share is the budget's last claim on what it holds (docs/research/65 §8):
    //! when the budget falls to what the regions cannot give back, the share gives way, so the
    //! regions, the kept memtables and the share hold no more than the budget except while a
    //! cache trims down to its share.
    use super::*;
    use hyper_block::buf::Alignment;
    use hyper_block::file::{CachingRequest, DeviceFile};
    use std::sync::atomic::{AtomicU64, Ordering};

    const STORE: Config = Config {
        page_size: 4096,
        extent_pages: 8,
        max_extents: 1 << 16,
    };
    const TRUNK: TrunkConfig = TrunkConfig {
        fanout: 4,
        leaf_entries: 128,
    };
    const MEM: usize = 8 * 1024;
    const BOUND: usize = 64 << 20;
    /// The machine's room as the test sets it, read by [`free`] alone.
    static FREE: AtomicU64 = AtomicU64::new(1 << 40);

    fn free() -> Option<u64> {
        Some(FREE.load(Ordering::Relaxed))
    }

    fn within(db: &ShardDb<DeviceFile>) -> bool {
        let (cache, write, records) = db.memory_held();
        let held = cache
            .saturating_add(write)
            .saturating_add(records)
            .saturating_add(db.kept_held())
            .saturating_add(db.kernel_share);
        db.trimming() || db.memory.is_some_and(|b| held <= b)
    }

    #[test]
    fn the_kernels_share_gives_way_to_what_the_regions_cannot_give_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = DeviceFile::open(
            &dir.path().join("store"),
            true,
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
        )
        .unwrap();
        let mut db = ShardDb::create(file, STORE, MEM, TRUNK).unwrap();
        db.follow(BOUND, 1, free).unwrap();
        let mut value = Vec::new();
        for k in 0..20_000u64 {
            db.put(format!("k{k:08}").as_bytes(), &[7u8; 100]).unwrap();
        }
        // Gets of keys long since packed: from the trunk, into the record cache.
        for k in 0..20_000u64 {
            assert!(
                db.get(format!("k{k:08}").as_bytes(), &mut value).unwrap(),
                "key {k}"
            );
        }
        // Half the budget left to the kernel, as tuning steps in a fill would leave it.
        db.kernel_share = BOUND / 2;
        db.partition_memory();
        assert_eq!(db.kernel_share, BOUND / 2);
        while db.trim() {}
        assert!(within(&db), "a share of half the budget");
        // The record cache's index grew past its share since the share was set, as the gets that
        // fill it grow it between grants.
        let records_index = db.index_bytes().1;
        assert!(records_index > 0, "the record cache took no record");
        db.records_share = records_index / 2;
        // The machine runs short: the budget falls to what the regions cannot give back, and the
        // share gives way to them.
        FREE.store(0, Ordering::Relaxed);
        db.look_machine();
        let budget = db.memory.unwrap();
        assert!(budget < BOUND / 2, "the budget {budget} did not fall");
        assert!(
            db.kernel_share <= budget.saturating_sub(db.floor_held()),
            "a share of {} past the budget {budget} less its floor {}: held {:?} index {:?} shares cache {} write {} records {} reserved {} kept {}",
            db.kernel_share,
            db.floor_held(),
            db.memory_held(),
            db.index_bytes(),
            db.cache_share,
            db.write_share,
            db.records_share,
            db.write_reserved,
            db.kept_held()
        );
        while db.trim() {}
        assert!(
            within(&db),
            "the budget fell: budget {:?} held {:?} kept {} kernel {} index {:?} shares cache {} records {} trimming {}",
            db.memory,
            db.memory_held(),
            db.kept_held(),
            db.kernel_share,
            db.index_bytes(),
            db.cache_share,
            db.records_share,
            db.trimming()
        );
    }
}

#[cfg(test)]
mod look_pacing_tests {
    //! A budget that follows the machine looks at it once a cycle's worth of work has passed since
    //! the last look, scans and the trunk's merged entries counted together, and no operation reads
    //! the clock for it (`ShardDb::look_when_due`).
    use super::*;
    use hyper_block::buf::Alignment;
    use hyper_block::file::{CachingRequest, DeviceFile};

    const STORE: Config = Config {
        page_size: 4096,
        extent_pages: 8,
        max_extents: 1 << 16,
    };
    const TRUNK: TrunkConfig = TrunkConfig {
        fanout: 3,
        leaf_entries: 96,
    };
    const MEM: usize = 8 * 1024;
    const BOUND: usize = 2048 * 4096;

    fn room() -> Option<u64> {
        Some(1 << 40)
    }

    #[test]
    fn a_followed_budget_looks_once_a_cycles_worth_of_scans_has_passed() {
        let dir = tempfile::tempdir().unwrap();
        let file = DeviceFile::open(
            &dir.path().join("store"),
            true,
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
        )
        .unwrap();
        let mut db = ShardDb::create(file, STORE, MEM, TRUNK).unwrap();
        db.follow(BOUND, 1, room).unwrap();
        for k in 0..20_000u64 {
            db.put(format!("k{k:08}").as_bytes(), &[7u8; 100]).unwrap();
        }
        // Nothing left to merge, so only the scans count from here.
        db.maintain(u64::MAX).unwrap();
        let cycle = db.cycle_ops();
        assert!(cycle > 1 && cycle < u64::MAX, "no cycle measured: {cycle}");
        db.look_machine();
        let looks = db.flush_stats.looks;
        let merged = db.trunk.merged();
        let (mut rows, mut next) = (crate::rows::Rows::new(), Vec::new());
        for n in 1..cycle {
            rows.clear();
            db.scan(format!("k{n:08}").as_bytes(), None, 4, &mut rows, &mut next)
                .unwrap();
            assert_eq!(
                db.flush_stats.looks, looks,
                "a look after {n} scans of {cycle}"
            );
        }
        rows.clear();
        db.scan(b"k", None, 4, &mut rows, &mut next).unwrap();
        assert_eq!(db.trunk.merged(), merged, "the scans merged entries");
        assert_eq!(
            db.flush_stats.looks,
            looks + 1,
            "no look after {cycle} scans"
        );
    }
}

#[cfg(test)]
mod follow_step_tests {
    //! A budget that follows the machine moves by a tuning step at least (research/36), so the
    //! moment between the shard's account and the machine's reading moves no memory; the machine
    //! needing memory back moves it at once (docs/research/65 §9; the rule alone,
    //! `follow_step`, in the tuner's tests).
    use super::*;
    use hyper_block::buf::Alignment;
    use hyper_block::file::{CachingRequest, DeviceFile};
    use std::sync::atomic::{AtomicU64, Ordering};

    const STORE: Config = Config {
        page_size: 4096,
        extent_pages: 8,
        max_extents: 1 << 16,
    };
    const TRUNK: TrunkConfig = TrunkConfig {
        fanout: 4,
        leaf_entries: 128,
    };
    const MEM: usize = 8 * 1024;
    const BOUND: usize = 64 << 20;
    static FREE: AtomicU64 = AtomicU64::new(0);

    fn free() -> Option<u64> {
        Some(FREE.load(Ordering::Relaxed))
    }

    /// A look at the machine with the room that sets the budget's target to `target`, as the
    /// shard holds and has seen outside memory grow before the look: the budget it leaves, and
    /// how much the outside memory the look itself saw grew past what the room assumed. A room is
    /// never below none, so no target lies below what the shard holds less that growth.
    fn look(db: &mut ShardDb<DeviceFile>, target: usize) -> (usize, usize) {
        let held = db.regions_held().saturating_add(db.kept_held());
        let grew = db.follow.as_ref().unwrap().grew_most;
        let room = (target + grew)
            .checked_sub(held)
            .expect("a target below what the shard holds less what grew outside it");
        FREE.store(u64::try_from(room).unwrap(), Ordering::Relaxed);
        db.look_machine();
        let drift = db.follow.as_ref().unwrap().grew_most - grew;
        (db.memory.unwrap(), drift)
    }

    #[test]
    fn a_budget_that_follows_the_machine_moves_by_a_tuning_step_at_least() {
        let dir = tempfile::tempdir().unwrap();
        let file = DeviceFile::open(
            &dir.path().join("store"),
            true,
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
        )
        .unwrap();
        let mut db = ShardDb::create(file, STORE, MEM, TRUNK).unwrap();
        FREE.store(1 << 40, Ordering::Relaxed);
        db.follow(BOUND, 1, free).unwrap();
        // Values whose pages, read back, hold twice the margin below: the fall has them to trim.
        for k in 0..5_000u64 {
            db.put(format!("k{k:08}").as_bytes(), &[7u8; 400]).unwrap();
        }
        // The process's memory outside the shard's account may grow between two looks by what a
        // look allocates: a mebibyte past a step either way keeps every target clear of the
        // step's edge.
        let margin = 1 << 20;
        let start = BOUND / 2;
        let held = db.regions_held().saturating_add(db.kept_held());
        assert!(start > held, "the shard holds {held}, past half its bound");
        let (set, drift) = look(&mut db, start);
        assert_eq!(set + drift, start, "a move from the bound to half of it");
        let step = set * TUNE_STEP_PERCENT / 100;
        // Within a step either way: the budget stays.
        assert_eq!(look(&mut db, set + step - margin).0, set);
        assert_eq!(look(&mut db, set - step + margin).0, set);
        // Past a step: it moves to its target.
        let (up, drift) = look(&mut db, set + step + margin);
        assert_eq!(up + drift, set + step + margin);
        let step = up * TUNE_STEP_PERCENT / 100;
        let (down, drift) = look(&mut db, up - step - margin);
        assert_eq!(down + drift, up - step - margin);
        // The machine needing memory back, its target below what the shard holds: the budget falls
        // below it at once. A room is never below none (`port::memory::room_now`), so only what
        // grew outside the shard's account between two looks takes the target below what the
        // shard holds; the test states that growth, which a platform with no reading of the
        // process's resident memory (Windows) never sees, and which elsewhere was whatever the
        // process's other allocations happened to be. Every key packed first, then read, fills
        // the caches, so the fall has pages to trim: gets of keys whose packing had not landed
        // read the memtables and filled nothing, with the process's other tests at work.
        db.flush().unwrap();
        let mut value = Vec::new();
        for k in 0..5_000u64 {
            db.get(format!("k{k:08}").as_bytes(), &mut value).unwrap();
        }
        let held = db.regions_held().saturating_add(db.kept_held());
        assert!(
            held > db.floor_held() + margin,
            "the shard holds {held}, no more than it cannot give back, {}, its budget {:?}",
            db.floor_held(),
            db.memory
        );
        let follow = db.follow.as_mut().unwrap();
        follow.grew_most = follow.grew_most.max(margin);
        let (fell, _) = look(&mut db, held - margin);
        assert!(
            fell < held,
            "the budget stayed at {fell}, the shard holding {held}"
        );
    }
}

#[cfg(test)]
mod frozen_tests {
    //! Frozen memtables out of order and through failure, live: the host's own workers and the
    //! overlap the shard measures, a stall or a failure armed on the worker a packing went to.
    //! The packing whose writes stall stays frozen and every read stays exact; a younger packing
    //! another worker takes comes back behind it, and on a host whose one worker is the stalled
    //! one it waits for that worker; released, the branches enter the trunk oldest first; a
    //! worker's failure is kept, typed and fenced, never dropping what the memtables hold; and
    //! the store reopens at its last checkpoint.
    use super::*;
    use hyper_block::DiskError;
    use hyper_block::buf::Alignment;
    use hyper_block::file::{CachingRequest, DeviceFile};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex, MutexGuard};

    /// One test's gates, statics of its own so tests running at once share none: the worker
    /// whose writes stall (`usize::MAX` names none), whether they stall and whether one waits
    /// now, whether that worker's next write fails, and the workers opened so far, each
    /// numbered as the pool seats it (seats fill in order, and none empties during a test).
    struct Gates {
        worker: AtomicUsize,
        state: Mutex<Stall>,
        changed: Condvar,
        fail: AtomicBool,
        fail_other: AtomicUsize,
        opened: AtomicUsize,
    }

    struct Stall {
        held: bool,
        waiting: bool,
    }

    impl Gates {
        const fn new() -> Self {
            Self {
                worker: AtomicUsize::new(usize::MAX),
                state: Mutex::new(Stall {
                    held: false,
                    waiting: false,
                }),
                changed: Condvar::new(),
                fail: AtomicBool::new(false),
                fail_other: AtomicUsize::new(usize::MAX),
                opened: AtomicUsize::new(0),
            }
        }

        fn state(&self) -> MutexGuard<'_, Stall> {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }

        /// Stalls worker `worker`'s writes, and fails the first after the stall when `fail`.
        fn arm(&self, worker: usize, fail: bool) {
            self.fail.store(fail, Ordering::SeqCst);
            self.state().held = true;
            self.worker.store(worker, Ordering::SeqCst);
        }

        /// Waits until the stalled worker waits in a write; past the failure guard, a passing
        /// run never reaches, it returns false.
        fn until_waiting(&self) -> bool {
            let deadline = std::time::Instant::now() + WAIT;
            let mut s = self.state();
            while !s.waiting {
                let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    return false;
                };
                s = self
                    .changed
                    .wait_timeout(s, left)
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0;
            }
            true
        }

        fn waited(&self) -> bool {
            self.state().waiting
        }

        fn release(&self) {
            self.state().held = false;
            self.changed.notify_all();
        }
    }

    /// A file a worker writes through, numbered as the pool seats it, its writes gated by its
    /// test's [`Gates`]; the shard's own file has none.
    struct Held {
        file: DeviceFile,
        worker: usize,
        gates: Option<&'static Gates>,
    }

    impl BlockFile for Held {
        fn alignment(&self) -> Alignment {
            self.file.alignment()
        }
        fn len(&self) -> Result<u64, DiskError> {
            self.file.len()
        }
        fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<(), DiskError> {
            self.file.read_exact_at(buf, offset)
        }
        fn write_all_at(&self, buf: &[u8], offset: u64) -> Result<(), DiskError> {
            if let Some(g) = self.gates {
                if g.fail_other.load(Ordering::SeqCst) == self.worker {
                    return Err(DiskError::Io {
                        op: "a test's failed younger write",
                        path: std::path::PathBuf::new(),
                        source: std::io::Error::other("a test's failed younger write"),
                    });
                }
                if g.worker.load(Ordering::SeqCst) == self.worker {
                    let mut s = g.state();
                    while s.held {
                        s.waiting = true;
                        g.changed.notify_all();
                        s = g
                            .changed
                            .wait(s)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                    drop(s);
                    // One failure an arming: taken and cleared at once.
                    if g.fail.swap(false, Ordering::SeqCst) {
                        return Err(DiskError::Io {
                            op: "a test's failed write",
                            path: std::path::PathBuf::new(),
                            source: std::io::Error::other("a test's failed write"),
                        });
                    }
                }
            }
            self.file.write_all_at(buf, offset)
        }
        fn sync_data(&self) -> Result<(), DiskError> {
            self.file.sync_data()
        }
    }

    /// Releases its gates when dropped: a failed assertion while a worker stalls must not leave
    /// the pool's drop joining a worker that waits forever. Declared after the shard, it drops
    /// before the shard's pool does.
    struct Open(&'static Gates);

    impl Drop for Open {
        fn drop(&mut self) {
            self.0.fail.store(false, Ordering::SeqCst);
            self.0.fail_other.store(usize::MAX, Ordering::SeqCst);
            self.0.release();
        }
    }

    fn open(path: &std::path::Path, create: bool) -> DeviceFile {
        DeviceFile::open(
            path,
            create,
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
        )
        .unwrap()
    }

    fn plain(path: &std::path::Path, create: bool) -> Held {
        Held {
            file: open(path, create),
            worker: usize::MAX,
            gates: None,
        }
    }

    /// The workers' files, each numbered as the pool seats it and gated by `gates`.
    fn gated(
        path: &std::path::Path,
        gates: &'static Gates,
    ) -> impl FnMut() -> Result<Held, Error> + Send + 'static {
        let path = path.to_path_buf();
        move || {
            Ok(Held {
                file: open(&path, false),
                worker: gates.opened.fetch_add(1, Ordering::SeqCst),
                gates: Some(gates),
            })
        }
    }

    const STORE: Config = Config {
        page_size: 4096,
        extent_pages: 8,
        max_extents: 1 << 16,
    };
    const TRUNK: TrunkConfig = TrunkConfig {
        fanout: 3,
        leaf_entries: 96,
    };
    const MEM: usize = 4 * 1024;
    /// The failure guard of every wait for a fact, the native worker fixtures'
    /// (pool_lifecycle.rs): a passing run never waits for it, and elapsed time never counts as
    /// the fact.
    const WAIT: std::time::Duration = std::time::Duration::from_secs(5);

    fn key(k: u64) -> Vec<u8> {
        format!("k{:05}", k % 700).into_bytes()
    }

    fn check(db: &mut ShardDb<Held>, oracle: &BTreeMap<Vec<u8>, Vec<u8>>) {
        let mut v = Vec::new();
        for k in 0..700u64 {
            let kk = key(k);
            let found = db.get(&kk, &mut v).unwrap();
            match oracle.get(&kk) {
                Some(want) => assert!(found && &v == want, "key {k}"),
                None => assert!(!found, "key {k} reads a value it does not hold"),
            }
        }
        scan_exact(db, oracle);
    }

    fn scan_exact(db: &mut ShardDb<Held>, oracle: &BTreeMap<Vec<u8>, Vec<u8>>) {
        let mut rows = Rows::new();
        let mut next = Vec::new();
        assert!(
            !db.scan(b"", None, usize::MAX, &mut rows, &mut next)
                .unwrap()
        );
        let got: Vec<(Vec<u8>, Vec<u8>)> =
            rows.iter().map(|(k, v)| (k.to_vec(), v.to_vec())).collect();
        let want: Vec<(Vec<u8>, Vec<u8>)> =
            oracle.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        assert_eq!(got, want);
    }

    fn put_or_delete(db: &mut ShardDb<Held>, oracle: &mut BTreeMap<Vec<u8>, Vec<u8>>, i: u64) {
        let k = key(i.wrapping_mul(2_654_435_761));
        if i.is_multiple_of(7) {
            db.delete(&k).unwrap();
            oracle.remove(&k);
        } else {
            let v = format!("v{i}").into_bytes();
            db.put(&k, &v).unwrap();
            oracle.insert(k, v);
        }
    }

    type Put = fn(&mut ShardDb<Held>, &mut BTreeMap<Vec<u8>, Vec<u8>>, u64);

    /// Puts until the shard has measured a fill and a packing, so the overlap it lets stay
    /// frozen is its own: by the second rotation, which, with no overlap measured yet, waits for
    /// the first packing a worker took and so measures it.
    fn warm(
        db: &mut ShardDb<Held>,
        oracle: &mut BTreeMap<Vec<u8>, Vec<u8>>,
        i: &mut u64,
        put: Put,
    ) {
        let rotations = db.flush_stats.rotations;
        while db.pack_ns == 0 || db.fill_ns == 0 {
            assert!(
                db.flush_stats.rotations < rotations + 2,
                "a second rotation measured no packing"
            );
            put(db, oracle, *i);
            *i += 1;
        }
    }

    /// Drains every packing and the trunk's maintenance, so every worker is free and the next
    /// packing goes to the first seat; stalls that seat's writes, failing the first after the
    /// stall when `fail`; puts through the rotation that hands it the next memtable, and waits
    /// until it waits in a write. Returns that worker.
    fn stall_oldest(
        db: &mut ShardDb<Held>,
        oracle: &mut BTreeMap<Vec<u8>, Vec<u8>>,
        i: &mut u64,
        put: Put,
        gates: &'static Gates,
        fail: bool,
    ) -> usize {
        db.flush().unwrap();
        assert!(db.frozen.is_empty() && db.packing.is_none());
        let worker = 0;
        gates.arm(worker, fail);
        let rotations = db.flush_stats.rotations;
        while db.flush_stats.rotations == rotations {
            put(db, oracle, *i);
            *i += 1;
        }
        assert!(
            gates.until_waiting(),
            "worker {worker}'s write: not begun within the failure guard; frozen on {:?}, \
             packing held for a seat {:?}, {} workers opened",
            db.frozen
                .iter()
                .map(|f| (f.ticket.map(|t| t.worker), f.ready()))
                .collect::<Vec<_>>(),
            db.packing.as_ref().map(|p| p.sort.is_some()),
            gates.opened.load(Ordering::SeqCst)
        );
        assert!(
            db.frozen
                .front()
                .is_some_and(|f| f.ticket.is_some_and(|t| t.worker == worker) && !f.ready()),
            "the stalled packing is the oldest frozen"
        );
        worker
    }

    /// Puts through the next rotation: a free worker, when the host has one, takes the younger
    /// memtable and its result comes back behind the stalled one's, waited for; on a host whose
    /// workers are all busy, the stalled one's among them, it waits for a worker.
    fn younger_beside(
        db: &mut ShardDb<Held>,
        oracle: &mut BTreeMap<Vec<u8>, Vec<u8>>,
        i: &mut u64,
        put: Put,
    ) {
        let rotations = db.flush_stats.rotations;
        while db.flush_stats.rotations == rotations {
            put(db, oracle, *i);
            *i += 1;
        }
        // The younger's result, taken as it comes, without a blocking wait: one taken already
        // (a rotation takes what is in) leaves only the stalled packing's out, and a blocking
        // take would wait on the stall the test releases after this (CI linux-x86_64,
        // 2026-10-15: younger_beside held in Pool::take while the other worker sat idle).
        let deadline = std::time::Instant::now() + WAIT;
        while db.frozen.get(1).is_some_and(|f| f.back.is_none()) {
            assert!(
                std::time::Instant::now() < deadline,
                "a younger packing's result: not back within the failure guard"
            );
            db.take_packs(false).unwrap();
            std::thread::yield_now();
        }
        match db.frozen.get(1) {
            Some(younger) => assert!(
                younger.back.is_some(),
                "a younger packing's result did not come back behind the stalled one"
            ),
            None => {
                assert!(
                    db.packing.as_ref().is_some_and(|p| p.sort.is_some()),
                    "a younger packing neither came back nor waits for a worker"
                );
                assert!(
                    !db.trunk
                        .pool_mut()
                        .unwrap()
                        .can_take(&mut db.store, true)
                        .unwrap(),
                    "a younger packing waits while a worker is free"
                );
            }
        }
    }

    static GATES_A: Gates = Gates::new();

    #[test]
    fn a_stalled_packing_holds_no_younger_one_back_and_retires_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let mut db = ShardDb::create(plain(&path, true), STORE, MEM, TRUNK).unwrap();
        let _open = Open(&GATES_A);
        db.set_workers(gated(&path, &GATES_A)).unwrap();
        let mut oracle = BTreeMap::new();
        let mut i = 0u64;
        warm(&mut db, &mut oracle, &mut i, put_or_delete);
        check(&mut db, &oracle);
        stall_oldest(&mut db, &mut oracle, &mut i, put_or_delete, &GATES_A, false);
        younger_beside(&mut db, &mut oracle, &mut i, put_or_delete);
        check(&mut db, &oracle);
        // Released: every frozen branch enters the trunk, oldest first.
        GATES_A.release();
        db.drain_frozen().unwrap();
        assert!(db.frozen.is_empty());
        assert!(GATES_A.waited());
        check(&mut db, &oracle);
        // Puts on, through `fanout` rotations, at the overlap the shard measures.
        let rotations = db.flush_stats.rotations;
        let more = u64::try_from(TRUNK.fanout).unwrap();
        while db.flush_stats.rotations < rotations + more {
            put_or_delete(&mut db, &mut oracle, i);
            i += 1;
        }
        check(&mut db, &oracle);
        db.checkpoint(i).unwrap();
        check(&mut db, &oracle);
        let (file, landed) = crate::store::cold_file(db.into_file());
        landed.unwrap();
        drop(file);
        let (mut db, applied) = ShardDb::open(plain(&path, false), STORE, MEM, TRUNK).unwrap();
        assert_eq!(applied, i);
        check(&mut db, &oracle);
        db.check_references().unwrap();
    }

    static GATES_B: Gates = Gates::new();

    #[test]
    fn a_failed_packing_keeps_entries_and_reports_the_worker_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let mut db = ShardDb::create(plain(&path, true), STORE, MEM, TRUNK).unwrap();
        let _open = Open(&GATES_B);
        let mut oracle = BTreeMap::new();
        db.put(b"durable", b"before worker failure").unwrap();
        oracle.insert(b"durable".to_vec(), b"before worker failure".to_vec());
        db.checkpoint(1).unwrap();
        let durable = oracle.clone();
        db.set_workers(gated(&path, &GATES_B)).unwrap();
        let mut i = 0u64;
        warm(&mut db, &mut oracle, &mut i, put_or_delete);
        // A real worker failure is retained, with no owner-thread repacking.
        stall_oldest(&mut db, &mut oracle, &mut i, put_or_delete, &GATES_B, true);
        younger_beside(&mut db, &mut oracle, &mut i, put_or_delete);
        GATES_B.release();
        assert!(matches!(db.drain_frozen(), Err(Error::Io { .. })));
        assert!(matches!(db.drain_frozen(), Err(Error::Io { .. })));
        check(&mut db, &oracle);
        assert!(matches!(
            db.put(b"after", b"refused"),
            Err(Error::Io { .. })
        ));
        assert!(matches!(db.delete(b"durable"), Err(Error::Io { .. })));
        check(&mut db, &oracle);
        let (file, retired) = crate::store::cold_file(db.into_file());
        assert!(matches!(retired, Err(Error::Io { .. })));
        drop(file);
        let (mut db, applied) = ShardDb::open(plain(&path, false), STORE, MEM, TRUNK).unwrap();
        assert_eq!(applied, 1);
        check(&mut db, &durable);
        db.check_references().unwrap();
    }

    static GATES_C: Gates = Gates::new();

    /// Do: stall the oldest frozen worker while a younger worker fails with an I/O error first,
    /// release the older worker, flush, check references, put, and flush again.
    /// Expect: flush answers the I/O failure only after draining the older worker and releasing
    /// its grant and top-ups, every extent stays named once, later puts are refused with the
    /// failure, and every entry stays readable (A-946 R26 b2).
    #[test]
    fn a_younger_workers_failure_drains_the_older_and_names_every_extent() {
        if Pool::cores() < 2 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let mut db = ShardDb::create(plain(&path, true), STORE, MEM, TRUNK).unwrap();
        let _open = Open(&GATES_C);
        let mut oracle = BTreeMap::new();
        db.set_workers(gated(&path, &GATES_C)).unwrap();
        let mut i = 0u64;
        warm(&mut db, &mut oracle, &mut i, put_or_delete);
        stall_oldest(&mut db, &mut oracle, &mut i, put_or_delete, &GATES_C, false);
        GATES_C.fail_other.store(1, Ordering::SeqCst);
        let rotations = db.flush_stats.rotations;
        while db.flush_stats.rotations == rotations {
            put_or_delete(&mut db, &mut oracle, i);
            i += 1;
        }
        assert!(db.frozen.len() >= 2, "two frozen memtables out at once");
        // Pull the younger worker's Done(Err(Io)) into the pool's undelivered queue while the
        // older worker is still stalled so flush() is guaranteed to see the younger failure first.
        let deadline = std::time::Instant::now() + WAIT;
        while !db
            .trunk
            .pool_mut()
            .unwrap()
            .poll_one(&mut db.store)
            .unwrap()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "younger worker failure did not arrive within the failure guard"
            );
            std::thread::yield_now();
        }
        assert!(db.frozen.front().is_some_and(Frozen::out));
        GATES_C.release();
        let flushed = db.flush();
        assert!(matches!(flushed, Err(Error::Io { .. })), "{flushed:?}");
        assert!(!db.frozen.iter().any(Frozen::out));
        db.check_references().unwrap();
        check(&mut db, &oracle);
        assert!(matches!(
            db.put(b"after", b"refused"),
            Err(Error::Io { .. })
        ));
        let flushed_again = db.flush();
        assert!(
            matches!(flushed_again, Err(Error::Io { .. })),
            "{flushed_again:?}"
        );
        db.check_references().unwrap();
    }

    /// The cap rounds the measured overlap up: a packing that lasts any part of a fill reaches the
    /// rotation that freezes it, so one a little shorter than a fill may still be out there; with
    /// no workers, or no fill measured, none ([`ShardDb::frozen_most`]).
    #[test]
    fn the_frozen_cap_rounds_the_measured_overlap_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let mut db = ShardDb::create(plain(&path, true), STORE, MEM, TRUNK).unwrap();
        db.fill_ns = 1_000;
        db.pack_ns = 999;
        assert_eq!(db.frozen_most(), 0, "no workers, none");
        let p = path.clone();
        db.set_workers(move || Ok(plain(&p, false))).unwrap();
        for (pack_ns, most) in [
            (0u64, 0usize),
            (1, 1),
            (999, 1),
            (1_000, 1),
            (1_001, 2),
            (2_500, 3),
        ] {
            db.pack_ns = pack_ns;
            assert_eq!(
                db.frozen_most(),
                most.min(Pool::cores()),
                "a packing of {pack_ns} ns against a fill of 1000 ns"
            );
        }
        db.fill_ns = 0;
        db.pack_ns = 5_000;
        assert_eq!(db.frozen_most(), 0, "no fill measured, none");
    }
}

#[cfg(test)]
mod batch_tests {
    //! A batch prepared, then committed or given back (`ShardDb::prepare_batch`, A-946 R20):
    //! every row of a committed batch reads as written, over every older source, whether it went
    //! into the memtable's room or into a branch of its own; a batch given back leaves the rows
    //! and the store's extents as they were.
    use super::*;
    use hyper_block::buf::Alignment;
    use hyper_block::file::{CachingRequest, DeviceFile};

    const STORE: Config = Config {
        page_size: 4096,
        extent_pages: 8,
        max_extents: 1 << 16,
    };
    const TRUNK: TrunkConfig = TrunkConfig {
        fanout: 3,
        leaf_entries: 96,
    };
    const MEM: usize = 8 * 1024;

    fn engine(dir: &std::path::Path) -> ShardDb<DeviceFile> {
        let file = DeviceFile::open(
            &dir.join("store"),
            true,
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
        )
        .unwrap();
        ShardDb::create(file, STORE, MEM, TRUNK).unwrap()
    }

    fn key(index: u64) -> Vec<u8> {
        format!("k{index:08}").into_bytes()
    }

    fn rows(db: &mut ShardDb<DeviceFile>) -> BTreeMap<Vec<u8>, Vec<u8>> {
        let (mut from, mut next, mut page) = (Vec::new(), Vec::new(), Rows::new());
        let mut all = BTreeMap::new();
        loop {
            page.clear();
            let more = db.scan(&from, None, 64, &mut page, &mut next).unwrap();
            for (k, v) in page.iter() {
                all.insert(k.to_vec(), v.to_vec());
            }
            if !more {
                return all;
            }
            std::mem::swap(&mut from, &mut next);
        }
    }

    /// 50 rows held as `old`, and a batch over them: every third of them deleted, every other
    /// even one overwritten, and `added` new rows.
    fn held_and_batch(
        db: &mut ShardDb<DeviceFile>,
        added: u64,
    ) -> (
        BTreeMap<Vec<u8>, Vec<u8>>,
        BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    ) {
        let mut held = BTreeMap::new();
        for index in 0..50 {
            db.put(&key(index), b"old").unwrap();
            held.insert(key(index), b"old".to_vec());
        }
        let mut writes = BTreeMap::new();
        for index in 0..50 + added {
            let write = if index < 50 && index % 3 == 0 {
                None
            } else if index >= 50 || index % 2 == 0 {
                Some(format!("new-value-{index:08}").into_bytes())
            } else {
                continue;
            };
            writes.insert(key(index), write);
        }
        (held, writes)
    }

    /// Every key of `writes` read by a get as `writes` names it: its value, or none.
    fn gets_read(db: &mut ShardDb<DeviceFile>, writes: &BTreeMap<Vec<u8>, Option<Vec<u8>>>) {
        let mut value = Vec::new();
        for (k, v) in writes {
            let found = db.get(k, &mut value).unwrap();
            assert_eq!(found.then_some(&value), v.as_ref(), "{k:?}");
        }
    }

    fn applied(
        mut held: BTreeMap<Vec<u8>, Vec<u8>>,
        writes: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    ) -> BTreeMap<Vec<u8>, Vec<u8>> {
        for (k, v) in writes {
            match v {
                Some(v) => held.insert(k.clone(), v.clone()),
                None => held.remove(k),
            };
        }
        held
    }

    /// Do: hold 50 rows, then prepare and commit a batch of a few rows, then one of 400 more
    /// (past one memtable, so packed as a branch of its own).
    /// Expect: after each, every row reads by get and by scan as the oracle says; the store
    /// names each extent it holds once.
    #[test]
    fn a_committed_batch_reads_as_written_over_older_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = engine(dir.path());
        for added in [4u64, 400] {
            let (_, writes) = held_and_batch(&mut db, added);
            let held = rows(&mut db);
            let prepared = db.prepare_batch(&writes).unwrap();
            db.commit_batch(prepared, &writes).unwrap();
            let oracle = applied(held, &writes);
            assert_eq!(rows(&mut db), oracle, "added {added}");
            gets_read(&mut db, &writes);
        }
        db.flush().unwrap();
        db.check_references().unwrap();
    }

    /// The memtable bytes `writes` take, as [`ShardDb::prepare_batch`] counts them.
    fn batch_bytes(writes: &BTreeMap<Vec<u8>, Option<Vec<u8>>>) -> usize {
        writes
            .iter()
            .map(|(k, v)| entry_bytes(k.len(), v.as_ref().map_or(0, Vec::len)).unwrap())
            .sum()
    }

    /// Do: hold 50 rows, then commit a batch past the room the memtable has left but no larger
    /// than a memtable.
    /// Expect: the engine rotates exactly once for it (the count that shows the rotation path
    /// ran), and every row reads as the oracle says.
    #[test]
    fn a_batch_past_the_room_left_rotates_once_and_reads_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = engine(dir.path());
        let (_, mut writes) = held_and_batch(&mut db, 0);
        let room = db.mem.room();
        let mut index = 1_000u64;
        while batch_bytes(&writes) <= room {
            writes.insert(key(index), Some(b"filler-value".to_vec()));
            index += 1;
        }
        assert!(batch_bytes(&writes) <= MEM, "the batch fits a memtable");
        let held = rows(&mut db);
        let before = db.stats().0.rotations;
        let prepared = db.prepare_batch(&writes).unwrap();
        db.commit_batch(prepared, &writes).unwrap();
        assert_eq!(db.stats().0.rotations, before + 1);
        assert_eq!(rows(&mut db), applied(held, &writes));
        gets_read(&mut db, &writes);
    }

    /// Do: hold 50 rows, prepare a batch of 400 more (packed as its own branch), then give it
    /// back.
    /// Expect: the rows read as before, and the store names each extent it holds once: the
    /// branch's extents went back.
    #[test]
    fn an_aborted_batch_leaves_rows_and_extents_as_they_were() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = engine(dir.path());
        let (held, writes) = held_and_batch(&mut db, 400);
        let prepared = db.prepare_batch(&writes).unwrap();
        db.abort_batch(prepared).unwrap();
        assert_eq!(rows(&mut db), held);
        db.flush().unwrap();
        db.check_references().unwrap();
    }

    /// An engine of `max_extents` extents of `extent_pages` pages, its memtable `mem` bytes.
    fn tight_engine(
        dir: &std::path::Path,
        (extent_pages, max_extents): (u32, u64),
        mem: usize,
    ) -> ShardDb<DeviceFile> {
        let file = DeviceFile::open(
            &dir.join("store"),
            true,
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
        )
        .unwrap();
        let config = Config {
            page_size: 4096,
            extent_pages,
            max_extents,
        };
        let trunk = TrunkConfig {
            fanout: 2,
            leaf_entries: 96,
        };
        ShardDb::create(file, config, mem, trunk).unwrap()
    }

    /// `count` puts of `tag`'s keys, each value `bytes` long.
    fn puts(tag: &str, count: u64, bytes: usize) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        (0..count)
            .map(|index| {
                (
                    format!("{tag}-{index:06}").into_bytes(),
                    Some(vec![0x42; bytes]),
                )
            })
            .collect()
    }

    /// Commits batches past a 2 KiB memtable, each a branch of its own, until the store has no
    /// extent left for one: the first refused `LimitExceeded`.
    fn fill_until_refused(db: &mut ShardDb<DeviceFile>) {
        for round in 0..100 {
            let writes = puts(&format!("fill-{round:04}"), 80, 40);
            match db.prepare_batch(&writes) {
                Ok(prepared) => db.commit_batch(prepared, &writes).unwrap(),
                Err(Error::LimitExceeded { .. }) => return,
                Err(error) => panic!("filling the store: {error:?}"),
            }
        }
        panic!("the store never filled");
    }

    fn commit(db: &mut ShardDb<DeviceFile>, writes: &BTreeMap<Vec<u8>, Option<Vec<u8>>>) {
        let prepared = db.prepare_batch(writes).unwrap();
        db.commit_batch(prepared, writes).unwrap();
    }

    /// Do: fill a store of five extents with branches until a batch past the memtable is
    /// refused; commit a small batch into the memtable; then prepare another batch past the
    /// memtable, whose flush must pack the memtable into extents the store has none of.
    /// Expect: the preparation is refused `LimitExceeded`; every row, the small batch's too,
    /// reads by get and scan as before; the store names each extent it holds once (A-946 R21,
    /// the R20 review's p1a: before, the refused flush dropped the memtable's rows).
    #[test]
    fn a_batch_refused_at_its_flush_keeps_the_memtables_rows_and_extents() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = tight_engine(dir.path(), (8, 5), 2048);
        fill_until_refused(&mut db);
        let small = puts("small", 1, 15);
        commit(&mut db, &small);
        let held = rows(&mut db);
        let refused = db.prepare_batch(&puts("refused", 80, 40));
        assert!(
            matches!(refused, Err(Error::LimitExceeded { .. })),
            "{refused:?}"
        );
        assert_eq!(rows(&mut db), held);
        gets_read(&mut db, &small);
        db.check_references().unwrap();
    }

    /// Do: fill a store of five extents with branches until a batch past the memtable is
    /// refused; commit a batch filling most of the memtable, then one past its room (the first
    /// rotated to packing); then prepare a third past the room, whose rotation must finish the
    /// packing into extents the store has none of; then flush.
    /// Expect: the second batch rotated once; the third preparation and the flush are each
    /// refused `LimitExceeded` (the flush packing again with a new builder, not refused for
    /// having none); every row of the first two batches reads as before after each; the store
    /// names each extent it holds once after each (A-946 R21, the R20 review's p1c: before, the
    /// rotation dropped the packing memtable's rows).
    #[test]
    fn a_rotation_refused_finishing_its_packing_keeps_the_packing_rows_and_extents() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = tight_engine(dir.path(), (8, 5), 2048);
        fill_until_refused(&mut db);
        let (first, second) = (puts("m1", 27, 50), puts("m2", 7, 50));
        commit(&mut db, &first);
        let rotations = db.stats().0.rotations;
        commit(&mut db, &second);
        assert_eq!(db.stats().0.rotations, rotations + 1);
        let held = rows(&mut db);
        let refused = db.prepare_batch(&puts("m3", 27, 50));
        assert!(
            matches!(refused, Err(Error::LimitExceeded { .. })),
            "{refused:?}"
        );
        assert_eq!(rows(&mut db), held);
        db.check_references().unwrap();
        let flushed = db.flush();
        assert!(
            matches!(flushed, Err(Error::LimitExceeded { .. })),
            "{flushed:?}"
        );
        assert_eq!(rows(&mut db), held);
        gets_read(&mut db, &first);
        gets_read(&mut db, &second);
        db.check_references().unwrap();
    }

    /// Do: in a store with one extent free (two pages an extent), commit 200 rows into a 32 KiB
    /// memtable, then prepare a batch past the memtable, whose flush packs the 200 rows into the
    /// free extent and is refused the next.
    /// Expect: the preparation is refused `LimitExceeded`; all 200 rows read as before; the store
    /// names each extent it holds once, the one the packing took given back (A-946 R21, the R20
    /// review's p1e: before, it leaked, `CountMismatch`, and the 200 rows were dropped).
    #[test]
    fn a_packing_refused_mid_pack_gives_back_the_extents_it_took() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = tight_engine(dir.path(), (2, 3), 32 * 1024);
        let held_rows = puts("k", 200, 80);
        commit(&mut db, &held_rows);
        let held = rows(&mut db);
        assert_eq!(held.len(), 200);
        let refused = db.prepare_batch(&puts("b", 500, 80));
        assert!(
            matches!(refused, Err(Error::LimitExceeded { .. })),
            "{refused:?}"
        );
        assert_eq!(rows(&mut db), held);
        db.check_references().unwrap();
    }

    /// Do: limit the trunk's resident metadata to 500 bytes; commit one batch past the memtable
    /// (its branch at least that much metadata), then prepare a second.
    /// Expect: the second is refused `LimitExceeded` for the metadata, the rows as the first left
    /// them (A-946 R21, the R20 review's p5: before, the look cached before the first branch
    /// landed admitted the second).
    #[test]
    fn a_batch_after_a_branch_past_the_metadata_limit_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = tight_engine(dir.path(), (8, 1 << 12), 2048);
        let limit = 500;
        db.set_metadata_limit(Some(limit));
        commit(&mut db, &puts("b1", 80, 40));
        let resident = u64::try_from(db.trunk.memory().total()).unwrap();
        assert!(resident >= limit, "{resident}");
        let held = rows(&mut db);
        let refused = db.prepare_batch(&puts("b2", 80, 40));
        assert!(
            matches!(
                refused,
                Err(Error::LimitExceeded {
                    what: "a range's resident metadata",
                    ..
                })
            ),
            "{refused:?}"
        );
        assert_eq!(rows(&mut db), held);
    }

    /// Do: hold a few rows in the memtable, under a metadata limit one byte past what the trunk
    /// holds now; then prepare a batch of puts past a memtable, whose flush puts the held rows'
    /// branch in the trunk.
    /// Expect: the batch is refused `LimitExceeded` for the metadata, after its flush and before
    /// its own branch is packed; every row reads as before, none of the batch's; the store names
    /// each extent it holds once (A-946 R22, the R21 review's nit: before, the look taken before
    /// the flush admitted the batch, and its branch was packed past the limit).
    #[test]
    fn a_batch_whose_flush_crosses_the_metadata_limit_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = tight_engine(dir.path(), (8, 1 << 12), 2048);
        commit(&mut db, &puts("held", 8, 40));
        let resident = u64::try_from(db.trunk.memory().total()).unwrap();
        db.set_metadata_limit(Some(resident + 1));
        let held = rows(&mut db);
        let refused = db.prepare_batch(&puts("past", 80, 40));
        assert!(
            matches!(
                refused,
                Err(Error::LimitExceeded {
                    what: "a range's resident metadata",
                    ..
                })
            ),
            "{refused:?}"
        );
        assert!(u64::try_from(db.trunk.memory().total()).unwrap() > resident);
        assert_eq!(rows(&mut db), held);
        db.check_references().unwrap();
    }

    /// A store of 15 extents of two pages, a 2 KiB memtable and a trunk of fanout 2 with 16-entry
    /// leaves, holding four batches past the memtable, each packed as a branch of its own.
    fn compacting_engine(dir: &std::path::Path) -> ShardDb<DeviceFile> {
        let file = DeviceFile::open(
            &dir.join("store"),
            true,
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
        )
        .unwrap();
        let config = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents: 15,
        };
        let trunk = TrunkConfig {
            fanout: 2,
            leaf_entries: 16,
        };
        let mut db = ShardDb::create(file, config, 2048, trunk).unwrap();
        for round in 0..4u64 {
            let batch = if round % 2 == 0 {
                puts(&format!("r{round:03}"), 60, 80)
            } else {
                puts(&format!("s{round:03}"), 12, 60)
            };
            commit(&mut db, &batch);
        }
        db
    }

    /// Batches of 15 small puts committed, at most `most`, until one is refused: how many were.
    fn small_commits(db: &mut ShardDb<DeviceFile>, most: u64) -> usize {
        (0..most)
            .take_while(|index| {
                let writes = puts(&format!("c{index:02}"), 15, 60);
                db.prepare_batch(&writes)
                    .is_ok_and(|prepared| db.commit_batch(prepared, &writes).is_ok())
            })
            .count()
    }

    /// Deletes `keys` in order until one is refused, then checkpoints: how many deletes were
    /// taken, and what the checkpoint answered.
    fn delete_then_checkpoint(
        db: &mut ShardDb<DeviceFile>,
        keys: &BTreeMap<Vec<u8>, Vec<u8>>,
    ) -> (usize, Result<(), Error>) {
        let deleted = keys.keys().take_while(|key| db.delete(key).is_ok()).count();
        (deleted, db.checkpoint(42))
    }

    /// Do: on a store of 15 extents holding four branches, prepare a fifth batch past the
    /// memtable, whose flush's compaction runs out of extents part-way through the parts it
    /// builds; then commit small batches; and on a twin after the same refusal, delete the rows
    /// until a delete is refused, then checkpoint. Each against a twin never refused.
    /// Expect: the batch is refused `LimitExceeded` with every row as before; the store names
    /// each extent it holds once; all four small batches commit, as on the twin; as many deletes
    /// are taken as on the twin, and the checkpoint answers as it does there (A-946 R22, the R21
    /// review's b1: before, the given-up task's compaction was dropped with the extents its parts
    /// took, `CountMismatch`, and one small batch of four committed).
    #[test]
    fn a_compaction_refused_part_way_gives_back_every_extent_its_parts_took() {
        let dirs = [(); 4].map(|()| tempfile::tempdir().unwrap());
        let [mut control, mut db, mut control_emptied, mut emptied] =
            dirs.each_ref().map(|dir| compacting_engine(dir.path()));
        let held = rows(&mut db);
        let refused = db.prepare_batch(&puts("r004", 60, 80));
        assert!(
            matches!(refused, Err(Error::LimitExceeded { .. })),
            "{refused:?}"
        );
        assert_eq!(rows(&mut db), held);
        db.check_references().unwrap();
        assert_eq!(small_commits(&mut control, 4), 4);
        assert_eq!(small_commits(&mut db, 4), 4);
        assert!(emptied.prepare_batch(&puts("r004", 60, 80)).is_err());
        let expected = delete_then_checkpoint(&mut control_emptied, &held);
        assert_eq!(delete_then_checkpoint(&mut emptied, &held), expected);
    }

    /// Unarmed: a [`Faults`] countdown that fails nothing.
    const UNARMED: usize = usize::MAX;

    /// The shard's device faults: the reads, and the writes, still to pass before one fails,
    /// [`UNARMED`] for none; one failure an arming.
    struct Faults {
        reads: std::sync::atomic::AtomicUsize,
        writes: std::sync::atomic::AtomicUsize,
    }

    impl Faults {
        /// Whether this call is the one `left` counts down to, disarming it when it is.
        fn fails(left: &std::sync::atomic::AtomicUsize) -> bool {
            use std::sync::atomic::Ordering::SeqCst;
            left.fetch_update(SeqCst, SeqCst, |n| match n {
                UNARMED => None,
                0 => Some(UNARMED),
                n => n.checked_sub(1),
            }) == Ok(0)
        }

        fn injected(op: &'static str) -> hyper_block::DiskError {
            hyper_block::DiskError::Io {
                op,
                path: std::path::PathBuf::new(),
                source: std::io::Error::other(op),
            }
        }
    }

    /// The shard's own file, its reads and writes failed as its test's [`Faults`] are armed.
    struct Faulty {
        file: DeviceFile,
        faults: &'static Faults,
    }

    impl BlockFile for Faulty {
        fn alignment(&self) -> Alignment {
            self.file.alignment()
        }
        fn len(&self) -> Result<u64, hyper_block::DiskError> {
            self.file.len()
        }
        fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<(), hyper_block::DiskError> {
            if Faults::fails(&self.faults.reads) {
                return Err(Faults::injected("a test's failed read"));
            }
            self.file.read_exact_at(buf, offset)
        }
        fn write_all_at(&self, buf: &[u8], offset: u64) -> Result<(), hyper_block::DiskError> {
            if Faults::fails(&self.faults.writes) {
                return Err(Faults::injected("a test's failed write"));
            }
            self.file.write_all_at(buf, offset)
        }
        fn sync_data(&self) -> Result<(), hyper_block::DiskError> {
            self.file.sync_data()
        }
    }

    /// A store of 128 extents of two pages, an 8 KiB memtable and a trunk of fanout 2 with
    /// 8-entry leaves over a [`Faulty`] file, fed rounds of 12 puts of 400 bytes split between
    /// two leaves and stepped by budgets of 3 units until an inline compaction is left paused
    /// part-way, holding extents no branch names yet: the engine, or `None` when 40 rounds left
    /// none paused.
    fn paused_compaction_engine(
        dir: &std::path::Path,
        faults: &'static Faults,
    ) -> Option<ShardDb<Faulty>> {
        let file = DeviceFile::open(
            &dir.join("store"),
            true,
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
        )
        .unwrap();
        let config = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents: 128,
        };
        let trunk = TrunkConfig {
            fanout: 2,
            leaf_entries: 8,
        };
        let mut db = ShardDb::create(Faulty { file, faults }, config, 8 * 1024, trunk).unwrap();
        for round in 0..40u8 {
            for index in 0..12u8 {
                let side = if index % 2 == 0 { "a" } else { "z" };
                let key = format!("{side}-{round:03}-{index:03}");
                db.put(key.as_bytes(), &[round.wrapping_add(index); 400])
                    .unwrap();
            }
            if round == 3 {
                db.flush().unwrap();
                db.check_references().unwrap();
            }
            if round >= 6 {
                for _ in 0..6 {
                    db.maintain(3).unwrap();
                }
                if db.check_references().is_err() {
                    return Some(db);
                }
            }
        }
        None
    }

    /// Do: on engines left with an inline compaction paused part-way holding extents, fail the
    /// shard's n-th read, and on twins its n-th write, for n from 0 through 7, during a flush;
    /// then, where the flush was refused, check the store's extents, flush again and put a row.
    /// Expect: every refused flush answers `Io`, after which the store names each extent it
    /// holds once; after a failed read the next flush and put are admitted; after a failed write
    /// the store is fenced and refuses both `Io`. At least one refusal of each kind fell in the
    /// trunk's drain (A-946 R28 b1: before, a drain refused `Io` returned without giving up the
    /// paused task, whose parts' extents no branch named, `CountMismatch`, at the first read and
    /// the third write).
    #[test]
    fn a_flush_refused_by_the_device_gives_back_every_extent_a_paused_compaction_holds() {
        use std::sync::atomic::Ordering::SeqCst;
        let mut refused = [0usize; 2];
        for (kind, reads) in [true, false].into_iter().enumerate() {
            for nth in 0..8usize {
                let dir = tempfile::tempdir().unwrap();
                let faults: &'static Faults = Box::leak(Box::new(Faults {
                    reads: UNARMED.into(),
                    writes: UNARMED.into(),
                }));
                let mut db = paused_compaction_engine(dir.path(), faults)
                    .unwrap_or_else(|| panic!("reads={reads} nth={nth}: no compaction paused"));
                let armed = if reads { &faults.reads } else { &faults.writes };
                armed.store(nth, SeqCst);
                let flushed = db.flush();
                armed.store(UNARMED, SeqCst);
                if flushed.is_ok() {
                    continue;
                }
                assert!(
                    matches!(flushed, Err(Error::Io { .. })),
                    "reads={reads} nth={nth}: {flushed:?}"
                );
                refused[kind] += 1;
                db.check_references()
                    .unwrap_or_else(|e| panic!("reads={reads} nth={nth}: {e:?}"));
                let (flushed_again, put) = (db.flush(), db.put(b"after", b"v"));
                if reads {
                    assert_eq!(flushed_again, Ok(()), "nth={nth}");
                    assert_eq!(put, Ok(()), "nth={nth}");
                } else {
                    assert!(matches!(flushed_again, Err(Error::Io { .. })), "nth={nth}");
                    assert!(matches!(put, Err(Error::Io { .. })), "nth={nth}");
                }
                db.check_references()
                    .unwrap_or_else(|e| panic!("reads={reads} nth={nth}: {e:?}"));
            }
        }
        assert!(
            refused.iter().all(|&n| n > 0),
            "no flush was refused: {refused:?}"
        );
    }

    /// A batch of `keys` puts tagged `tag`, alternating between keys below and above every other
    /// batch's, so the trunk's two leaves each take half; each value `bytes` long.
    fn two_leaf_batch(tag: &str, keys: u64, bytes: usize) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        (0..keys)
            .map(|index| {
                let side = if index % 2 == 0 { "a" } else { "z" };
                (
                    format!("{side}-{tag}-{index:05}").into_bytes(),
                    Some(vec![0x5a; bytes]),
                )
            })
            .collect()
    }

    /// A store of 12 extents of two pages, a 2 KiB memtable and a trunk of fanout 2 with
    /// 16-entry leaves, holding five batches of 30 puts past the memtable split between two
    /// leaves: the next batch's flush plans a compaction for each of the root's two pivots.
    fn two_leaf_engine(dir: &std::path::Path) -> ShardDb<DeviceFile> {
        let file = DeviceFile::open(
            &dir.join("store"),
            true,
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
        )
        .unwrap();
        let config = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents: 12,
        };
        let trunk = TrunkConfig {
            fanout: 2,
            leaf_entries: 16,
        };
        let mut db = ShardDb::create(file, config, 2048, trunk).unwrap();
        for round in 0..5u64 {
            commit(&mut db, &two_leaf_batch(&format!("{round:03}"), 30, 60));
        }
        db
    }

    /// Do: on a store of 12 extents whose trunk has two leaves, prepare a batch past the
    /// memtable whose room-making compactions finish one pivot's task and are refused the
    /// extents for the next; then flush and checkpoint; and on a twin after the same refusal,
    /// commit small batches. Each against a twin never refused.
    /// Expect: the batch is refused `LimitExceeded` with every row as before; the store names
    /// each extent it holds once; the flush and the checkpoint answer as on the twin, each
    /// leaving every extent named once; as many small batches commit as on the twin (A-946 R23,
    /// the R22 review's p1: before, the finished task stayed unapplied, the extents of the parts
    /// it built named by no branch, `CountMismatch`).
    #[test]
    fn a_refusal_after_a_finished_compaction_applies_the_finished_one() {
        let dirs = [(); 4].map(|()| tempfile::tempdir().unwrap());
        let [mut control, mut db, mut control_small, mut small] =
            dirs.each_ref().map(|dir| two_leaf_engine(dir.path()));
        let held = rows(&mut db);
        let trigger = two_leaf_batch("trig", 30, 60);
        for refused in [db.prepare_batch(&trigger), small.prepare_batch(&trigger)] {
            assert!(
                matches!(refused, Err(Error::LimitExceeded { .. })),
                "{refused:?}"
            );
        }
        assert_eq!(rows(&mut db), held);
        db.check_references().unwrap();
        assert_eq!(db.flush(), control.flush());
        db.check_references().unwrap();
        assert_eq!(db.checkpoint(42), control.checkpoint(42));
        db.check_references().unwrap();
        assert_eq!(rows(&mut db), held);
        assert_eq!(
            small_commits(&mut small, 10),
            small_commits(&mut control_small, 10)
        );
    }

    /// 36 puts of 100 bytes, nine to each of four leaves' key ranges, numbered from `first`.
    fn four_leaf_batch(first: u64) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        ["a", "g", "n", "z"]
            .iter()
            .cycle()
            .zip(0..36u64)
            .map(|(side, index)| {
                (
                    format!("{side}-{:05}", first + index).into_bytes(),
                    Some(vec![0x7e; 100]),
                )
            })
            .collect()
    }

    /// A store of 19 extents of two pages, a 2 KiB memtable and a trunk of fanout 2 with
    /// 16-entry leaves, holding seven batches of `four_leaf_batch`: three of new keys, so the
    /// leaves split, then four overwriting the first batch's keys.
    fn four_leaf_engine(dir: &std::path::Path) -> ShardDb<DeviceFile> {
        let file = DeviceFile::open(
            &dir.join("store"),
            true,
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
        )
        .unwrap();
        let config = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents: 19,
        };
        let trunk = TrunkConfig {
            fanout: 2,
            leaf_entries: 16,
        };
        let mut db = ShardDb::create(file, config, 2048, trunk).unwrap();
        for round in 0..7u64 {
            let first = if round < 3 { round * 12 } else { 0 };
            commit(&mut db, &four_leaf_batch(first));
        }
        db
    }

    /// Do: on a store of 19 extents whose trunk has four leaves, prepare a batch overwriting the
    /// first batch's keys, whose room-making drain finishes one task and is refused the extents
    /// for the next after that task freed some; commit it; then flush and checkpoint.
    /// Expect: the batch is admitted, the drain going on past the refusal its own freed extents
    /// answer; the store names each extent it holds once; every row reads as the batch wrote it
    /// over the rows before; the flush and the checkpoint answer `Ok` or `LimitExceeded` (the
    /// batch's rows now in, 19 extents may not hold every memtable packed), each leaving every
    /// extent named once and every row as committed (A-946 R25, the R24 review's suggestion 1: before,
    /// the drain answered the refusal at once and the batch was refused, where a second drain
    /// would have finished; A-946 R23, the R22 review's p1c: before that, the finished task was
    /// never applied, `CountMismatch`, and five flushes in a row were refused `LimitExceeded`).
    #[test]
    fn a_refusal_after_a_finished_compaction_leaves_room_to_flush_and_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = four_leaf_engine(dir.path());
        let mut expected = rows(&mut db);
        let batch = four_leaf_batch(0);
        let prepared = db.prepare_batch(&batch);
        assert!(prepared.is_ok(), "{prepared:?}");
        db.commit_batch(prepared.unwrap(), &batch).unwrap();
        for (key, value) in &batch {
            expected.insert(key.clone(), value.clone().unwrap());
        }
        assert_eq!(rows(&mut db), expected);
        db.check_references().unwrap();
        let flushed = db.flush();
        named_after(&db, flushed, "flush");
        assert_eq!(rows(&mut db), expected);
        let checkpointed = db.checkpoint(42);
        named_after(&db, checkpointed, "checkpoint");
        assert_eq!(rows(&mut db), expected);
    }

    /// An engine as [`two_leaf_engine`] builds, at `max_extents` extents; none when the five
    /// batches do not fit.
    fn two_leaf_engine_of(dir: &std::path::Path, max_extents: u64) -> Option<ShardDb<DeviceFile>> {
        let config = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents,
        };
        let trunk = TrunkConfig {
            fanout: 2,
            leaf_entries: 16,
        };
        let mut db = ShardDb::create(device(&dir.join("store"), true), config, 2048, trunk).ok()?;
        for round in 0..5u64 {
            let batch = two_leaf_batch(&format!("{round:03}"), 30, 60);
            let prepared = db.prepare_batch(&batch).ok()?;
            db.commit_batch(prepared, &batch).unwrap();
        }
        Some(db)
    }

    fn device(path: &std::path::Path, create: bool) -> DeviceFile {
        DeviceFile::open(
            path,
            create,
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
        )
        .unwrap()
    }

    /// Do: on stores of 13 to 18 extents whose trunk has two leaves, hand maintenance to the
    /// workers and prepare a batch past the memtable, whose room-making jobs are refused their
    /// grants for want of extents while another job is out; then flush.
    /// Expect: wherever the batch is refused `LimitExceeded`, the flush answers `Ok` or
    /// `LimitExceeded`, leaves no job out, every extent named once and every row as before
    /// (A-946 R24, the R23 review's p1b: before, each pass was refused handing out the next job
    /// before it took the one out, whose result and extents stayed held for good: `CountMismatch`,
    /// and every flush, maintenance and checkpoint refused).
    #[test]
    fn a_grant_refused_while_a_job_is_out_waits_for_that_jobs_result() {
        let mut refusals = 0;
        for max_extents in 13..=18u64 {
            let dir = tempfile::tempdir().unwrap();
            let Some(mut db) = two_leaf_engine_of(dir.path(), max_extents) else {
                continue;
            };
            let path = dir.path().join("store");
            db.set_workers(move || Ok(device(&path, false))).unwrap();
            let held = rows(&mut db);
            let refused = db.prepare_batch(&two_leaf_batch("trig", 30, 60));
            if !matches!(refused, Err(Error::LimitExceeded { .. })) {
                continue;
            }
            refusals += 1;
            let flushed = db.flush();
            assert!(
                matches!(flushed, Ok(()) | Err(Error::LimitExceeded { .. })),
                "{max_extents}: {flushed:?}"
            );
            assert!(!db.trunk.workers_out(), "{max_extents}");
            db.check_references().unwrap();
            assert_eq!(rows(&mut db), held, "{max_extents}");
        }
        assert!(refusals > 0, "no store size refused the batch");
    }

    /// Every extent `store` holds named once by its map, `trunk`'s image or one of its
    /// branches, each held once: the rule [`ShardDb::check_references`] holds a shard to.
    fn trunk_names_every_extent(store: &Store<DeviceFile>, trunk: &Trunk) -> bool {
        let mut named = std::collections::BTreeSet::from([0u64]);
        let branches = trunk.branches();
        let all = store
            .map_extents()
            .iter()
            .chain(trunk.image_extents())
            .chain(branches.iter().flat_map(|b| b.extents.iter()));
        for &e in all {
            if !named.insert(e) {
                return false;
            }
        }
        let held: Vec<(usize, u32)> = store
            .refs()
            .iter()
            .copied()
            .enumerate()
            .filter(|&(_, c)| c > 0)
            .collect();
        held.len() == named.len()
            && held
                .iter()
                .all(|&(e, c)| c == 1 && named.contains(&u64::try_from(e).unwrap()))
    }

    /// A trunk of fanout 2 with 16-entry leaves over a store of `max_extents` extents, holding
    /// five branches of 30 puts split between two leaves, the last not yet compacted, and a
    /// sixth just added; none when they do not fit.
    fn two_leaf_trunk(
        path: &std::path::Path,
        max_extents: u64,
    ) -> Option<(Store<DeviceFile>, Trunk)> {
        let config = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents,
        };
        let mut store = Store::create(device(path, true), config).ok()?;
        let mut trunk = Trunk::new(TrunkConfig {
            fanout: 2,
            leaf_entries: 16,
        })
        .unwrap();
        for round in 0..6u64 {
            let tag = if round < 5 {
                format!("{round:03}")
            } else {
                "extra".into()
            };
            let batch = two_leaf_batch(&tag, 30, 60);
            let mut b = crate::branch::Builder::new(
                &mut store,
                crate::branch::filter::Keys::Exactly(u64::try_from(batch.len()).unwrap()),
            )
            .ok()?;
            for (k, v) in &batch {
                b.add(&mut store, k, Op::Put, v.as_deref().unwrap()).ok()?;
            }
            trunk.add(b.finish(&mut store).ok()?);
            if round < 4 {
                trunk.drain(&mut store).ok()?;
            }
        }
        (trunk.shape().unwrap().2 >= 2).then_some((store, trunk))
    }

    /// Do: on stores of 14 to 19 extents, a trunk of two leaves with two branches to compact
    /// hands its jobs to one worker, steps once, then drains twice; where the drain is
    /// admitted, its inline twin drains too.
    /// Expect: the drain answers `Ok` or `LimitExceeded`, the second as the first, with no job
    /// out and every extent named once; an admitted drain's twin is admitted with every extent
    /// named once (A-946 R24, the R23 review's p1c: before, with the one worker's job out, every
    /// step was refused the next job's grant before it took the first job's result, the job out
    /// for good and `CountMismatch`). A worker's grant holds a job's extents up front, an inline
    /// compaction takes them as it writes, so the twin may drain where the pool is refused
    /// (measured at 16 to 18 extents).
    #[test]
    fn one_worker_drains_or_refuses_with_no_job_out() {
        let mut drained = 0;
        for max_extents in 14..=19u64 {
            let dir = tempfile::tempdir().unwrap();
            let (Some((mut store, mut trunk)), Some((mut twin_store, mut twin))) = (
                two_leaf_trunk(&dir.path().join("pooled"), max_extents),
                two_leaf_trunk(&dir.path().join("inline"), max_extents),
            ) else {
                continue;
            };
            let path = dir.path().join("pooled");
            let config = store.config();
            let spawn: crate::trunk::pool::Spawn = Box::new(move |seat| {
                let file = device(&path, false);
                std::thread::Builder::new()
                    .spawn(move || crate::trunk::pool::serve(file, config, seat))
                    .map_err(|e| Error::Io {
                        op: "spawn a maintenance worker",
                        detail: e.to_string(),
                    })
            });
            trunk.set_pool(crate::trunk::pool::Pool::new(spawn, 1).unwrap());
            let stepped = trunk.step(&mut store, 1);
            assert!(
                matches!(stepped, Ok(_) | Err(Error::LimitExceeded { .. })),
                "{max_extents}: {stepped:?}"
            );
            drained += 1;
            let first = trunk.drain(&mut store);
            assert!(
                matches!(first, Ok(()) | Err(Error::LimitExceeded { .. })),
                "{max_extents}: {first:?}"
            );
            assert!(!trunk.workers_out(), "{max_extents}");
            assert!(trunk_names_every_extent(&store, &trunk), "{max_extents}");
            assert_eq!(trunk.drain(&mut store), first, "{max_extents}");
            if first.is_ok() {
                assert_eq!(twin.drain(&mut twin_store), Ok(()), "{max_extents}");
                assert!(
                    trunk_names_every_extent(&twin_store, &twin),
                    "{max_extents}"
                );
            }
        }
        assert!(drained > 0, "no store size held the trunk");
    }

    /// `count` puts of 90 bytes over 160 keys spread across four leaves' key ranges, from the
    /// first, until one is refused: the put refused, if any.
    fn spread_puts(db: &mut ShardDb<DeviceFile>, count: u64) -> Option<u64> {
        (0..count).find(|&i| {
            let key = format!("{}-{:05}", side(i), i % 160).into_bytes();
            db.put(&key, &[u8::try_from(i & 0xff).unwrap(); 90])
                .is_err()
        })
    }

    /// The first letter of the `i`th key's leaf range, four in turn.
    fn side(i: u64) -> &'static str {
        match i % 4 {
            0 => "a",
            1 => "g",
            2 => "n",
            _ => "z",
        }
    }

    /// `answer`, a flush's, maintenance's or checkpoint's, is admitted or refused for want of
    /// extents, and leaves every extent named once.
    fn named_after(db: &ShardDb<DeviceFile>, answer: Result<(), Error>, what: &str) {
        assert!(
            matches!(answer, Ok(()) | Err(Error::LimitExceeded { .. })),
            "{what}: {answer:?}"
        );
        db.check_references()
            .unwrap_or_else(|e| panic!("{what}: {e:?}"));
    }

    /// Do: on a shard with no workers, 257 puts admitted at 24 extents, and puts until one is
    /// refused at 20, 21 and 22; then flush, maintain all, checkpoint, and prepare a batch of
    /// deletes.
    /// Expect: each answers `Ok` or `LimitExceeded` and leaves every extent named once (A-946
    /// R24, the R23 review's p2: before, a compaction paused part-way held its parts' extents,
    /// unnamed, while each of them was refused finishing the packing memtable first, and,
    /// below 23 extents, while the root's compaction stepped first was refused before the paused
    /// one was stepped: `CountMismatch` for good).
    #[test]
    fn a_packing_refused_room_pays_the_older_trunk_first() {
        for (max_extents, puts) in [(24u64, 257u64), (20, 800), (21, 800), (22, 800)] {
            let dir = tempfile::tempdir().unwrap();
            let config = Config {
                page_size: 4096,
                extent_pages: 2,
                max_extents,
            };
            let trunk = TrunkConfig {
                fanout: 2,
                leaf_entries: 16,
            };
            let mut db =
                ShardDb::create(device(&dir.path().join("store"), true), config, 2048, trunk)
                    .unwrap();
            let refused = spread_puts(&mut db, puts);
            assert_eq!(
                refused.is_none(),
                max_extents == 24,
                "{max_extents}: {refused:?}"
            );
            let flushed = db.flush();
            named_after(&db, flushed, "flush");
            let maintained = db.maintain(u64::MAX).map(|_| ());
            named_after(&db, maintained, "maintain");
            let checkpointed = db.checkpoint(99);
            named_after(&db, checkpointed, "checkpoint");
            let deletes: BTreeMap<Vec<u8>, Option<Vec<u8>>> = (0..20u64)
                .map(|i| (format!("{}-{i:05}", side(i)).into_bytes(), None))
                .collect();
            let prepared = db.prepare_batch(&deletes);
            let answer = match prepared {
                Ok(prepared) => db.commit_batch(prepared, &deletes),
                Err(error) => Err(error),
            };
            named_after(&db, answer, "a batch of deletes");
        }
    }

    /// A branch of `batch` built in `store`.
    fn branch_of(
        store: &mut Store<impl BlockFile>,
        batch: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    ) -> Branch {
        let mut b = crate::branch::Builder::new(
            store,
            crate::branch::filter::Keys::Exactly(u64::try_from(batch.len()).unwrap()),
        )
        .unwrap();
        for (k, v) in batch {
            match v {
                Some(v) => b.add(store, k, Op::Put, v).unwrap(),
                None => b.add(store, k, Op::Delete, &[]).unwrap(),
            }
        }
        b.finish(store).unwrap()
    }

    /// Round `round`'s 30 puts, each `bytes` bytes of `byte`, spread over four leaves' ranges.
    fn spread_batch(round: u64, byte: u8, bytes: usize) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        (0..30u64)
            .map(|i| {
                (
                    format!("{}-{round:03}-{i:05}", side(i)).into_bytes(),
                    Some(vec![byte; bytes]),
                )
            })
            .collect()
    }

    /// Do: on a file kept as segments, whose store grows in place, at 23 extents, drain four
    /// batches into a trunk of fanout 2, then add a batch at a time and step it five units at a
    /// time until the trunk's extents are not all named (a compaction paused part-way); then
    /// add a small batch and drain twice.
    /// Expect: each drain answers `Ok` or `LimitExceeded`, and after each every extent the store
    /// holds is named once (A-946 R25, the R24 review's b1: before, the root's compaction was
    /// refused its growth in place and the refusal answered at once, the other pass's paused
    /// compaction never stepped: its parts' extents named by nothing after both drains).
    #[test]
    fn a_growth_refused_in_place_steps_the_other_pass_first() {
        let dir = tempfile::tempdir().unwrap();
        let file = hyper_block::segmented::SegmentedFile::create(
            &dir.path().join("store"),
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
            1 << 10,
        )
        .unwrap();
        let config = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents: 23,
        };
        let mut store = Store::create(file, config).unwrap();
        assert!(store.grows_in_place(), "the store does not grow in place");
        let _ = store.grow_now(23);
        let mut trunk = Trunk::new(TrunkConfig {
            fanout: 2,
            leaf_entries: 16,
        })
        .unwrap();
        for round in 0..4u64 {
            trunk.add(branch_of(&mut store, &spread_batch(round, 0x42, 70)));
            trunk.drain(&mut store).unwrap();
        }
        let mut paused = false;
        'rounds: for round in 4..7u64 {
            trunk.add(branch_of(&mut store, &spread_batch(round, 0x43, 70)));
            for _ in 0..15 {
                let _ = trunk.step(&mut store, 5);
                if !trunk_names_every_extent_in(&store, &trunk) {
                    paused = true;
                    break 'rounds;
                }
            }
        }
        assert!(paused, "no step left a compaction paused part-way");
        let extra: BTreeMap<Vec<u8>, Option<Vec<u8>>> = (0..8u64)
            .map(|j| {
                (
                    format!("{}-extra-{j:03}", side(j)).into_bytes(),
                    Some(vec![0x55; 90]),
                )
            })
            .collect();
        trunk.add(branch_of(&mut store, &extra));
        for drain in 0..2 {
            let drained = trunk.drain(&mut store);
            assert!(
                matches!(drained, Ok(()) | Err(Error::LimitExceeded { .. })),
                "drain {drain}: {drained:?}"
            );
            assert!(
                trunk_names_every_extent_in(&store, &trunk),
                "drain {drain}: an extent named by nothing"
            );
        }
    }

    /// [`trunk_names_every_extent`] over any file.
    fn trunk_names_every_extent_in(store: &Store<impl BlockFile>, trunk: &Trunk) -> bool {
        let mut named = std::collections::BTreeSet::from([0u64]);
        let branches = trunk.branches();
        let all = store
            .map_extents()
            .iter()
            .chain(trunk.image_extents())
            .chain(branches.iter().flat_map(|b| b.extents.iter()));
        for &e in all {
            if !named.insert(e) {
                return false;
            }
        }
        let held: Vec<(usize, u32)> = store
            .refs()
            .iter()
            .copied()
            .enumerate()
            .filter(|&(_, c)| c > 0)
            .collect();
        held.len() == named.len()
            && held
                .iter()
                .all(|&(e, c)| c == 1 && named.contains(&u64::try_from(e).unwrap()))
    }

    /// Do: on a shard with no workers at 20 extents, puts until one is refused, then six idle
    /// steps, each may wait.
    /// Expect: each step answers a count or `LimitExceeded`, and after them every extent the
    /// shard holds is named once and every row put reads as put (A-946 R25, the R24 review's
    /// b2: before, each idle step was refused packing the packing memtable and never stepped
    /// the trunk, whose paused compaction held its parts' extents: `CountMismatch` for good).
    #[test]
    fn an_idle_step_refused_packing_steps_the_trunk() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents: 20,
        };
        let trunk = TrunkConfig {
            fanout: 2,
            leaf_entries: 16,
        };
        let mut db =
            ShardDb::create(device(&dir.path().join("store"), true), config, 2048, trunk).unwrap();
        let refused = spread_puts(&mut db, 800).unwrap();
        let mut admitted = BTreeMap::new();
        for i in 0..=refused {
            admitted.insert(
                format!("{}-{:05}", side(i), i % 160).into_bytes(),
                vec![u8::try_from(i & 0xff).unwrap(); 90],
            );
        }
        // The refused put's row is written before its share of the work owed is refused
        // ([`ShardDb::apply`]), or not at all when its rotation was refused first.
        let with_refused = admitted.clone();
        admitted.remove(format!("{}-{:05}", side(refused), refused % 160).as_bytes());
        for i in refused.saturating_sub(160)..refused {
            admitted.insert(
                format!("{}-{:05}", side(i), i % 160).into_bytes(),
                vec![u8::try_from(i & 0xff).unwrap(); 90],
            );
        }
        for step in 0..6 {
            let stepped = db.idle_step(u64::MAX);
            assert!(
                matches!(stepped, Ok(_) | Err(Error::LimitExceeded { .. })),
                "step {step}: {stepped:?}"
            );
        }
        db.check_references().unwrap();
        let read = rows(&mut db);
        assert!(read == admitted || read == with_refused, "rows drifted");
    }

    /// Do: on a shard of 16 extents with packing workers and a 64 KiB memtable, puts of 2,040
    /// bytes until one is refused, then flush; then prepare and commit a batch deleting one key,
    /// delete another, and flush again.
    /// Expect: the first flush is refused `LimitExceeded` with a frozen memtable put back for the
    /// shard to pack (its sort's top-up refused for want of extents); the delete batch and the
    /// delete are admitted; each flush leaves no job out and every extent named once; every row
    /// reads as written, the two keys deleted (A-946 R25, the R24 review's b3: before, the
    /// worker's refusal was latched as the shard's failure, and every later write, a one-key
    /// delete among them, was refused for good).
    #[test]
    fn a_sort_refused_its_top_up_is_packed_again_not_latched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let config = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents: 16,
        };
        let trunk = TrunkConfig {
            fanout: 2,
            leaf_entries: 16,
        };
        let mut db = ShardDb::create(device(&path, true), config, 64 * 1024, trunk).unwrap();
        db.set_workers(move || Ok(device(&path, false))).unwrap();
        let mut expected = BTreeMap::new();
        for i in 0..40u64 {
            let key = format!("k-{i:05}").into_bytes();
            let value = vec![u8::try_from(i & 0xff).unwrap(); 2040];
            if db.put(&key, &value).is_err() {
                break;
            }
            expected.insert(key, value);
        }
        let flushed = db.flush();
        assert!(
            matches!(flushed, Err(Error::LimitExceeded { .. })),
            "{flushed:?}"
        );
        assert!(
            db.frozen.front().is_some_and(|f| f.ticket.is_none()),
            "no refused packing was put back for the shard"
        );
        assert!(!db.trunk.workers_out());
        db.check_references().unwrap();
        assert_eq!(rows(&mut db), expected);
        let deletes = BTreeMap::from([(b"k-00000".to_vec(), None)]);
        let prepared = db.prepare_batch(&deletes).unwrap();
        db.commit_batch(prepared, &deletes).unwrap();
        db.delete(b"k-00001").unwrap();
        expected.remove(b"k-00000".as_slice());
        expected.remove(b"k-00001".as_slice());
        assert_eq!(rows(&mut db), expected);
        let again = db.flush();
        assert!(
            matches!(again, Ok(()) | Err(Error::LimitExceeded { .. })),
            "{again:?}"
        );
        assert!(!db.trunk.workers_out());
        db.check_references().unwrap();
        assert_eq!(rows(&mut db), expected);
    }

    /// Do: at 21 extents, a trunk of fanout 2 with 8-entry leaves over two leaves; three rounds
    /// of deletes each stepped 20 units, a step of one, then a batch of 20 large puts added;
    /// drain twice.
    /// Expect: the second drain answers as the first, each leaving every extent named once
    /// (A-946 R25, the R24 review's suggestion 1: before, the first drain was refused
    /// `LimitExceeded` after its other pass had freed extents, and the second, at once, was
    /// admitted).
    #[test]
    fn a_drain_refused_after_freeing_extents_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents: 21,
        };
        let mut store = Store::create(device(&dir.path().join("store"), true), config).unwrap();
        let mut trunk = Trunk::new(TrunkConfig {
            fanout: 2,
            leaf_entries: 8,
        })
        .unwrap();
        let mut first: BTreeMap<Vec<u8>, Option<Vec<u8>>> = (0..8u64)
            .map(|i| (format!("a-{i:04}").into_bytes(), Some(vec![0x11; 100])))
            .collect();
        first.extend((0..14u64).map(|i| (format!("z-{i:04}").into_bytes(), Some(vec![0x22; 900]))));
        trunk.add(branch_of(&mut store, &first));
        trunk.drain(&mut store).unwrap();
        if trunk.shape().unwrap().2 < 2 {
            let second: BTreeMap<Vec<u8>, Option<Vec<u8>>> = (8..16u64)
                .map(|i| (format!("a-{i:04}").into_bytes(), Some(vec![0x11; 100])))
                .collect();
            trunk.add(branch_of(&mut store, &second));
            trunk.drain(&mut store).unwrap();
        }
        for round in 0..3u64 {
            let mut deletes: BTreeMap<Vec<u8>, Option<Vec<u8>>> = (0..14u64)
                .map(|i| (format!("z-{i:04}").into_bytes(), None))
                .collect();
            deletes.insert(format!("z-keep-{round}").into_bytes(), Some(vec![0x33; 10]));
            trunk.add(branch_of(&mut store, &deletes));
            trunk.step(&mut store, 20).unwrap();
        }
        let _ = trunk.step(&mut store, 1);
        let big: BTreeMap<Vec<u8>, Option<Vec<u8>>> = (0..20u64)
            .map(|i| (format!("a-big-{i:04}").into_bytes(), Some(vec![0x99; 800])))
            .collect();
        trunk.add(branch_of(&mut store, &big));
        let drained = trunk.drain(&mut store);
        assert!(
            matches!(drained, Ok(()) | Err(Error::LimitExceeded { .. })),
            "{drained:?}"
        );
        assert!(trunk_names_every_extent(&store, &trunk));
        assert_eq!(trunk.drain(&mut store), drained);
        assert!(trunk_names_every_extent(&store, &trunk));
    }

    /// Do: at 14 extents, a trunk of fanout 2 with 8-entry leaves over a branch of 22 puts,
    /// drained; three rounds of deletes, each stepped ten units; drain twice.
    /// Expect: the second drain answers as the first, each leaving every extent named once
    /// (A-946, the R25 review's p6: before, the first drain was refused `LimitExceeded` after a
    /// pass applied a compaction that left the store fewer extents free than before, and the
    /// second, at once, was admitted).
    #[test]
    fn a_drain_refused_after_a_compaction_at_a_loss_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents: 14,
        };
        let mut store = Store::create(device(&dir.path().join("store"), true), config).unwrap();
        let mut trunk = Trunk::new(TrunkConfig {
            fanout: 2,
            leaf_entries: 8,
        })
        .unwrap();
        let mut first: BTreeMap<Vec<u8>, Option<Vec<u8>>> = (0..8u64)
            .map(|i| (format!("a-{i:04}").into_bytes(), Some(vec![0x11; 100])))
            .collect();
        first.extend((0..14u64).map(|i| (format!("z-{i:04}").into_bytes(), Some(vec![0x22; 900]))));
        trunk.add(branch_of(&mut store, &first));
        assert!(matches!(
            trunk.drain(&mut store),
            Ok(()) | Err(Error::LimitExceeded { .. })
        ));
        for round in 0..3u64 {
            let mut deletes: BTreeMap<Vec<u8>, Option<Vec<u8>>> = (0..14u64)
                .map(|i| (format!("z-{i:04}").into_bytes(), None))
                .collect();
            deletes.insert(format!("z-keep-{round}").into_bytes(), Some(vec![0x33; 10]));
            let Some(branch) = try_branch_of(&mut store, &deletes) else {
                break;
            };
            trunk.add(branch);
            assert!(matches!(
                trunk.step(&mut store, 10),
                Ok(_) | Err(Error::LimitExceeded { .. })
            ));
        }
        let drained = trunk.drain(&mut store);
        assert!(
            matches!(drained, Ok(()) | Err(Error::LimitExceeded { .. })),
            "{drained:?}"
        );
        assert!(trunk_names_every_extent(&store, &trunk));
        assert_eq!(trunk.drain(&mut store), drained);
        assert!(trunk_names_every_extent(&store, &trunk));
    }

    /// [`branch_of`], or none when the store refuses it, every extent its builder took given back.
    fn try_branch_of(
        store: &mut Store<impl BlockFile>,
        batch: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    ) -> Option<Branch> {
        let keys = crate::branch::filter::Keys::Exactly(u64::try_from(batch.len()).unwrap());
        let mut b = crate::branch::Builder::new(store, keys).ok()?;
        for (k, v) in batch {
            let added = match v {
                Some(v) => b.add(store, k, Op::Put, v),
                None => b.add(store, k, Op::Delete, &[]),
            };
            if added.is_err() {
                b.abort(store).unwrap();
                return None;
            }
        }
        b.finish(store).ok()
    }

    /// The R26 review's drain fixture for `seed` at `max_extents`: a branch of `a` and wider `z`
    /// puts drained, then rounds of a branch deleting every `z` key and keeping one more, each
    /// stepped by a budget the seed picks; the trunk and store left for a drain. None when the
    /// store refuses the first branch.
    fn deleted_rounds(
        dir: &std::path::Path,
        seed: u64,
        max_extents: u64,
    ) -> Option<(Store<DeviceFile>, Trunk)> {
        let config = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents,
        };
        let mut store = Store::create(device(&dir.join("store"), true), config).unwrap();
        let pick =
            |list: [u64; 4], at: u64| list.get(usize::try_from(at % 4).unwrap()).copied().unwrap();
        let mut trunk = Trunk::new(TrunkConfig {
            fanout: 2,
            leaf_entries: pick([6, 8, 10, 12], seed),
        })
        .unwrap();
        let width = usize::try_from(pick([600, 900, 1150, 1400], seed / 3)).unwrap();
        let mut batch: BTreeMap<Vec<u8>, Option<Vec<u8>>> = (0..pick([5, 8, 12, 16], seed / 4))
            .map(|i| (format!("a-{i:04}").into_bytes(), Some(vec![17; 100])))
            .collect();
        let wide = pick([10, 14, 18, 22], seed / 16);
        batch.extend((0..wide).map(|i| (format!("z-{i:04}").into_bytes(), Some(vec![34; width]))));
        trunk.add(try_branch_of(&mut store, &batch)?);
        assert!(matches!(
            trunk.drain(&mut store),
            Ok(()) | Err(Error::LimitExceeded { .. })
        ));
        for round in 0..3 + seed % 4 {
            let mut deletes: BTreeMap<Vec<u8>, Option<Vec<u8>>> = (0..wide)
                .map(|i| (format!("z-{i:04}").into_bytes(), None))
                .collect();
            deletes.insert(format!("z-keep-{round}").into_bytes(), Some(vec![51; 10]));
            let Some(branch) = try_branch_of(&mut store, &deletes) else {
                break;
            };
            trunk.add(branch);
            let stepped = trunk.step(&mut store, pick([1, 6, 10, 16], seed / 5));
            assert!(
                matches!(stepped, Ok(_) | Err(Error::LimitExceeded { .. })),
                "{stepped:?}"
            );
        }
        Some((store, trunk))
    }

    /// Do: [`deleted_rounds`] at seed 5 and 15 extents (a two-pass budget over 8-entry leaves),
    /// drained twice.
    /// Expect: the second drain answers as the first, each leaving every extent named once
    /// (A-946, the R26 review's b3 and its drain-variants sweep: before, the first drain was
    /// refused `LimitExceeded` after a pass whose compaction set a child to be looked at, work
    /// the debt does not count, and the second was admitted).
    #[test]
    fn a_drain_refused_after_its_pass_set_a_node_to_look_at_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut trunk) = deleted_rounds(dir.path(), 5, 15).unwrap();
        let drained = trunk.drain(&mut store);
        assert!(
            matches!(drained, Ok(()) | Err(Error::LimitExceeded { .. })),
            "{drained:?}"
        );
        assert!(trunk_names_every_extent(&store, &trunk));
        assert_eq!(trunk.drain(&mut store), drained);
        assert!(trunk_names_every_extent(&store, &trunk));
    }

    /// Do: the R26 review's seeded trial 31: at 26 extents, a trunk of fanout 2 with 16-entry
    /// leaves; rounds of puts over four key ranges or deletes of the keys put, each a branch
    /// stepped one unit, as an xorshift generator seeded `0x9E37_79B9_7F4A_7C15` picks them;
    /// drained twice.
    /// Expect: the second drain answers as the first, each leaving every extent named once
    /// (A-946, the R26 review's b3: before, the first was refused `LimitExceeded` after a pass
    /// applied a compaction at no loss of extents and owing nothing, and the second freed
    /// extents and was admitted).
    #[test]
    fn a_drain_refused_after_work_at_no_loss_goes_on() {
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut rounds = Vec::new();
        for trial in 0..=31u64 {
            next();
            let count = 4 + next() % 6;
            rounds = (0..count)
                .map(|round| {
                    (
                        (next() % 3) == 0 && round > 0,
                        6 + next() % 18,
                        next() % 4,
                        next() % 4,
                    )
                })
                .collect::<Vec<_>>();
            assert!(trial <= 31);
        }
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents: 26,
        };
        let mut store = Store::create(device(&dir.path().join("store"), true), config).unwrap();
        let mut trunk = Trunk::new(TrunkConfig {
            fanout: 2,
            leaf_entries: 16,
        })
        .unwrap();
        let mut live: Vec<Vec<u8>> = Vec::new();
        for (index, &(deletes, keys, width, range)) in rounds.iter().enumerate() {
            let mut batch = BTreeMap::new();
            if deletes && !live.is_empty() {
                for key in live.iter().take(usize::try_from(keys).unwrap()) {
                    batch.insert(key.clone(), None);
                }
                batch.insert(format!("z-keep-{index}").into_bytes(), Some(vec![0x33; 16]));
            } else {
                let width = [80usize, 300, 700, 1100][usize::try_from(width).unwrap()];
                for at in 0..keys {
                    let prefix = ["a", "g", "n", "z"][usize::try_from((range + at) % 4).unwrap()];
                    let key = format!("{prefix}-{index:02}-{at:03}").into_bytes();
                    live.push(key.clone());
                    let byte = (u8::try_from(index).unwrap() ^ u8::try_from(at).unwrap()) | 1;
                    batch.insert(key, Some(vec![byte; width]));
                }
            }
            let Some(branch) = try_branch_of(&mut store, &batch) else {
                break;
            };
            trunk.add(branch);
            let stepped = trunk.step(&mut store, 1);
            assert!(
                matches!(stepped, Ok(_) | Err(Error::LimitExceeded { .. })),
                "{stepped:?}"
            );
        }
        let drained = trunk.drain(&mut store);
        assert!(
            matches!(drained, Ok(()) | Err(Error::LimitExceeded { .. })),
            "{drained:?}"
        );
        assert!(trunk_names_every_extent(&store, &trunk));
        assert_eq!(trunk.drain(&mut store), drained);
        assert!(trunk_names_every_extent(&store, &trunk));
    }

    /// Do: on a shard of 16 extents with packing workers and an 8 KiB memtable, puts of 1,000
    /// bytes over four key ranges until one is refused; flush; then delete rows until a delete
    /// is refused or ten are deleted, and flush again.
    /// Expect: more than one memtable was frozen at once; each flush answers `Ok` or
    /// `LimitExceeded`, leaves no job out and every extent the shard holds named once; every
    /// row admitted reads as put, those deleted gone (A-946, the R25 review's p2: before, the
    /// oldest memtable, its job refused, was packed again while younger memtables' jobs held
    /// their grants, and refused before they were taken back: `CountMismatch` for good).
    #[test]
    fn a_refused_flush_with_younger_memtables_frozen_holds_no_extent() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = worker_engine(&dir.path().join("store"), 16, 8192);
        let mut admitted = puts_until_refused(&mut db, 1000);
        assert!(
            db.stats().0.frozen_most >= 2,
            "no two memtables were frozen"
        );
        flush_holding_nothing(&mut db);
        assert_reads(&mut db, &admitted, &[]);
        let keys: Vec<Vec<u8>> = admitted.keys().take(10).cloned().collect();
        let mut gone = Vec::new();
        for key in keys {
            admitted.remove(&key);
            let deleted = db.delete(&key);
            assert!(
                matches!(deleted, Ok(()) | Err(Error::LimitExceeded { .. })),
                "{deleted:?}"
            );
            if deleted.is_err() {
                break;
            }
            gone.push(key);
        }
        flush_holding_nothing(&mut db);
        assert_reads(&mut db, &admitted, &gone);
    }

    /// A shard at `max_extents` extents, its memtables of `memtable` bytes packed by workers.
    fn worker_engine(
        path: &std::path::Path,
        max_extents: u64,
        memtable: usize,
    ) -> ShardDb<DeviceFile> {
        let config = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents,
        };
        let trunk = TrunkConfig {
            fanout: 2,
            leaf_entries: 16,
        };
        let mut db = ShardDb::create(device(path, true), config, memtable, trunk).unwrap();
        let workers = path.to_path_buf();
        db.set_workers(move || Ok(device(&workers, false))).unwrap();
        db
    }

    /// Puts rows of `bytes` bytes over four key ranges until one is refused `LimitExceeded`: the
    /// rows admitted.
    fn puts_until_refused(
        db: &mut ShardDb<DeviceFile>,
        bytes: usize,
    ) -> BTreeMap<Vec<u8>, Vec<u8>> {
        let mut admitted = BTreeMap::new();
        for i in 0..300u64 {
            let key = format!("{}-{i:05}", side(i)).into_bytes();
            let value = vec![u8::try_from(i & 0xff).unwrap(); bytes];
            let put = db.put(&key, &value);
            if put.is_err() {
                assert!(matches!(put, Err(Error::LimitExceeded { .. })), "{put:?}");
                return admitted;
            }
            admitted.insert(key, value);
        }
        panic!("no put was refused");
    }

    /// Flushes `db`: the flush answers `Ok` or `LimitExceeded`, leaves no job out, and every
    /// extent the shard holds is named once.
    fn flush_holding_nothing(db: &mut ShardDb<DeviceFile>) {
        let flushed = db.flush();
        assert!(
            matches!(flushed, Ok(()) | Err(Error::LimitExceeded { .. })),
            "{flushed:?}"
        );
        assert!(!db.trunk.workers_out());
        db.check_references().unwrap();
    }

    /// Every row of `admitted` reads as put, and no key of `gone` reads.
    fn assert_reads(
        db: &mut ShardDb<DeviceFile>,
        admitted: &BTreeMap<Vec<u8>, Vec<u8>>,
        gone: &[Vec<u8>],
    ) {
        let read = rows(db);
        for (key, value) in admitted {
            assert_eq!(read.get(key), Some(value), "{key:?}");
        }
        for key in gone {
            assert!(!read.contains_key(key), "{key:?} deleted, read");
        }
    }

    /// Do: on a file kept as segments, whose store grows in place, at 14 extents, with packing
    /// workers and a 64 KiB memtable, puts of 2,040 bytes until one is refused, then flush, on a
    /// thread the test waits for at most a minute.
    /// Expect: the flush answers `Ok` or `LimitExceeded` and leaves no job out (A-946, the R25
    /// review's p5: before, a worker's ask for more extents met a growth refused at the store's
    /// bound, and the pool answered the shard with the refusal and the worker with nothing: the
    /// worker waited for its answer and the flush for the worker, for good).
    #[test]
    fn a_workers_ask_refused_its_growth_is_answered() {
        assert_segmented_flush_answers(14, 40);
    }

    /// Do: the scenario of [`a_workers_ask_refused_its_growth_is_answered`] with 30 puts, at
    /// each bound from 12 to 19 extents.
    /// Expect: every flush answers `Ok` or `LimitExceeded` with every extent named (A-946, the R26
    /// review's b1: a growth admitted part of a worker's ask short of the store's bound, the pool
    /// queued the rest for a growth the waiting shard never made, and 8 of 8 bounds hung).
    #[test]
    fn a_workers_ask_grown_part_way_is_answered() {
        for max_extents in 12..=19 {
            assert_segmented_flush_answers(max_extents, 30);
        }
    }

    /// Three frozen memtables on `dir`'s shard: the oldest put back for the shard to pack, no job
    /// out for it; a younger one whose job came back failed on the device, holding a grant of two
    /// extents and one topped up to it; and the youngest, whose job came back packed with nothing
    /// lost, holding a grant of one extent it left unused.
    fn older_put_back_younger_failed(dir: &std::path::Path) -> ShardDb<DeviceFile> {
        let mut db = engine(dir);
        let mut frozen = Vec::new();
        for key in [&b"older"[..], b"younger", b"youngest"] {
            db.put(key, b"v").unwrap();
            let fresh = db.fresh_mem().unwrap();
            let mut mem = std::mem::replace(&mut db.mem, fresh);
            mem.close();
            frozen.push(mem);
        }
        let youngest = frozen.pop().unwrap();
        let younger = frozen.pop().unwrap();
        let older = frozen.pop().unwrap();
        let ticket = Ticket { worker: 0, job: 1 };
        let grant = db.store.grant(2).unwrap();
        let topped = db.store.grant(1).unwrap();
        let failure = Error::Io {
            op: "write a packed branch",
            detail: "injected".into(),
        };
        let since = std::time::Instant::now();
        db.frozen.push_back(Frozen {
            mem: older,
            ticket: None,
            grant: Vec::new(),
            back: None,
            since,
            error: None,
            sorting: 0,
        });
        db.frozen.push_back(Frozen {
            mem: younger,
            ticket: Some(ticket),
            grant,
            back: Some(Back {
                ticket,
                result: Err(failure),
                kept: None,
                physical_error: None,
                topped,
                sorted: None,
                indexed: None,
            }),
            since,
            error: None,
            sorting: 0,
        });
        let packed = Ticket { worker: 1, job: 2 };
        let unused = db.store.grant(1).unwrap();
        let end = db.store.end();
        db.frozen.push_back(Frozen {
            mem: youngest,
            ticket: Some(packed),
            grant: unused.clone(),
            back: Some(Back {
                ticket: packed,
                result: Ok(crate::trunk::pool::Output {
                    parts: Vec::new(),
                    unused,
                    end,
                    ns: 0,
                    units: 0,
                    read_wait_ns: 0,
                    kept: None,
                }),
                kept: None,
                physical_error: None,
                topped: Vec::new(),
                sorted: None,
                indexed: None,
            }),
            since,
            error: None,
            sorting: 0,
        });
        db
    }

    /// Do: on a shard holding [`older_put_back_younger_failed`]'s two frozen memtables, retire
    /// what is ready, check the extents named, then put.
    /// Expect: the younger job's I/O failure is the answer, every extent is named once again,
    /// and the put is refused with it (A-946, the R26 review's b2: the older memtable, which
    /// retires nothing past it, hid the failure; the job's three extents stayed held,
    /// `CountMismatch`, and later puts were admitted).
    #[test]
    fn a_younger_jobs_failure_is_answered_past_an_older_put_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = older_put_back_younger_failed(dir.path());
        let retired = db.retire_ready();
        assert!(matches!(retired, Err(Error::Io { .. })), "{retired:?}");
        db.check_references().unwrap();
        let put = db.put(b"after", b"v");
        assert!(matches!(put, Err(Error::Io { .. })), "{put:?}");
    }

    /// Do: the same shard's younger memtables given up for the oldest's packing
    /// ([`ShardDb::requeue_younger`]), then the extents checked and a put.
    /// Expect: the same answers: a failed job is no refusal for want of extents to pack around.
    #[test]
    fn a_younger_jobs_failure_is_answered_when_the_oldest_wants_its_extents() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = older_put_back_younger_failed(dir.path());
        let requeued = db.requeue_younger(true);
        assert!(matches!(requeued, Err(Error::Io { .. })), "{requeued:?}");
        db.check_references().unwrap();
        let put = db.put(b"after", b"v");
        assert!(matches!(put, Err(Error::Io { .. })), "{put:?}");
    }

    /// Runs [`segmented_worker_flush`] on a thread waited for at most a minute: the flush
    /// answers `Ok` or `LimitExceeded`, and every extent stays named.
    fn assert_segmented_flush_answers(max_extents: u64, puts: u64) {
        let (done, finished) = std::sync::mpsc::channel();
        let flush =
            std::thread::spawn(move || done.send(segmented_worker_flush(max_extents, puts)));
        // A bound on a hang, not a speed: the flush takes milliseconds.
        let flushed = finished.recv_timeout(std::time::Duration::from_secs(60));
        assert!(
            matches!(
                flushed,
                Ok((Ok(()) | Err(Error::LimitExceeded { .. }), Ok(())))
            ),
            "{max_extents} extents: {flushed:?}"
        );
        flush.join().unwrap().unwrap();
    }

    /// The scenario of [`a_workers_ask_refused_its_growth_is_answered`] up to its flush: the
    /// flush's answer once no job is out, and the reference check after it.
    fn segmented_worker_flush(
        max_extents: u64,
        puts: u64,
    ) -> (Result<(), Error>, Result<(), Error>) {
        use hyper_block::segmented::SegmentedFile;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let segments = |path: &std::path::Path, create: bool| {
            let alignment = Alignment::new(4096).unwrap();
            let opened = if create {
                SegmentedFile::create(path, CachingRequest::Buffered, alignment, 1 << 10)
            } else {
                SegmentedFile::open(path, CachingRequest::Buffered, alignment, 1 << 10)
            };
            opened.map_err(|error| Error::Io {
                op: "open a file kept as segments",
                detail: error.to_string(),
            })
        };
        let config = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents,
        };
        let trunk = TrunkConfig {
            fanout: 2,
            leaf_entries: 16,
        };
        let file = segments(&path, true).unwrap();
        let mut db = ShardDb::create(file, config, 64 * 1024, trunk).unwrap();
        let workers = path.clone();
        db.set_workers(move || segments(&workers, false)).unwrap();
        for i in 0..puts {
            let value = vec![u8::try_from(i & 0xff).unwrap(); 2040];
            if db.put(format!("k-{i:05}").as_bytes(), &value).is_err() {
                break;
            }
        }
        let flushed = db.flush();
        assert!(!db.trunk.workers_out());
        (flushed, db.check_references())
    }

    /// Fault controls for a [`FaultySegmented`] wrapper around [`SegmentedFile`]: arms transient
    /// `grow` or `write_whole` I/O failures without `Arc` or locks.
    struct SegFaults {
        fail_grow: std::sync::atomic::AtomicBool,
        fail_write_whole: std::sync::atomic::AtomicBool,
        grow_calls: std::sync::atomic::AtomicUsize,
        grow_hits: std::sync::atomic::AtomicUsize,
        write_whole_hits: std::sync::atomic::AtomicUsize,
    }

    struct FaultySegmented {
        file: hyper_block::segmented::SegmentedFile,
        faults: &'static SegFaults,
    }

    impl BlockFile for FaultySegmented {
        fn alignment(&self) -> Alignment {
            self.file.alignment()
        }
        fn layout_block(&self) -> Alignment {
            self.file.layout_block()
        }
        fn len(&self) -> Result<u64, hyper_block::DiskError> {
            self.file.len()
        }
        fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<(), hyper_block::DiskError> {
            self.file.read_exact_at(buf, offset)
        }
        fn write_all_at(&self, buf: &[u8], offset: u64) -> Result<(), hyper_block::DiskError> {
            self.file.write_all_at(buf, offset)
        }
        fn sync_data(&self) -> Result<(), hyper_block::DiskError> {
            self.file.sync_data()
        }
        fn fills_new_space(&self) -> bool {
            self.file.fills_new_space()
        }
        fn grows_by_segments(&self) -> bool {
            self.file.grows_by_segments()
        }
        fn grow(&self, len: u64) -> Result<Option<u64>, hyper_block::DiskError> {
            use std::sync::atomic::Ordering::SeqCst;
            self.faults.grow_calls.fetch_add(1, SeqCst);
            if self.faults.fail_grow.load(SeqCst) {
                self.faults.grow_hits.fetch_add(1, SeqCst);
                return Err(Faults::injected("a test's failed segment grow"));
            }
            self.file.grow(len)
        }
        fn write_whole(
            &self,
            offset: u64,
            copies: u64,
            fill: &[u8],
        ) -> Result<(), hyper_block::DiskError> {
            use std::sync::atomic::Ordering::SeqCst;
            if self.faults.fail_write_whole.load(SeqCst) {
                self.faults.write_whole_hits.fetch_add(1, SeqCst);
                return Err(Faults::injected("a test's failed write_whole"));
            }
            self.file.write_whole(offset, copies, fill)
        }
        fn segment_end(&self, offset: u64) -> Result<Option<u64>, hyper_block::DiskError> {
            self.file.segment_end(offset)
        }
    }

    fn run_transient_segment_io_case(fail_write_whole: bool) {
        use std::sync::atomic::Ordering::SeqCst;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seg");
        let faults: &'static SegFaults = Box::leak(Box::new(SegFaults {
            fail_grow: false.into(),
            fail_write_whole: false.into(),
            grow_calls: 0.into(),
            grow_hits: 0.into(),
            write_whole_hits: 0.into(),
        }));
        let inner = hyper_block::segmented::SegmentedFile::create(
            &path,
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
            1 << 10,
        )
        .unwrap();
        let mut db = ShardDb::create(
            FaultySegmented {
                file: inner,
                faults,
            },
            Config {
                page_size: 4096,
                extent_pages: 2,
                max_extents: 64,
            },
            4 * 1024,
            TrunkConfig {
                fanout: 2,
                leaf_entries: 4,
            },
        )
        .unwrap();
        for i in 0..16u64 {
            let side = if i % 2 == 0 { "a" } else { "z" };
            db.put(format!("{side}-{i:04}").as_bytes(), &[7u8; 400])
                .unwrap();
        }
        if fail_write_whole {
            faults.fail_write_whole.store(true, SeqCst);
        } else {
            faults.fail_grow.store(true, SeqCst);
        }
        let mut hit = db.flush();
        for extra in 0..50u64 {
            if hit.is_err() {
                break;
            }
            for j in 0..4u64 {
                if let Err(error) = db.put(format!("m-{extra:03}-{j}").as_bytes(), &[8u8; 400]) {
                    hit = Err(error);
                    break;
                }
            }
            if hit.is_ok() {
                hit = db.flush();
            }
        }
        assert!(matches!(hit, Err(Error::Io { .. })), "{hit:?}");
        let hits = if fail_write_whole {
            faults.write_whole_hits.load(SeqCst)
        } else {
            faults.grow_hits.load(SeqCst)
        };
        assert!(hits > 0, "fault never fired");
        let calls_after_io = faults.grow_calls.load(SeqCst);
        if fail_write_whole {
            let pending = db.store.segments().unwrap().pending.unwrap();
            assert!(
                pending.added,
                "segment added before write_whole must stay marked added"
            );
        }
        faults.fail_grow.store(false, SeqCst);
        faults.fail_write_whole.store(false, SeqCst);
        if fail_write_whole {
            // Admitting the already-added pending segment must only zero-fill it, never re-grow.
            db.store.grow_now(1).unwrap();
            assert_eq!(
                faults.grow_calls.load(SeqCst),
                calls_after_io,
                "retrying an added segment must only zero-fill, not re-grow"
            );
            assert!(db.store.segments().unwrap().pending.is_none());
        }
        db.flush().unwrap();
        for j in 0..24u64 {
            db.put(format!("post-{j:04}").as_bytes(), &[42u8; 700])
                .unwrap();
        }
        db.flush().unwrap();
        db.check_references().unwrap();
    }

    /// Do: on a segmented shard, inject a transient `grow` I/O failure and (on a twin) a
    /// transient `write_whole` I/O failure during inline compaction growth, clear the fault, then
    /// flush, write 24 more entries, flush again and check references inside a hang guard.
    /// Expect: neither case hangs `Trunk::drain` nor wedges capacity; `write_whole` retry skips
    /// `file.grow` because `p.added` was latched immediately after `file.grow` succeeded; both
    /// recover cleanly with `check_references() == Ok(())` (A-946 R29 B1).
    #[test]
    fn r29_b1_transient_segment_growth_io_recovers_without_wedging_or_hanging() {
        for fail_write_whole in [false, true] {
            let (tx, rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                run_transient_segment_io_case(fail_write_whole);
                let _ = tx.send(());
            });
            match rx.recv_timeout(std::time::Duration::from_secs(10)) {
                Ok(()) => handle.join().unwrap(),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    panic!("fail_write_whole={fail_write_whole}: hung in drain");
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    handle.join().unwrap();
                }
            }
        }
    }

    /// Do: (a) fill a 20-extent shard with long keys so `Trunk::save` needs >=2 extents until
    /// `checkpoint` fails `LimitExceeded`, then check references; (b) on a tight shard with
    /// exactly 1 free extent (`capacity() == 1`), call `checkpoint` expecting `LimitExceeded` and
    /// check both `capacity() == 1` and `check_references()`; (c) fail the 1st write (`Trunk::save`)
    /// and on a twin the 2nd write (`Store::checkpoint` map write) with `Error::Io`, and check
    /// references after each.
    /// Expect: zero leaked extents (`check_references() == Ok(())`) in every failure path, and a
    /// failed `checkpoint` with 1 free extent leaves that extent free rather than deferred-free
    /// (A-946 R29 B2 + S2).
    #[test]
    fn r29_b2_failed_checkpoint_and_trunk_save_leak_no_extents_and_keep_last_free_extent() {
        use std::sync::atomic::Ordering::SeqCst;
        // (a) Multi-extent Trunk::save LimitExceeded must leak zero extents.
        let dir_a = tempfile::tempdir().unwrap();
        let file_a = DeviceFile::open(
            &dir_a.path().join("store"),
            true,
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
        )
        .unwrap();
        let cfg_a = Config {
            page_size: 4096,
            extent_pages: 2,
            max_extents: 20,
        };
        let tcfg_a = TrunkConfig {
            fanout: 2,
            leaf_entries: 4,
        };
        let mut db_a = ShardDb::create(file_a, cfg_a, 4 * 1024, tcfg_a).unwrap();
        let mut hit_cp_limit = false;
        for i in 0..400u64 {
            let k = format!(
                "long-pivot-key-prefix-for-large-trunk-image-padding-{i:06}-{}",
                "k".repeat(120)
            )
            .into_bytes();
            let v = vec![u8::try_from(i % 251).unwrap(); 180];
            if db_a.put(&k, &v).is_err() {
                break;
            }
            if i % 8 == 7 {
                if db_a.flush().is_err() {
                    break;
                }
                if let Err(err) = db_a.checkpoint(i + 1) {
                    assert!(matches!(err, Error::LimitExceeded { .. }), "{err:?}");
                    db_a.check_references().unwrap();
                    hit_cp_limit = true;
                    break;
                }
            }
        }
        assert!(hit_cp_limit, "vacuous: never hit checkpoint LimitExceeded");

        // (b) 1 free extent preserved when ShardDb::checkpoint cannot fit image + map.
        let dir_b = tempfile::tempdir().unwrap();
        let mut db_b = engine(dir_b.path());
        db_b.put(b"seed", b"value").unwrap();
        db_b.checkpoint(1).unwrap();
        let cap = usize::try_from(db_b.store.capacity()).unwrap();
        assert!(cap >= 2);
        let held = db_b.store.grant(cap - 1).unwrap();
        assert_eq!(db_b.store.capacity(), 1);
        let refused = db_b.checkpoint(2);
        assert!(
            matches!(refused, Err(Error::LimitExceeded { .. })),
            "{refused:?}"
        );
        assert_eq!(
            db_b.store.capacity(),
            1,
            "failed checkpoint must not burn the last free extent into deferred-free"
        );
        db_b.store.grant_back(&held).unwrap();
        db_b.check_references().unwrap();

        // (c) Write Io inside Trunk::save (nth=0) and Store::checkpoint map write (nth=1).
        for nth in [0usize, 1] {
            let dir_c = tempfile::tempdir().unwrap();
            let faults: &'static Faults = Box::leak(Box::new(Faults {
                reads: UNARMED.into(),
                writes: UNARMED.into(),
            }));
            let file_c = DeviceFile::open(
                &dir_c.path().join("store"),
                true,
                CachingRequest::Buffered,
                Alignment::new(4096).unwrap(),
            )
            .unwrap();
            let mut db_c = ShardDb::create(
                Faulty {
                    file: file_c,
                    faults,
                },
                Config {
                    page_size: 4096,
                    extent_pages: 2,
                    max_extents: 64,
                },
                8 * 1024,
                TrunkConfig {
                    fanout: 2,
                    leaf_entries: 8,
                },
            )
            .unwrap();
            db_c.put(b"k1", b"v1").unwrap();
            db_c.flush().unwrap();
            faults.writes.store(nth, SeqCst);
            let cp = db_c.checkpoint(1);
            faults.writes.store(UNARMED, SeqCst);
            assert!(matches!(cp, Err(Error::Io { .. })), "nth={nth}: {cp:?}");
            db_c.check_references()
                .unwrap_or_else(|e| panic!("nth={nth}: {e:?}"));
        }
    }

    /// Do: (a) fence a shard via a write I/O failure inside `checkpoint` while `mem` is empty and
    /// `trunk` is idle, then call `flush`, `maintain`, `checkpoint` and `idle_step`; (b) latch
    /// `terminal_error` on an unfenced shard, then call `flush`, `maintain`, `checkpoint`,
    /// `idle_step`, `flush_paced` and `checkpoint_paced`.
    /// Expect: every call refuses `Error::Io` instead of bypassing the fence or latched failure
    /// (A-946 R29 B3).
    #[test]
    fn r29_b3_fenced_or_failed_shard_refuses_flush_maintain_checkpoint_and_idle_step() {
        use std::sync::atomic::Ordering::SeqCst;
        // (a) Fenced store with empty mem and idle trunk.
        let dir_a = tempfile::tempdir().unwrap();
        let faults: &'static Faults = Box::leak(Box::new(Faults {
            reads: UNARMED.into(),
            writes: UNARMED.into(),
        }));
        let file_a = DeviceFile::open(
            &dir_a.path().join("store"),
            true,
            CachingRequest::Buffered,
            Alignment::new(4096).unwrap(),
        )
        .unwrap();
        let mut db_a = ShardDb::create(
            Faulty {
                file: file_a,
                faults,
            },
            Config {
                page_size: 4096,
                extent_pages: 2,
                max_extents: 64,
            },
            8 * 1024,
            TrunkConfig {
                fanout: 2,
                leaf_entries: 8,
            },
        )
        .unwrap();
        db_a.put(b"k1", b"v1").unwrap();
        db_a.flush().unwrap();
        faults.writes.store(0, SeqCst);
        let cp = db_a.checkpoint(1);
        faults.writes.store(UNARMED, SeqCst);
        assert!(matches!(cp, Err(Error::Io { .. })), "{cp:?}");
        assert!(matches!(db_a.flush(), Err(Error::Io { .. })));
        assert!(matches!(db_a.maintain(u64::MAX), Err(Error::Io { .. })));
        assert!(matches!(db_a.checkpoint(2), Err(Error::Io { .. })));
        assert!(matches!(db_a.idle_step(1), Err(Error::Io { .. })));
        assert!(matches!(db_a.flush_paced(1), Err(Error::Io { .. })));
        assert!(matches!(db_a.checkpoint_paced(2, 1), Err(Error::Io { .. })));

        // (b) Latched terminal_error on an unfenced shard.
        let dir_b = tempfile::tempdir().unwrap();
        let mut db_b = engine(dir_b.path());
        db_b.terminal_error = Some(Error::Io {
            op: "injected terminal",
            detail: "latched".into(),
        });
        assert!(matches!(db_b.flush(), Err(Error::Io { .. })));
        assert!(matches!(db_b.maintain(u64::MAX), Err(Error::Io { .. })));
        assert!(matches!(db_b.checkpoint(1), Err(Error::Io { .. })));
        assert!(matches!(db_b.idle_step(1), Err(Error::Io { .. })));
        assert!(matches!(db_b.flush_paced(1), Err(Error::Io { .. })));
        assert!(matches!(db_b.checkpoint_paced(1, 1), Err(Error::Io { .. })));
    }

    /// Flat slice-backed [`SortedBatch`] test implementation exercising borrowed-slice commits and
    /// precomputed `key_hash` without going through `BTreeMap`.
    struct SliceBatch {
        entries: Vec<(Vec<u8>, Option<Vec<u8>>, u64)>,
        declared_bounds: Option<(Vec<u8>, Vec<u8>)>,
    }

    impl SliceBatch {
        fn from_map(map: &BTreeMap<Vec<u8>, Option<Vec<u8>>>) -> Self {
            let entries = map
                .iter()
                .map(|(k, v)| (k.clone(), v.clone(), key_hash(k)))
                .collect();
            Self {
                entries,
                declared_bounds: None,
            }
        }
    }

    impl SortedBatch for SliceBatch {
        fn len(&self) -> usize {
            self.entries.len()
        }

        fn bounds(&self) -> Option<(&[u8], &[u8])> {
            if let Some((first, last)) = &self.declared_bounds {
                return Some((first.as_slice(), last.as_slice()));
            }
            let (first, _, _) = self.entries.first()?;
            let (last, _, _) = self.entries.last()?;
            Some((first.as_slice(), last.as_slice()))
        }

        fn visit<'a>(
            &'a self,
            mut emit: impl FnMut(&'a [u8], Option<&'a [u8]>, u64) -> Result<(), Error>,
        ) -> Result<(), Error> {
            for (k, v, h) in &self.entries {
                emit(k.as_slice(), v.as_deref(), *h)?;
            }
            Ok(())
        }
    }

    /// Do: commit flat [`SliceBatch`]es covering (a) memtable direct-run, (b) rotated memtable,
    /// (c) packed branch, and (d) abort + `check_references`, comparing `rows()` and `get_hashed()`
    /// against `get()` and a serial `BTreeMap` oracle at every step.
    /// Expect: every path produces identical visible rows and `get_hashed` parity with zero extent
    /// leaks.
    #[test]
    fn sorted_batch_commits_memtable_rotation_branch_and_abort_with_get_hashed_parity() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = engine(dir.path());
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

        // (a) Small batch directly into the memtable as a sorted run.
        let small_map = puts("a", 12, 20);
        let small = SliceBatch::from_map(&small_map);
        let prepared = db.prepare_sorted_batch(&small).unwrap();
        db.commit_sorted_batch(prepared, &small).unwrap();
        model = applied(model, &small_map);
        assert_eq!(rows(&mut db), model);

        // (b) Second batch that rotates the memtable and deletes half of the first batch.
        let mut rot_map = puts("b", 60, 40);
        for i in (0..12u64).step_by(2) {
            rot_map.insert(format!("a-{i:06}").into_bytes(), None);
        }
        let rot = SliceBatch::from_map(&rot_map);
        let prepared = db.prepare_sorted_batch(&rot).unwrap();
        db.commit_sorted_batch(prepared, &rot).unwrap();
        model = applied(model, &rot_map);
        assert_eq!(rows(&mut db), model);

        // (c) Large batch past MEM packed directly as its own branch.
        let large_map = puts("c", 350, 40);
        let large = SliceBatch::from_map(&large_map);
        let prepared = db.prepare_sorted_batch(&large).unwrap();
        db.commit_sorted_batch(prepared, &large).unwrap();
        model = applied(model, &large_map);
        assert_eq!(rows(&mut db), model);

        // (d) Aborted large sorted batch leaves rows and extent refs unchanged.
        let aborted_map = puts("d", 350, 40);
        let aborted = SliceBatch::from_map(&aborted_map);
        let prepared = db.prepare_sorted_batch(&aborted).unwrap();
        db.abort_batch(prepared).unwrap();
        assert_eq!(rows(&mut db), model);

        // Verify `get_hashed` parity against `get` and the model for live and deleted keys.
        let (mut v1, mut v2) = (Vec::new(), Vec::new());
        for (k, expected) in &model {
            assert!(db.get(k, &mut v1).unwrap());
            assert!(db.get_hashed(k, key_hash(k), &mut v2).unwrap());
            assert_eq!(&v1, expected);
            assert_eq!(&v2, expected);
        }
        for i in (0..12u64).step_by(2) {
            let deleted = format!("a-{i:06}").into_bytes();
            assert!(!db.get(&deleted, &mut v1).unwrap());
            assert!(!db.get_hashed(&deleted, key_hash(&deleted), &mut v2).unwrap());
        }
        db.flush().unwrap();
        db.check_references().unwrap();
    }

    /// Do: pass an unsorted `SliceBatch`, a duplicate-key `SliceBatch`, a `SliceBatch` with false
    /// `bounds()`, and a mismatched batch length between `prepare_sorted_batch` and
    /// `commit_sorted_batch`.
    /// Expect: every malformed batch is refused `Error::InvalidArgument` with zero mutation.
    #[test]
    fn sorted_batch_refuses_unsorted_duplicate_bad_bounds_and_mismatched_commit() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = engine(dir.path());
        db.put(b"seed", b"1").unwrap();
        let before = rows(&mut db);

        let unsorted = SliceBatch {
            entries: vec![
                (b"k2".to_vec(), Some(b"v2".to_vec()), key_hash(b"k2")),
                (b"k1".to_vec(), Some(b"v1".to_vec()), key_hash(b"k1")),
            ],
            declared_bounds: Some((b"k1".to_vec(), b"k2".to_vec())),
        };
        assert!(matches!(
            db.prepare_sorted_batch(&unsorted),
            Err(Error::InvalidArgument { .. })
        ));

        let duplicate = SliceBatch {
            entries: vec![
                (b"k1".to_vec(), Some(b"v1".to_vec()), key_hash(b"k1")),
                (b"k1".to_vec(), Some(b"v2".to_vec()), key_hash(b"k1")),
            ],
            declared_bounds: None,
        };
        assert!(matches!(
            db.prepare_sorted_batch(&duplicate),
            Err(Error::InvalidArgument { .. })
        ));

        let bad_bounds = SliceBatch {
            entries: vec![
                (b"k1".to_vec(), Some(b"v1".to_vec()), key_hash(b"k1")),
                (b"k2".to_vec(), Some(b"v2".to_vec()), key_hash(b"k2")),
            ],
            declared_bounds: Some((b"k0".to_vec(), b"k2".to_vec())),
        };
        assert!(matches!(
            db.prepare_sorted_batch(&bad_bounds),
            Err(Error::InvalidArgument { .. })
        ));

        let valid = SliceBatch::from_map(&puts("m", 3, 10));
        let other = SliceBatch::from_map(&puts("m", 4, 10));
        let prepared = db.prepare_sorted_batch(&valid).unwrap();
        assert!(matches!(
            db.commit_sorted_batch(prepared, &other),
            Err(Error::InvalidArgument { .. })
        ));
        assert_eq!(rows(&mut db), before);
    }

    /// Do: prepare a `Prepared::Branch` batch with the record cache enabled, then fail `visit`
    /// during `commit_sorted_batch` record-cache invalidation.
    /// Expect: `commit_sorted_batch` returns the visit error, leaves existing rows unchanged, and
    /// releases every extent owned by the branch (`check_references` passes).
    #[test]
    fn commit_sorted_batch_releases_branch_extents_on_visit_error() {
        struct FailOnThirdVisit {
            entries: Vec<(Vec<u8>, Option<Vec<u8>>, u64)>,
            calls: std::cell::Cell<usize>,
        }
        impl SortedBatch for FailOnThirdVisit {
            fn len(&self) -> usize {
                self.entries.len()
            }
            fn bounds(&self) -> Option<(&[u8], &[u8])> {
                let first = self.entries.first()?.0.as_slice();
                let last = self.entries.last()?.0.as_slice();
                Some((first, last))
            }
            fn visit<'a>(
                &'a self,
                mut emit: impl FnMut(&'a [u8], Option<&'a [u8]>, u64) -> Result<(), Error>,
            ) -> Result<(), Error> {
                let n = self.calls.get();
                self.calls.set(n.saturating_add(1));
                if n >= 2 {
                    return Err(Error::InvalidArgument {
                        what: "simulated visit failure during commit",
                    });
                }
                for (k, v, h) in &self.entries {
                    emit(k.as_slice(), v.as_deref(), *h)?;
                }
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut db = engine(dir.path());
        db.set_record_cache(64 * 1024);
        db.put(b"seed", b"1").unwrap();
        let before = rows(&mut db);

        let large_map = puts("branch", 350, 40);
        let batch = FailOnThirdVisit {
            entries: large_map
                .iter()
                .map(|(k, v)| (k.clone(), v.clone(), key_hash(k)))
                .collect(),
            calls: std::cell::Cell::new(0),
        };
        let prepared = db.prepare_sorted_batch(&batch).unwrap();
        assert!(matches!(
            db.commit_sorted_batch(prepared, &batch),
            Err(Error::InvalidArgument { .. })
        ));
        assert_eq!(rows(&mut db), before);
        db.check_references().unwrap();

        // Non-empty `Prepared::Memtable` committed with a batch reporting `bounds() == None` must
        // be refused rather than silently returning `Ok(())`.
        struct NoBoundsBatch(usize);
        impl SortedBatch for NoBoundsBatch {
            fn len(&self) -> usize {
                self.0
            }
            fn bounds(&self) -> Option<(&[u8], &[u8])> {
                None
            }
            fn visit<'a>(
                &'a self,
                _emit: impl FnMut(&'a [u8], Option<&'a [u8]>, u64) -> Result<(), Error>,
            ) -> Result<(), Error> {
                Ok(())
            }
        }
        let small = SliceBatch::from_map(&puts("nb", 2, 8));
        let prepared_mem = db.prepare_sorted_batch(&small).unwrap();
        assert!(matches!(
            db.commit_sorted_batch(prepared_mem, &NoBoundsBatch(2)),
            Err(Error::InvalidArgument { .. })
        ));
        assert_eq!(rows(&mut db), before);
    }
}
