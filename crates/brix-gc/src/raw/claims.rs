//! Keeping enough address space free for the next collection.
//!
//! A collection copies young objects before it frees any, so it needs free
//! blocks for all of them, should they all survive. A heap that used up its
//! blocks could not collect any more, even if it held nothing but garbage.
//!
//! A mutator therefore *claims* blocks before it allocates ([`RawHeap::claim`]).
//! A claim succeeds if, with every claimed block in use, a collection would still
//! find the blocks it needs. If it fails, the mutator runs a compacting collection
//! and claims again ([`RawHeap::claim_after_compaction`]); that the heap is out of
//! memory is only decided there, with no garbage left. Mutators that share their
//! spare chunks share the account as well, so they cannot all count on the same
//! blocks.
//!
//! What a claim has to cover depends on the size of nursery chunks, as a batch of
//! allocations can open several. When memory is short, chunks are therefore a
//! single block. Otherwise a small heap would be used up by what many mutators
//! claim, not by what they allocate.
//!
//! The account covers the heaps that are collected together. Others in the same
//! process can still take the blocks that this one left free, and its next
//! collection then fails without having changed anything.

use super::*;
use crate::range::{self, RangeError};

/// The chunks that one batch of allocations can open beyond what its size calls
/// for: a last, partly filled one for each kind it allocates.
const PARTIAL_CHUNKS: usize = 6;
/// Claimed in addition, so that most batches find their chunks claimed already
/// and do not take the lock.
const CHUNKS_AHEAD: usize = 2;
/// With less than this part of the capacity left after a compacting collection,
/// the heap counts as full: it would collect over and over for the little
/// memory each collection finds.
const LEAST_FREE: usize = 16;

/// Objects that are to be allocated without a collection in between.
#[derive(Clone, Copy, Debug, Default)]
pub struct Batch {
    /// The sum of their extents.
    pub bytes: usize,
    /// The extent of the largest, or more. Only one that is larger than the smallest
    /// nursery chunk makes a difference: it needs free blocks that are next to each
    /// other.
    pub largest: usize,
}

impl Batch {
    /// A single object.
    pub fn one(extent: usize) -> Self {
        Self {
            bytes: extent,
            largest: extent,
        }
    }

    /// Adds `count` objects of this extent.
    pub fn add(&mut self, extent: usize, count: usize) -> Result<()> {
        self.bytes = extent
            .checked_mul(count)
            .and_then(|bytes| bytes.checked_add(self.bytes))
            .ok_or(Error::AllocationTooLarge)?;
        self.largest = self.largest.max(extent);
        Ok(())
    }
}

/// What has to stay free, in bytes of blocks.
#[derive(Default)]
pub(super) struct Claims {
    /// For copies of everything in the nurseries.
    copies: usize,
    /// For allocations that mutators are about to make, and the copies of those.
    promised: usize,
    /// How many mutators have asked for a claim since the last collection, and
    /// how many did before it.
    mutators: usize,
    mutators_before: usize,
}

fn whole_blocks(bytes: usize) -> usize {
    bytes.div_ceil(BLOCK).saturating_mul(BLOCK)
}

/// What `pending` bytes in new objects and their copies can take, if they also
/// open `chunks` chunks without filling them. The objects of a batch are large and
/// have a run each, or are much smaller than a chunk: half as much again covers the
/// rounding of each of the two.
fn claim_size(chunk: usize, chunks: usize, pending: usize) -> usize {
    (whole_blocks(chunk) + copies(chunk, false))
        .saturating_mul(chunks)
        .saturating_add(pending.saturating_mul(3))
}

/// The most that old slabs for the objects of a nursery chunk can take.
fn copies(chunk: usize, single_object: bool) -> usize {
    if single_object {
        // Size classes round up by a quarter.
        whole_blocks(chunk.saturating_add(chunk / 4))
    } else {
        // An object of just over half a block gets a whole one.
        whole_blocks(chunk).saturating_mul(2)
    }
}

impl Claims {
    /// A collection has emptied the nurseries. No mutator was between a claim and
    /// the allocation it was for.
    pub fn reset(&mut self) {
        *self = Self {
            mutators_before: self.mutators,
            ..Self::default()
        };
    }

