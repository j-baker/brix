//! Parallel heap adapter. Each mutator retains its own bump allocator and
//! temporary roots. At a rendezvous their nurseries are transferred into the
//! coordinator's RawHeap, which owns the common old generation, and one
//! collection traces all roots and remembered writes.

use super::*;
use crate::parallel::{
    wait::{WaitError, WaitRegistry},
    world::World,
    Claim, WorkerId,
};
use std::cell::{Cell as LocalCell, UnsafeCell};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Keeps a value on cache lines of its own (processors fetch them in pairs).
#[repr(align(128))]
struct OwnLine<T>(T);

struct Budget {
    /// Every worker keeps adding to this. The other fields hardly ever change
    /// and are read all the time, so they must not share its cache line.
    allocated: OwnLine<AtomicUsize>,
    threshold: AtomicUsize,
    stress: bool,
}

/// Owners a worker's barrier log keeps room for across collections (1 MiB).
/// A longer log, from a cycle that changed unusually many old objects, would
/// otherwise stay allocated, mostly unused, for the rest of the run.
const RETAINED_BARRIERS: usize = 1 << 17;

pub(crate) struct LocalRaw {
    heap: RawHeap,
    dirty: Vec<NonNull<u8>>,
    observed: LocalCell<usize>,
    budget: Arc<Budget>,
    stats: Stats,
}

impl Deref for LocalRaw {
    type Target = RawHeap;
    fn deref(&self) -> &RawHeap {
        &self.heap
    }
}
impl DerefMut for LocalRaw {
    fn deref_mut(&mut self) -> &mut RawHeap {
        &mut self.heap
    }
}
impl LocalRaw {
    pub fn stats(&self) -> &Stats {
        &self.stats
    }
    // barrier-audit: the parallel heap defers barriers. Mutators record dirty
    // owners here (from `publish` and the shared `env_set`/`env_set_up`); the
    // rendezvous in `Shared::collect` replays them into the coordinator's
    // RawHeap before any tracing. No other code records or replays edges.
    // A collection traces every reachable young object, so only old owners need
    // recording, and most are young: a thunk is usually evaluated soon after it
    // was made. Only the coordinator's heap owns old objects, so a worker asks
    // the address range. Its answer stays true until the next rendezvous, which
    // every worker leaves through the world's mutex, and no caller reaches a
    // safepoint between barrier and store.
    pub fn write_barrier(&mut self, owner: NonNull<u8>) {
        if brix_gc::range::may_be_old(owner) {
            self.dirty.push(owner);
        }
    }
    /// Called when a nursery space needs another chunk. The common budget
    /// counts the bytes workers have allocated, as the serial collector's
    /// trigger does, not the chunks they hold: every worker keeps a chunk per
    /// kind across collections, and counting those left a pool of twenty
    /// workers almost no budget (a collection per few megabytes allocated).
    /// A worker's allocations since its last refill are the bounded slack.
    pub fn collection_due(&self, pending: usize) -> bool {
        let occupied = self.heap.young_bytes();
        let previous = self.observed.replace(occupied);
        let extra = occupied
            .checked_sub(previous)
            .expect("nursery accounting resets at GC");
        let total = if extra == 0 {
            self.budget.allocated.0.load(Ordering::Relaxed)
        } else {
            self.budget
                .allocated
                .0
                .fetch_add(extra, Ordering::Relaxed)
                .saturating_add(extra)
        };
        self.budget.stress
            || total.saturating_add(pending) > self.budget.threshold.load(Ordering::Relaxed)
    }
}

pub(crate) struct Local<'h> {
    pub raw: LocalRaw,
    pub registry: Rc<RootRegistry<'h>>,
    pub weak_seen: WeakSeen,
    pub visited: Vec<Weak<RefCell<HashSet<Address>>>>,
}

pub(super) struct Storage<'h>(UnsafeCell<Local<'h>>);