    /// Enough for every other mutator to have a claim with the smallest chunks,
    /// and then to allocate as much again.
    fn for_others(&self, smallest_chunk: usize) -> usize {
        let others = self.mutators.max(self.mutators_before).saturating_sub(1);
        claim_size(smallest_chunk, PARTIAL_CHUNKS, 0).saturating_mul(2 * others)
    }
}

impl SpareChunks {
    /// Frees the spare chunks. False if there were none.
    pub(super) fn release(&mut self) -> bool {
        let any = !self.runs.is_empty();
        self.runs.clear();
        any
    }

    /// Free blocks, in bytes, including those of the spare chunks.
    fn available(&self) -> usize {
        let spare = self.runs.len() * self.layout.map_or(0, |layout| whole_blocks(layout.size()));
        self.budget.available().saturating_add(spare)
    }
}

impl RawHeap {
    /// Another heap is about to collect this one's nursery.
    pub(super) fn give_up_claim(&mut self) {
        self.spare.lock().claims.promised -= self.promised;
        self.promised = 0;
        self.counted = false;
    }

    /// Opens a nursery chunk that an object of this extent fits into.
    pub(super) fn refill(&mut self, kind: usize, extent: usize) -> Result<()> {
        let mut bytes = self.chunk_bytes.max(extent);
        let smallest_chunk = self.smallest_chunk();
        let mut spare = self.spare.lock();
        match self.spaces[kind].add_chunk(bytes, &mut spare) {
            // A claim counts free blocks, and these may be too scattered for a large
            // chunk. Small ones then have to do until the next claim.
            Err(Error::AddressSpace(_)) if smallest_chunk.max(extent) < bytes => {
                self.chunk_bytes = smallest_chunk;
                bytes = smallest_chunk.max(extent);
                self.spaces[kind].add_chunk(bytes, &mut spare)?;
            }
            added => added?,
        }
        let copies = copies(bytes, bytes > self.chunk_bytes);
        let used = (whole_blocks(bytes) + copies).min(self.promised);
        self.promised -= used;
        spare.claims.promised -= used;
        spare.claims.copies += copies;
        self.capacity = self.capacity.saturating_add(bytes);
        Ok(())
    }

    /// Before allocating `pending`: whether there is room for it and for the
    /// collection after it.
    /// If not, run a compacting collection and call
    /// [`RawHeap::claim_after_compaction`].
    #[inline]
    pub fn claim(&mut self, pending: Batch) -> bool {
        // The common case. A large object also needs a free run of its size.
        if pending.largest <= self.smallest_chunk()
            && self.promised >= claim_size(self.chunk_bytes, PARTIAL_CHUNKS, pending.bytes)
        {
            return true;
        }
        self.try_claim(pending, 0).is_ok()
    }

    /// [`RawHeap::claim`] when a compacting collection has just ended and no
    /// mutator has run since. Fails if the heap is as good as full: if this
    /// mutator or the others would soon have to compact it again.
    pub fn claim_after_compaction(&mut self, pending: Batch) -> Result<()> {
        // Large objects may need the blocks in one piece, and the error should
        // not count them as used.
        let (capacity, for_others) = {
            let mut spare = self.spare.lock();
            spare.release();
            let for_others = spare.claims.for_others(self.smallest_chunk());
            (spare.budget.capacity(), for_others)
        };
        // Not `self.threshold`: another heap may be the one that collects.
        let nursery = self
            .config
            .steady_threshold_bytes
            .unwrap_or(self.config.threshold_bytes);
        let least = (capacity / LEAST_FREE).min(nursery.saturating_mul(2));
        self.try_claim(pending, least.max(for_others))
            .map_err(Error::from)
    }

    fn smallest_chunk(&self) -> usize {
        self.config.chunk_bytes.min(BLOCK)
    }

    /// Replaces this heap's claim, provided that `least` bytes stay free. Settles
    /// the size of the chunks that it covers.
    #[cold]
    fn try_claim(&mut self, pending: Batch, least: usize) -> std::result::Result<(), RangeError> {
        let for_others = {
            let claims = &mut self.spare.lock().claims;
            claims.mutators += usize::from(!self.counted);
            self.counted = true;
            claims.for_others(self.smallest_chunk())
        };
        // Large chunks must not take the room that others need for small ones.
        let (chunks, chunk) = (PARTIAL_CHUNKS + CHUNKS_AHEAD, self.config.chunk_bytes);
        self.claim_chunks(pending, chunks, chunk, least.max(for_others))
            .or_else(|_| self.claim_chunks(pending, PARTIAL_CHUNKS, self.smallest_chunk(), least))
    }

    fn claim_chunks(
        &mut self,
        pending: Batch,
        chunks: usize,
        chunk_bytes: usize,
        least: usize,
    ) -> std::result::Result<(), RangeError> {
        let claim = claim_size(chunk_bytes, chunks, pending.bytes);
        let mut spare = self.spare.lock();
        let claims = &mut spare.claims;
        let before = claims.promised;
        claims.promised = (before - self.promised).saturating_add(claim);
        let needed = claims
            .promised
            .saturating_add(claims.copies)
            .saturating_add(self.slack)
            .saturating_add(least);
        let room = if needed > spare.available() {
            Err(spare.budget.shortage(needed))
        } else if pending.largest > self.smallest_chunk() {
            // The object, and its copy in the old generation. That there is a run for
            // a chunk of more than one object is not checked: see `refill`.
            let copy = pending.largest.saturating_add(pending.largest / 4);
            range::find_runs(Region::Other, [pending.largest, copy])
        } else {
            Ok(())
        };
        match room {
            Ok(()) => {
                self.promised = claim;
                self.chunk_bytes = chunk_bytes;
            }
            Err(_) => spare.claims.promised = before,
        }
        room
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe fn no_edges(_: Pointer, _: usize, _: &mut Tracer<'_>) {}

    static KINDS: [Descriptor; 3] = [
        Descriptor {
            name: "bytes",
            fixed_size: None,
            alignment: 8,
            trace: no_edges,
            drop: None,
        },
        Descriptor {
            name: "cell",
            fixed_size: Some(24),
            alignment: 8,
            trace: no_edges,
            drop: None,
        },
        Descriptor {
            name: "awkward",
            fixed_size: Some(40_000),
            alignment: 8,
            trace: no_edges,
            drop: None,
        },
    ];

    /// A compacting collection of all nurseries together.
    fn compact(heaps: &mut [RawHeap], roots: &mut [Pointer]) {
        let (first, others) = heaps.split_first_mut().unwrap();
        // SAFETY: the heaps are one graph without edges, and these are its roots.
        unsafe {
            for other in others {
                first.absorb_nursery(other).unwrap();
            }
            let trace = |tracer: &mut Tracer<'_>| {
                roots.iter_mut().for_each(|root| tracer.visit(root));
            };
            first.collect(trace, |_| {}).unwrap();
        }
    }

    /// Each of the 20 would like 48 MiB of the 128.
    #[test]
    fn many_mutators_make_progress_or_learn_that_the_heap_is_full() {
        const MIB: usize = 1 << 20;
        const OBJECT: usize = 1 << 10;
        let mut full_from = None;
        for live in [0, 30, 50, 60, 70, 90] {
            let config = Config {
                workers: 1,
                chunk_bytes: 2 * MIB,
                block_limit_bytes: Some(128 * MIB),
                threshold_bytes: usize::MAX,
                ..Config::default()
            };
            let pool = SpareChunkPool::new(&config);
            let mut heaps: Vec<_> = (0..20)
                .map(|_| RawHeap::with_spare_chunks(config, &KINDS, pool.clone()).unwrap())
                .collect();
            let mut roots = Vec::new();
            let mut compactions = 0;
            let mut full = false;
            // First what stays alive, then garbage.
            'run: for turn in 0..(live + 64) * MIB / (64 * OBJECT) {
                let heap = turn % heaps.len();
                for _ in 0..64 {
                    if !heaps[heap].claim(Batch::one(OBJECT)) {
                        compactions += 1;
                        assert!(compactions < 40, "{live} MiB live: turn {turn}");
                        compact(&mut heaps, &mut roots);
                        if heaps[heap]
                            .claim_after_compaction(Batch::one(OBJECT))
                            .is_err()
                        {
                            full = true;
                            break 'run;
                        }
                    }
                    // SAFETY: nothing reads the contents, and there are no edges.
                    let object = unsafe { heaps[heap].allocate_slow(0, OBJECT - 8).unwrap() };
                    if turn < live * MIB / (64 * OBJECT) {
                        roots.push(object);
                    }
                }
            }
            match full_from {
                None if full => full_from = Some(live),
                Some(less) => assert!(full, "full with {less} MiB, but not with {live}"),
                None => {}
            }
        }
        assert!(full_from > Some(50), "{full_from:?}");
    }