// SAFETY: a registered worker exclusively accesses its Local while active.
// The collector may access all Locals only inside World::collect, after every
// worker has dropped views and parked. A slot is reused only after its worker
// exits, leaving no temporary roots or borrowed views. Persistent roots use
// the separately synchronized shared registry.
unsafe impl Send for Storage<'_> {}
unsafe impl Sync for Storage<'_> {}

pub(super) struct Shared<'h> {
    world: Arc<World>,
    waits: Arc<WaitRegistry>,
    locals: Mutex<Vec<Option<Arc<Storage<'h>>>>>,
    pub roots: raw_roots::shared::Registry<'h>,
    budget: Arc<Budget>,
    /// Large byte blocks by content, whichever worker built them. Locked only
    /// for a lookup or an insertion, never across a safepoint, so the collector
    /// never waits for a stopped worker to release it.
    pub(super) shared_bytes: Mutex<SharedBytes>,
    /// Locked by the coordinator for a whole collection, and by a worker only
    /// before it evaluates anything.
    pub(super) environments: Mutex<Environments>,
    context_table: Arc<ContextTable>,
    config: Config,
    collections: AtomicUsize,
    /// How many of them were asked to compact.
    compactions: AtomicUsize,
    /// How many thunks background work gave back after a collection had run
    /// since it claimed them.
    #[cfg(test)]
    restored_late: Arc<AtomicUsize>,
    /// Every worker's nursery takes its chunks from this pool, which the
    /// coordinator's collections refill.
    spare: brix_gc::raw::SpareChunkPool,
}

impl<'h> Deref for Heap<'h> {
    type Target = Local<'h>;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.storage.0.get() }
    }
}
impl DerefMut for Heap<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.storage.0.get() }
    }
}

pub(super) unsafe fn new<'h>(config: Config, workers: usize) -> Result<Heap<'h>> {
    let config = Config {
        cell_kind: Some(CELL),
        ..config
    };
    let shared = Arc::new(Shared {
        world: World::new(workers),
        waits: Arc::new(WaitRegistry::new(workers)),
        locals: Mutex::new((0..workers).map(|_| None).collect()),
        roots: unsafe { raw_roots::shared::Registry::new(&ROOT_DESCRIPTORS) },
        budget: Arc::new(Budget {
            allocated: OwnLine(AtomicUsize::new(0)),
            threshold: AtomicUsize::new(config.threshold_bytes),
            stress: config.stress,
        }),
        shared_bytes: Mutex::default(),
        environments: Mutex::new(Environments::new(&config)?),
        context_table: Arc::new(ContextTable::new()),
        config,
        collections: AtomicUsize::new(0),
        compactions: AtomicUsize::new(0),
        #[cfg(test)]
        restored_late: Arc::default(),
        spare: brix_gc::raw::SpareChunkPool::new(&config),
    });
    attach(shared, WorkerId::from_index(0))
}

fn attach<'h>(shared: Arc<Shared<'h>>, worker: WorkerId) -> Result<Heap<'h>> {
    let mutator = shared.world.enter(worker);
    let storage = {
        let mut locals = shared.locals.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(storage) = &locals[worker.index()] {
            storage.clone()
        } else {
            let mut raw =
                RawHeap::with_spare_chunks(shared.config, &DESCRIPTORS, shared.spare.clone())?;
            // SAFETY: as in the serial heap's `new_for_brand`.
            unsafe { raw.enable_parallel_tracing() };
            let storage = Arc::new(Storage(UnsafeCell::new(Local {
                raw: LocalRaw {
                    heap: raw,
                    dirty: Vec::new(),
                    observed: LocalCell::new(0),
                    budget: shared.budget.clone(),
                    stats: Stats::default(),
                },
                registry: Rc::new(unsafe { RootRegistry::new(&ROOT_DESCRIPTORS) }),
                weak_seen: WeakSeen::default(),
                visited: Vec::new(),
            })));
            locals[worker.index()] = Some(storage.clone());
            storage
        }
    };
    Ok(Heap {
        storage,
        stress: shared.config.stress,
        context_table: ContextTableHandle::new(shared.context_table.clone()),
        shared,
        mutator,
        empty_attrs: RefCell::new(None),
        empty_string: None,
        empty_list: None,
        derivation_cache: RefCell::default(),
        attribute_cache: RefCell::default(),
        #[cfg(feature = "work-counters")]
        attribute_probe_reuse: RefCell::default(),
        #[cfg(feature = "work-counters")]
        probe_reuse: RefCell::default(),
        brand: PhantomData,
    })
}