    /// The slabs that eight workers fill in part take more than such a heap has
    /// free. One worker needs far fewer.
    #[test]
    fn a_small_heap_with_objects_of_every_size_goes_on_collecting() {
        let config = Config {
            workers: 8,
            block_limit_bytes: Some(16 << 20),
            threshold_bytes: usize::MAX,
            ..Config::default()
        };
        let mut heaps = [RawHeap::new(config, &KINDS).unwrap()];
        // SAFETY: the trace callback does nothing.
        unsafe { heaps[0].enable_parallel_tracing() };
        let classes = (8..16).flat_map(|power| (4..8).map(move |quarter| quarter << (power - 2)));
        let sizes: Vec<usize> = classes.chain([1000; 200]).collect();
        let mut with_one_worker = 0;
        for _ in 0..300 {
            for &bytes in &sizes {
                let [heap] = &mut heaps;
                let batch = Batch::one(heap.allocation_extent(0, bytes).unwrap());
                if !heap.claim(batch) {
                    compact(&mut heaps, &mut []);
                    let [heap] = &mut heaps;
                    heap.claim_after_compaction(batch).unwrap();
                    with_one_worker += usize::from(heap.stats().last_collection_workers == 1);
                }
                // SAFETY: nothing reads the contents, and there are no edges.
                unsafe { heaps[0].allocate_slow(0, bytes).unwrap() };
            }
        }
        assert!(with_one_worker > 0);
    }

    /// The reservation itself is the measure: whatever was allocated, a
    /// collection in which everything survives takes no more than was claimed.
    #[test]
    fn no_collection_needs_more_than_was_kept_free() {
        for workers in [1, 4, 8] {
            for chunk_bytes in [4096, 64 << 10, 2 << 20] {
                for (kind, bytes) in [
                    (0, 1),
                    (0, 9),
                    (0, 1025),
                    (0, 20_481),
                    (0, 32_768),
                    (0, 32_776),
                    (0, 65_536),
                    (0, 65_544),
                    (0, 3_000_000),
                    (1, 24),
                    (2, 40_000),
                ] {
                    let config = Config {
                        workers,
                        chunk_bytes,
                        ..Config::default()
                    };
                    let mut heap = RawHeap::new(config, &KINDS).unwrap();
                    // SAFETY: the trace callback does nothing.
                    unsafe { heap.enable_parallel_tracing() };
                    let mut roots = Vec::new();
                    let mut allocated = 0;
                    while allocated < 6 << 20 {
                        let extent = heap.allocation_extent(kind, bytes).unwrap();
                        assert!(heap.claim(Batch::one(extent)));
                        // SAFETY: nothing reads the contents, and there are no edges.
                        roots.push(unsafe { heap.allocate_slow(kind, bytes).unwrap() });
                        allocated += extent;
                    }
                    let (used, needed) = {
                        let spare = heap.spare.lock();
                        (spare.budget.used(), spare.claims.copies + heap.slack)
                    };
                    let peak = std::cell::Cell::new(0);
                    let budget = heap.spare.lock().budget.clone();
                    // SAFETY: every object is a root.
                    unsafe {
                        heap.collect_minor(
                            |tracer| {
                                peak.set(budget.used());
                                roots.iter_mut().for_each(|root| tracer.visit(root));
                            },
                            |_| {},
                        )
                    }
                    .unwrap();
                    assert!(
                        peak.get() - used <= needed,
                        "{workers} workers, chunks of {chunk_bytes}, kind {kind}, {bytes} bytes: \
                         {} taken, {needed} kept",
                        peak.get() - used
                    );
                }
            }
        }
    }
}