/// A transferable attachment capability; no thread-local roots cross threads.
pub(crate) struct Attachment<'h> {
    shared: Arc<Shared<'h>>,
    worker: WorkerId,
}
impl<'h> Attachment<'h> {
    pub fn attach(self) -> Result<Heap<'h>> {
        attach(self.shared, self.worker)
    }
}

impl<'h> Heap<'h> {
    pub(crate) unsafe fn new_parallel(config: Config, workers: usize) -> Result<Self> {
        unsafe { new(config, workers) }
    }
    pub fn attachment(&self, index: usize) -> Attachment<'h> {
        Attachment {
            shared: self.shared.clone(),
            worker: WorkerId::from_index(index),
        }
    }
    pub fn workers(&self) -> usize {
        self.shared
            .locals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }
    pub fn poll(&mut self) -> crate::Result<()> {
        self.mutator.poll();
        if self.shared.waits.is_cancelled() {
            Err(crate::error::cancelled())
        } else {
            Ok(())
        }
    }
    pub fn cancellation(&self) -> Arc<WaitRegistry> {
        self.shared.waits.clone()
    }
    pub fn worker(&self) -> WorkerId {
        self.mutator.worker()
    }
    pub(crate) fn collection_epoch(&self) -> usize {
        self.shared.collections.load(Ordering::Relaxed)
    }
    #[cfg(test)]
    pub(crate) fn restored_late(&self) -> Arc<AtomicUsize> {
        self.shared.restored_late.clone()
    }
    /// A thunk claimed at the collection epoch `claimed` has been given back.
    #[cfg(test)]
    pub(crate) fn note_restored(&self, claimed: usize) {
        if self.collection_epoch() != claimed {
            self.shared.restored_late.fetch_add(1, Ordering::Relaxed);
        }
    }
    pub fn set_background(&self, background: bool) {
        self.shared.waits.set_background(self.worker(), background);
    }
    pub fn park(&mut self) -> crate::parallel::world::Parked<'_> {
        self.mutator.park()
    }

    pub(super) fn collect_generation(&mut self, major: bool) -> Result<()> {
        let shared = self.shared.clone();
        let previous = shared.collections.load(Ordering::Relaxed);
        self.mutator.collect(|| {
            // A concurrent minor collection can already have satisfied this
            // allocation request while this worker waited at the rendezvous.
            if !major && shared.collections.load(Ordering::Relaxed) != previous {
                return Ok(());
            }
            unsafe { shared.collect(major) }
        })
    }

    /// See the serial heap's method. A worker's nursery stays in its `Local`
    /// after it has finished, so this misses nothing.
    pub fn allocated_bytes(&mut self) -> usize {
        let shared = self.shared.clone();
        self.mutator.collect(|| {
            let locals = shared.locals.lock().unwrap_or_else(|p| p.into_inner());
            locals
                .iter()
                .flatten()
                // SAFETY: every worker is stopped, as for `Shared::collect`.
                .map(|local| unsafe { (*local.0.get()).raw.heap.allocated_bytes() })
                .sum()
        })
    }

    /// The last resort before the heap counts as full.
    pub(super) fn compact_for(&mut self, pending: usize) -> Result<()> {
        let shared = self.shared.clone();
        let storage = self.storage.clone();
        let previous = shared.compactions.load(Ordering::Relaxed);
        self.mutator.collect(|| {
            // SAFETY: this worker's own storage, while every worker is stopped.
            // `Shared::collect` borrows it too, but only until it returns.
            let claim = |pending| unsafe { (*storage.0.get()).raw.claim(pending) };
            // Workers run out of memory together. The first one compacts for all.
            if shared.compactions.load(Ordering::Relaxed) != previous && claim(pending) {
                return Ok(());
            }
            // SAFETY: as in `collect_generation`.
            unsafe {
                shared.collect(true)?;
                // Nobody has had a chance to use the memory yet.
                (*storage.0.get()).raw.claim_after_compaction(pending)
            }
        })
    }

    /// An unevaluated thunk no worker has claimed (at this instant).
    pub fn is_suspended(&self, cell: CellRoot<'_, 'h>) -> bool {
        unsafe { cell.raw.read().as_ref().is_suspended() }
    }

    /// Takes the suspension out of a cell, which then reads as a blackhole. Roots
    /// what it takes, as the cell does not keep it alive any longer. Cannot
    /// collect.
    // barrier-audit: a running cell has no edge, so no barrier is required.
    #[inline]
    pub fn claim<'r>(
        &self,
        roots: &Roots<'r, 'h>,
        cell: CellRoot<'_, 'h>,
    ) -> Claim<Suspension<'r, 'h>> {
        match unsafe { cell.raw.read().as_ref().claim(self.worker()) } {
            Claim::Acquired(suspension) => Claim::Acquired(Suspension::root(roots, suspension)),
            Claim::Running(owner) => Claim::Running(owner),
            Claim::Ready => Claim::Ready,
        }
    }

    pub fn wait_on(
        &mut self,
        cell: CellRoot<'_, 'h>,
        owner: WorkerId,
    ) -> std::result::Result<(), WaitError> {
        let shared = self.shared.clone();
        let ticket = shared.waits.register(self.worker(), owner, || unsafe {
            cell.raw.read().as_ref().mark_awaited(owner)
        })?;
        if let Some(ticket) = ticket {
            let _parked = self.mutator.park();
            ticket.wait()?;
        }
        Ok(())
    }

    // barrier-audit: the only mutator-side overwrite of a published cell in
    // the parallel build (store/restore/app_cell route here). The edge
    // test matches the serial `publish_cell`: a word without an edge cannot
    // create an old-to-young one, and removing an edge needs no barrier.
    pub(super) fn publish(&mut self, cell: CellRoot<'_, 'h>, word: Word) {
        let pointer = cell.raw.read();
        if word.has_edge() {
            self.raw.write_barrier(pointer.cast());
        }
        let current = unsafe { pointer.as_ref() };
        match current.owner() {
            Some(owner) => {
                assert_eq!(owner, self.worker());
                if current.release(owner, word) {
                    self.shared.waits.notify(owner);
                }
            }
            // SAFETY: constructor placeholders have not escaped the constructing
            // worker. Published WHNF cells must never be overwritten.
            None => unsafe { RawCell::set(pointer, word) },
        }
    }
}

impl Shared<'_> {
    /// World::collect holds the rendezvous until all tracing/repair completes.
    unsafe fn collect(&self, major: bool) -> Result<()> {
        let mut environments = self.environments.lock().unwrap_or_else(|p| p.into_inner());
        let compact = major || environments.majors_only();
        let locals = self.locals.lock().unwrap_or_else(|p| p.into_inner());
        let mut workers: Vec<_> = locals
            .iter()
            .flatten()
            .map(|s| unsafe { &mut *s.0.get() })
            .collect();
        let (first, others) = workers.split_first_mut().expect("coordinator heap");
        let transferred = others
            .iter_mut()
            .try_for_each(|worker| unsafe { first.raw.heap.absorb_nursery(&mut worker.raw.heap) });
        if let Err(error) = transferred {
            // Earlier donors may already have transferred their chunks. Their
            // payload addresses/roots remain valid; reconcile pressure before
            // returning so a later retry cannot subtract a stale capacity.
            let mut allocated = 0usize;
            for worker in workers {
                let occupied = worker.raw.heap.young_bytes();
                worker.raw.observed.set(occupied);
                allocated = allocated.saturating_add(occupied);
            }
            self.budget.allocated.0.store(allocated, Ordering::Relaxed);
            return Err(error);
        }
        // barrier-audit: not mutation sites — these replay every deferred
        // mutator barrier (LocalRaw::write_barrier) into the collecting
        // RawHeap after all nurseries are absorbed and before tracing.
        for pointer in first.raw.dirty.drain(..) {
            first.raw.heap.write_barrier(pointer);
        }
        first.raw.dirty.shrink_to(RETAINED_BARRIERS);
        for worker in others.iter_mut() {
            for pointer in worker.raw.dirty.drain(..) {
                first.raw.heap.write_barrier(pointer);
            }
            worker.raw.dirty.shrink_to(RETAINED_BARRIERS);
        }
        // Prepare weak-identity replacement sets before any pointer mutation.
        let collection = first.raw.heap.next_collection(compact);
        let collects_old = collection.collects_old();
        environments.prepare(collects_old);
        let mut replacements = Vec::new();
        for worker in std::iter::once(&mut **first).chain(others.iter_mut().map(|w| &mut **w)) {
            worker.visited.retain(|set| set.strong_count() != 0);
            let visits: Vec<_> = worker
                .visited
                .iter()
                .filter_map(Weak::upgrade)
                .map(|set| {
                    let updated = HashSet::with_capacity(set.borrow().len());
                    (set, updated)
                })
                .collect();
            replacements.push((worker.weak_seen.prepare(collects_old), visits));
        }
        let mut shared_bytes = self.shared_bytes.lock().unwrap_or_else(|p| p.into_inner());
        let mut blocks = shared_bytes.prepare(collects_old);
        // Split the collector and root metadata into disjoint field borrows.
        // The callbacks must never borrow the enclosing Local containing the
        // RawHeap that collect mutably borrows.
        let raw = &mut first.raw.heap;
        let inputs: Vec<_> = std::iter::once((&first.registry, &first.weak_seen))
            .chain(others.iter().map(|w| (&w.registry, &w.weak_seen)))
            .collect();
        let result = unsafe {
            let trace = |tracer: &mut Tracer<'_>| {
                self.roots.trace_roots(tracer);
                for (registry, _) in &inputs {
                    registry.trace_roots(tracer);
                }
            };
            let update = |relocation: &brix_gc::raw::Relocation<'_>| {
                shared_bytes.relocate(&mut blocks, relocation);
                for ((_, previous), (seen, visits)) in inputs.iter().zip(&mut replacements) {
                    previous.relocate(seen, relocation);
                    for (set, updated) in visits {
                        for &address in set.borrow().iter() {
                            if let Some(p) = relocation.lookup(weak_seen::pointer(address)) {
                                updated.insert(p.addr());
                            }
                        }
                    }
                }
            };
            let pruning = environments.pruning();
            raw.collect_pruned(collection, pruning.as_ref(), trace, update)
        };
        environments.finish();
        let stats = raw.stats().clone();
        if result.is_ok() {
            self.collections.fetch_add(1, Ordering::Relaxed);
            self.compactions
                .fetch_add(usize::from(compact), Ordering::Relaxed);
            shared_bytes.commit(blocks);
            for (worker, (seen, visits)) in workers.iter_mut().zip(replacements) {
                worker.weak_seen.commit(seen);
                for (set, updated) in visits {
                    *set.borrow_mut() = updated;
                }
            }
            self.budget.threshold.store(
                self.config
                    .steady_threshold_bytes
                    .unwrap_or(self.config.threshold_bytes),
                Ordering::Relaxed,
            );
        }
        let mut allocated = 0usize;
        for worker in workers {
            let occupied = worker.raw.heap.young_bytes();
            worker.raw.observed.set(occupied);
            worker.raw.stats = stats.clone();
            allocated = allocated.saturating_add(occupied);
        }
        self.budget.allocated.0.store(allocated, Ordering::Relaxed);
        result
    }
}
