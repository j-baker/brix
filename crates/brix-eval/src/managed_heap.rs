//! Safe, rooted access to the moving evaluator heap.
//!
//! This is the heap interface used by the evaluator migration, not an adapter
//! which makes the existing arena references movable. Roots survive allocation;
//! views borrow the heap and therefore exclude allocation, mutation and GC.

#![allow(unsafe_code)]
#![allow(dead_code)] // Evaluator callers are being migrated separately.

use std::cell::RefCell;
use std::collections::HashSet;
use std::marker::PhantomData;
use std::mem::{align_of, size_of};
use std::ops::Range;
use std::ptr::NonNull;
use std::rc::{Rc, Weak};

use brix_gc::raw::{RawHeap, Tracer};
// Raw heap layouts are a private child: no module outside this subtree can
// name a movable pointer type, so holding one across a collection is a
// compile error everywhere except the audited implementation below.
#[path = "heap_layout.rs"]
mod heap_layout;
// Safe persistent attribute sets live inside the wall for their test-only
// layout accesses, but must stay free of unsafe code themselves.
#[path = "managed_heap/environments.rs"]
mod environments;
#[path = "managed_heap/cell.rs"]
mod cell;
#[path = "managed_heap/cell_word.rs"]
mod cell_word;
#[deny(unsafe_code)]
#[path = "managed_bindings.rs"]
pub(crate) mod managed_bindings;
#[cfg(brix_parallel)]
#[path = "parallel/heap.rs"]
mod parallel_heap;
#[path = "managed_heap/lists.rs"]
mod lists;
#[path = "managed_heap/shared_bytes.rs"]
mod shared_bytes;
#[path = "managed_heap/strings.rs"]
mod strings;
#[path = "managed_heap/weak_seen.rs"]
mod weak_seen;
use brix_gc::roots::{self as raw_roots, RootDescriptor, RootKind, RootRegistry};
use brix_gc::{Config, Error, Result, Stats};
use environments::Environments;
pub(crate) use environments::{DEAD_SLOT_NODE, DEAD_SLOT_READ};
use identity::Epoch;
pub(crate) use identity::Identity;
use lists::RawList;
use shared_bytes::SharedBytes;
use smallvec::SmallVec;
use strings::{ContextRef, RawPath, RawStr};
pub(crate) use weak_seen::{Address, WeakSeen};

use self::attributes::*;
use self::cell::{word_for, RawClosure, RawNumber, Word};
use self::heap_layout::*;
use crate::context_table::{ContextTable, ContextTableHandle};
use crate::symbol::Symbol;
use crate::value::{GlobalNode, Source, SrcPos};

type Brand<'h> = PhantomData<fn(&'h ()) -> &'h ()>;

macro_rules! root_kind {
    ($name:ident, $stored:ty, $kind:expr) => {
        pub(crate) enum $name {}
        // SAFETY: ROOT_DESCRIPTORS has the exact Stored layout and tracer.
        unsafe impl RootKind for $name {
            type Stored = $stored;
            const KIND: usize = $kind;
        }
    };
}
root_kind!(ValueKind, RawValue, 0);
root_kind!(CellKind, CellPtr, 1);
root_kind!(EnvKind, NonNull<RawEnv>, 2);
root_kind!(BindingsKind, NonNull<RawBindings>, 3);
root_kind!(BytesKind, RawSlice<u8>, 4);
root_kind!(ContextKind, Option<ContextRef>, 5);
root_kind!(NodeKind, NonNull<RawNode>, 6);
root_kind!(ClosureKind, NonNull<RawClosure>, 7);

unsafe fn trace_value(pointer: NonNull<u8>, tracer: &mut Tracer<'_>) {
    unsafe { heap_layout::trace_raw_value(pointer.cast(), tracer) };
}
unsafe fn trace_pointer(pointer: NonNull<u8>, tracer: &mut Tracer<'_>) {
    unsafe {
        let slot = pointer.cast::<NonNull<u8>>().as_ptr();
        slot.write(tracer.relocate(slot.read()));
    }
}
/// A rooted environment belongs to running code, or to an operation that may run
/// some. Which of its variables that will read is not known, so it keeps all.
unsafe fn trace_running_env(pointer: NonNull<u8>, tracer: &mut Tracer<'_>) {
    unsafe {
        let edge = pointer.cast::<NonNull<RawEnv>>().read();
        trace_pointer(pointer, tracer);
        if let Some(environments) = environments::pruning(tracer) {
            let env = pointer.cast::<NonNull<RawEnv>>().read();
            environments::request_whole_chain(environments, edge, env, tracer);
        }
    }
}
unsafe fn trace_slice<T>(pointer: NonNull<u8>, tracer: &mut Tracer<'_>) {
    // A rooted slice snapshot follows the same relocation and empty-slice
    // canonicalization rules as a heap slice field; keep one implementation.
    unsafe { TraceField::trace_field(pointer.cast::<RawSlice<T>>().as_ptr(), tracer) };
}
unsafe fn trace_context(pointer: NonNull<u8>, tracer: &mut Tracer<'_>) {
    // The same rules as for a string's context.
    unsafe { TraceField::trace_field(pointer.cast::<Option<ContextRef>>().as_ptr(), tracer) };
}
const fn descriptor<T>(trace: unsafe fn(NonNull<u8>, &mut Tracer<'_>)) -> RootDescriptor {
    RootDescriptor {
        size: size_of::<T>(),
        align: align_of::<T>(),
        trace,
    }
}
static ROOT_DESCRIPTORS: [RootDescriptor; 8] = [
    descriptor::<RawValue>(trace_value),
    descriptor::<CellPtr>(trace_pointer),
    descriptor::<NonNull<RawEnv>>(trace_running_env),
    descriptor::<NonNull<RawBindings>>(trace_pointer),
    descriptor::<RawSlice<u8>>(trace_slice::<u8>),
    descriptor::<Option<ContextRef>>(trace_context),
    descriptor::<NonNull<RawNode>>(trace_pointer),
    descriptor::<NonNull<RawClosure>>(trace_pointer),
];

/// Copyable alias of a root slot; its raw payload is never exposed.
pub(crate) struct Root<'r, 'h, K: RootKind> {
    raw: raw_roots::RawRoot<'r, 'h, K>,
}
impl<K: RootKind> Copy for Root<'_, '_, K> {}
impl<K: RootKind> Clone for Root<'_, '_, K> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<K: RootKind> std::fmt::Debug for Root<'_, '_, K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Root(..)")
    }
}
pub(crate) type ValueRoot<'r, 'h> = Root<'r, 'h, ValueKind>;
pub(crate) type CellRoot<'r, 'h> = Root<'r, 'h, CellKind>;
pub(crate) type EnvRoot<'r, 'h> = Root<'r, 'h, EnvKind>;
pub(crate) type BindingsRoot<'r, 'h> = Root<'r, 'h, BindingsKind>;
pub(crate) type BytesRoot<'r, 'h> = Root<'r, 'h, BytesKind>;
pub(crate) type ContextRoot<'r, 'h> = Root<'r, 'h, ContextKind>;
pub(crate) type NodeRoot<'r, 'h> = Root<'r, 'h, NodeKind>;

pub(crate) struct Slot<'r, 'h, K: RootKind> {
    raw: raw_roots::RawSlot<'r, 'h, K>,
}
impl<K: RootKind> Copy for Slot<'_, '_, K> {}
impl<K: RootKind> Clone for Slot<'_, '_, K> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<'r, 'h, K: RootKind> Slot<'r, 'h, K> {
    pub fn root(self) -> Root<'r, 'h, K> {
        Root {
            raw: self.raw.root(),
        }
    }
    pub fn set(self, value: Root<'_, 'h, K>) {
        unsafe { self.raw.write(value.raw.read()) }
    }
}

/// Persistent root registration. Last-lease drop removes its strong reachability.
pub(crate) struct Lease<'h, K: RootKind> {
    #[cfg(not(brix_parallel))]
    raw: raw_roots::Persistent<'h, K>,
    #[cfg(brix_parallel)]
    raw: raw_roots::shared::Persistent<'h, K>,
}
impl<K: RootKind> Clone for Lease<'_, K> {
    fn clone(&self) -> Self {
        Self {
            raw: self.raw.clone(),
        }
    }
}
impl<'h, K: RootKind> Lease<'h, K> {
    pub fn root(&self) -> Root<'_, 'h, K> {
        Root {
            raw: self.raw.as_root(),
        }
    }
    pub fn set(&self, value: Root<'_, 'h, K>) {
        unsafe { self.raw.write(value.raw.read()) }
    }
}

pub(crate) struct Roots<'r, 'h> {
    raw: raw_roots::Roots<'r, 'h>,
}
impl<'r, 'h> Roots<'r, 'h> {
    /// Enter a nested scope through an existing registry capability. The outer
    /// frame keeps the registry alive, so this needs no owning Rc clone.
    pub fn with_roots<R>(&self, callback: impl for<'inner> FnOnce(&Roots<'inner, 'h>) -> R) -> R {
        self.raw.with_roots(|raw| callback(&Roots { raw }))
    }

    fn push<K: RootKind>(&self, value: K::Stored) -> Root<'r, 'h, K> {
        Root {
            raw: unsafe { self.raw.push::<K>(value) },
        }
    }
    pub fn int(&self, value: i64) -> ValueRoot<'r, 'h> {
        self.push::<ValueKind>(RawValue::Int(value))
    }
    pub fn float(&self, value: f64) -> ValueRoot<'r, 'h> {
        self.push::<ValueKind>(RawValue::Float(value))
    }
    pub fn bool(&self, value: bool) -> ValueRoot<'r, 'h> {
        self.push::<ValueKind>(RawValue::Bool(value))
    }
    pub fn null(&self) -> ValueRoot<'r, 'h> {
        self.push::<ValueKind>(RawValue::Null)
    }
    pub fn blackhole(&self) -> ValueRoot<'r, 'h> {
        self.push::<ValueKind>(RawValue::Blackhole)
    }
    pub fn empty_context(&self) -> ContextRoot<'r, 'h> {
        self.push::<ContextKind>(None)
    }
    pub fn copy<K: RootKind>(&self, value: Root<'_, 'h, K>) -> Root<'r, 'h, K> {
        self.push::<K>(value.raw.read())
    }
    /// A distinct root slot holding the value at this instant, rather than an
    /// alias of an updateable input slot.
    pub fn snapshot<K: RootKind>(&self, value: Root<'_, 'h, K>) -> Root<'r, 'h, K> {
        self.copy(value)
    }
    pub fn slot<K: RootKind>(&self, value: Root<'_, 'h, K>) -> Slot<'r, 'h, K> {
        Slot {
            raw: unsafe { self.raw.slot::<K>(value.raw.read()) },
        }
    }
    pub fn vector<K: RootKind>(&self) -> RootVec<'r, 'h, K> {
        RootVec {
            raw: self.raw.vector::<K>(),
        }
    }
}

pub(crate) struct RootVec<'r, 'h, K: RootKind> {
    raw: raw_roots::RootVec<'r, 'h, K>,
}
impl<K: RootKind> Copy for RootVec<'_, '_, K> {}
impl<K: RootKind> Clone for RootVec<'_, '_, K> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<'h, K: RootKind> RootVec<'_, 'h, K> {
    pub fn len(&self) -> usize {
        self.raw.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn push(&self, value: Root<'_, 'h, K>) {
        unsafe { self.raw.push(value.raw.read()) }
    }
    pub fn get<'r>(&self, roots: &Roots<'r, 'h>, index: usize) -> Option<Root<'r, 'h, K>> {
        self.raw.get(index).map(|value| roots.push::<K>(value))
    }
    pub fn get_into(&self, slot: Slot<'_, 'h, K>, index: usize) -> bool {
        match self.raw.get(index) {
            Some(value) => {
                unsafe { slot.raw.write(value) };
                true
            }
            None => false,
        }
    }
    pub fn set(&self, index: usize, value: Root<'_, 'h, K>) {
        unsafe { self.raw.set(index, value.raw.read()) }
    }
    pub fn clear(&self) {
        self.raw.clear()
    }
}

pub(crate) struct Heap<'h> {
    #[cfg(brix_parallel)]
    storage: std::sync::Arc<parallel_heap::Storage<'h>>,
    #[cfg(brix_parallel)]
    shared: std::sync::Arc<parallel_heap::Shared<'h>>,
    #[cfg(brix_parallel)]
    mutator: crate::parallel::world::Mutator,
    #[cfg(not(brix_parallel))]
    raw: RawHeap,
    #[cfg(not(brix_parallel))]
    registry: Rc<RootRegistry<'h>>,
    #[cfg(not(brix_parallel))]
    weak_seen: WeakSeen,
    #[cfg(not(brix_parallel))]
    visited: Vec<Weak<RefCell<HashSet<Address>>>>,
    /// The parallel build's table is in `Shared`, so that workers share too.
    #[cfg(not(brix_parallel))]
    shared_bytes: SharedBytes,
    /// Likewise in `Shared`.
    #[cfg(not(brix_parallel))]
    environments: Environments,
    empty_attrs: RefCell<Option<Lease<'h, BindingsKind>>>,
    empty_string: Option<Lease<'h, ValueKind>>,
    empty_list: Option<Lease<'h, ValueKind>>,
    stress: bool,
    /// What the numbers in contexts stand for. Every worker's heap refers to the
    /// same table.
    context_table: ContextTableHandle,
    derivation_cache: RefCell<derivation_cache::DerivationCache>,
    attribute_cache: RefCell<attribute_cache::AttributeCache>,
    #[cfg(feature = "work-counters")]
    attribute_probe_reuse: RefCell<attribute_cache::AttributeProbeReuse>,
    #[cfg(feature = "work-counters")]
    probe_reuse: RefCell<equality_profile::ProbeReuse>,
    brand: Brand<'h>,
}

pub(crate) fn with_heap<R>(
    config: Config,
    callback: impl for<'h> FnOnce(&mut Heap<'h>) -> R,
) -> Result<R> {
    with_owned_heap(config, |mut heap| callback(&mut heap))
}

pub(crate) fn with_owned_heap<R>(
    config: Config,
    callback: impl for<'h> FnOnce(Heap<'h>) -> R,
) -> Result<R> {
    // The higher-ranked callback creates a fresh, non-escaping heap brand.
    let heap = unsafe { new_for_brand(config)? };
    Ok(callback(heap))
}

#[cfg(not(brix_parallel))]
unsafe fn new_for_brand<'h>(config: Config) -> Result<Heap<'h>> {
    let registry = Rc::new(unsafe { RootRegistry::new(&ROOT_DESCRIPTORS) });
    let config = Config {
        cell_kind: Some(CELL),
        ..config
    };
    let mut raw = RawHeap::new(config, &DESCRIPTORS)?;
    // SAFETY: heap_layout callbacks inspect/rewrite only their own payload;
    // outgoing managed pointers are relocated without dereferencing them. In a
    // pruned collection they also read environments, which nothing writes then.
    // RawError's Rc is untouched by tracing and dropped on the caller thread.
    unsafe { raw.enable_parallel_tracing() };
    let heap = Heap {
        raw,
        registry,
        weak_seen: WeakSeen::default(),
        visited: Vec::new(),
        shared_bytes: SharedBytes::default(),
        environments: Environments::new(&config)?,
        empty_attrs: RefCell::new(None),
        empty_string: None,
        empty_list: None,
        stress: config.stress,
        context_table: ContextTableHandle::new(crate::runtime::rc::Rc::new(ContextTable::new())),
        derivation_cache: RefCell::default(),
        attribute_cache: RefCell::default(),
        #[cfg(feature = "work-counters")]
        attribute_probe_reuse: RefCell::default(),
        #[cfg(feature = "work-counters")]
        probe_reuse: RefCell::default(),
        brand: PhantomData,
    };
    Ok(heap)
}

#[cfg(brix_parallel)]
unsafe fn new_for_brand<'h>(config: Config) -> Result<Heap<'h>> {
    unsafe { parallel_heap::new(config, 1) }
}

impl Heap<'static> {
    /// Create a heap whose brand is hidden by an owning public runtime.
    ///
    /// # Safety
    /// No roots, scopes, leases or borrowed views may be exposed directly.
    /// Every public handle must carry its runtime's unique identity, checked
    /// before any heap access. In particular, handles of two owned heaps have
    /// the same internal lifetime and must never be mixed.
    pub(crate) unsafe fn new_owned(config: Config) -> Result<Self> {
        unsafe { new_for_brand(config) }
    }
}

#[derive(Clone)]
pub(crate) struct RootScopes<'h> {
    registry: Rc<RootRegistry<'h>>,
}
impl<'h> RootScopes<'h> {
    pub fn with_roots<R>(&self, callback: impl for<'r> FnOnce(&Roots<'r, 'h>) -> R) -> R {
        self.registry.with_roots(|raw| callback(&Roots { raw }))
    }
}

/// An operation-local identity set. Entries follow live cells through moves,
/// but do not keep those cells alive. Dropping the set ends the traversal.
pub(crate) struct Visited<'h> {
    cells: Rc<RefCell<HashSet<Address>>>,
    brand: Brand<'h>,
}

impl<'h> Heap<'h> {
    /// Leave the managed graph while an operation on owned data blocks. The
    /// exclusive borrow excludes live heap views; roots remain registered.
    #[inline]
    pub fn blocking<R>(&mut self, operation: impl FnOnce() -> R) -> R {
        #[cfg(brix_parallel)]
        let _parked = self.mutator.park();
        operation()
    }

    pub fn root_registry(&self) -> RootScopes<'h> {
        RootScopes {
            registry: self.registry.clone(),
        }
    }
    pub fn with_roots<R>(
        &mut self,
        callback: impl for<'r> FnOnce(&mut Self, &Roots<'r, 'h>) -> R,
    ) -> R {
        let registry = self.registry.clone();
        registry.with_roots(|raw| callback(self, &Roots { raw }))
    }
    pub fn persist<K: RootKind>(&self, root: Root<'_, 'h, K>) -> Lease<'h, K>
    where
        K::Stored: 'h,
    {
        Lease {
            #[cfg(not(brix_parallel))]
            raw: unsafe { self.registry.persist::<K>(root.raw.read()) },
            #[cfg(brix_parallel)]
            raw: unsafe { self.shared.roots.persist::<K>(root.raw.read()) },
        }
    }
    /// Nothing that uses the table can collect.
    #[inline]
    pub fn context_table(&self) -> &crate::runtime::rc::Rc<ContextTable> {
        self.context_table.table()
    }
    pub fn context_stats(&self) -> crate::ContextStats {
        self.context_table.stats()
    }
    pub fn stats(&self) -> &Stats {
        self.raw.stats()
    }
    pub fn used_bytes(&self) -> usize {
        self.raw.used_bytes()
    }
    /// All bytes ever allocated, by every worker. Parallel builds stop the
    /// workers for it, so this is a safepoint.
    #[cfg(not(brix_parallel))]
    pub fn allocated_bytes(&mut self) -> usize {
        self.raw.allocated_bytes()
    }
    pub fn capacity_bytes(&self) -> usize {
        self.raw.capacity_bytes()
    }
    pub fn space_usage(&self) -> Vec<(&'static str, usize, usize)> {
        self.raw.space_usage()
    }
    pub fn root_slot_bytes(&self) -> usize {
        self.registry.reserved_slot_bytes()
    }
    /// Let collections drop the variables that no code of `evaluator` can read
    /// (see `environments`). Until this is called they keep them all.
    pub fn follow_code(&mut self, evaluator: &crate::Evaluator<'_>) {
        #[cfg(not(brix_parallel))]
        self.environments.follow(evaluator);
        #[cfg(brix_parallel)]
        self.shared
            .environments
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .follow(evaluator);
    }
    pub fn collect(&mut self) -> Result<()> {
        self.collect_generation(true)
    }
    pub fn collect_minor(&mut self) -> Result<()> {
        self.collect_generation(false)
    }
    #[cfg(not(brix_parallel))]
    fn collect_generation(&mut self, major: bool) -> Result<()> {
        let collection = self
            .raw
            .next_collection(major || self.environments.majors_only());
        // Reserve every destination set before the collector mutates roots.
        let collects_old = collection.collects_old();
        self.environments.prepare(collects_old);
        let mut seen = self.weak_seen.prepare(collects_old);
        let mut blocks = self.shared_bytes.prepare(collects_old);
        self.visited.retain(|set| set.strong_count() != 0);
        let mut visits: Vec<_> = self
            .visited
            .iter()
            .filter_map(Weak::upgrade)
            .map(|set| {
                let updated = HashSet::with_capacity(set.borrow().len());
                (set, updated)
            })
            .collect();
        let registry = &self.registry;
        // All public views borrow self; no payload reference can survive this
        // exclusive borrow. Registry callbacks are fixed private descriptors.
        let result = unsafe {
            let trace = |tracer: &mut Tracer<'_>| registry.trace_roots(tracer);
            let weak_seen = &self.weak_seen;
            let shared_bytes = &self.shared_bytes;
            let update = |relocation: &brix_gc::raw::Relocation<'_>| {
                weak_seen.relocate(&mut seen, relocation);
                shared_bytes.relocate(&mut blocks, relocation);
                for (set, updated) in &mut visits {
                    for &address in set.borrow().iter() {
                        if let Some(pointer) = relocation.lookup(weak_seen::pointer(address)) {
                            updated.insert(pointer.addr());
                        }
                    }
                }
            };
            let pruning = self.environments.pruning();
            self.raw
                .collect_pruned(collection, pruning.as_ref(), trace, update)
        };
        self.environments.finish();
        if result.is_ok() {
            self.weak_seen.commit(seen);
            self.shared_bytes.commit(blocks);
            for (set, updated) in visits {
                *set.borrow_mut() = updated;
            }
        }
        result
    }
    pub fn visited(&mut self) -> Visited<'h> {
        // Also prune here so repeated operations without GC do not accumulate
        // dead weak registrations.
        self.visited.retain(|set| set.strong_count() != 0);
        let cells = Rc::new(RefCell::new(HashSet::new()));
        self.visited.push(Rc::downgrade(&cells));
        Visited {
            cells,
            brand: PhantomData,
        }
    }
    // Address-to-integer audit: heap addresses become integers only in the
    // `identity` module (epoch-gated cache tags) and in the three `mark_*`
    // methods below, whose `weak_seen`/`Visited` sets follow relocation and
    // drop dead entries before an address can be reused. The strict test mode
    // adds `environments::Environments::requested`, which never outlives one
    // collection: survivors do not move between marking, which fills it, and
    // relinking, which reads it, and `finish` empties it after every collection.
    // Nothing else in the crate may extract a numeric address from the moving
    // heap.
    pub fn mark_visited(&self, visited: &Visited<'h>, cell: CellRoot<'_, 'h>) -> bool {
        visited.cells.borrow_mut().insert(cell.raw.read().addr())
    }
    /// Returns true the first time this cell is seen. Dead entries do not retain
    /// cells and disappear at collection; survivors are rekeyed after movement.
    pub fn mark_seen(&mut self, cell: CellRoot<'_, 'h>) -> bool {
        self.weak_seen.insert(cell.raw.read().addr())
    }
    pub fn mark_bindings_visited(
        &self,
        visited: &Visited<'h>,
        bindings: BindingsRoot<'_, 'h>,
    ) -> bool {
        visited
            .cells
            .borrow_mut()
            .insert(bindings.raw.read().addr())
    }
    pub fn cell_identity(&self, cell: CellRoot<'_, 'h>) -> Identity<'_> {
        Identity::from_pointer(cell.raw.read().cast())
    }
    pub fn bindings_identity(&self, bindings: BindingsRoot<'_, 'h>) -> Identity<'_> {
        Identity::from_pointer(bindings.raw.read().cast())
    }
    /// Identity of a borrowed set; the result shares the view's heap borrow.
    #[inline]
    fn view_identity<'v>(&self, set: BindingsView<'v, 'h>) -> Identity<'v> {
        Identity::from_pointer(set.pointer.cast())
    }
    /// The current collection count as an opaque cache-gating stamp. Every
    /// successful collection advances it, so an `identity::EpochGated` store
    /// keyed by this value can never yield a tag minted before objects moved.
    #[inline]
    fn epoch(&self) -> Epoch {
        Epoch::new(self.raw.stats().collections)
    }
    pub fn seen_count(&self) -> usize {
        self.weak_seen.len()
    }
    pub fn same_cell(&self, a: CellRoot<'_, 'h>, b: CellRoot<'_, 'h>) -> bool {
        a.raw.read() == b.raw.read()
    }
    #[inline]
    pub(crate) fn cell_view<'v>(&'v self, cell: CellRoot<'_, 'h>) -> CellView<'v, 'h> {
        CellView::new(cell.raw.read())
    }
    #[inline]
    pub(crate) fn same_cell_views(&self, a: CellView<'_, 'h>, b: CellView<'_, 'h>) -> bool {
        a.pointer == b.pointer
    }
    pub fn same_bindings(&self, a: BindingsRoot<'_, 'h>, b: BindingsRoot<'_, 'h>) -> bool {
        a.raw.read() == b.raw.read()
    }
    pub fn same_node(&self, a: NodeRoot<'_, 'h>, b: NodeRoot<'_, 'h>) -> bool {
        a.raw.read() == b.raw.read()
    }
    // On return the caller must initialize and publish this allocation before
    // any further call that can collect. All constructors below do exactly so.
    #[inline]
    fn reserve(&mut self, kind: usize, bytes: usize) -> Result<NonNull<u8>> {
        if !self.stress {
            if let Some(pointer) = unsafe { self.raw.try_allocate(kind, bytes) } {
                return Ok(pointer);
            }
        }
        self.reserve_slow(kind, bytes)
    }

    // SAFETY: kind must describe a nonzero fixed-size payload with physical
    // extent BYTES and no prefix. As with reserve, initialize and publish the
    // allocation before another collecting call, reloading all rooted inputs.
    #[inline]
    unsafe fn reserve_fixed<const BYTES: usize>(&mut self, kind: usize) -> Result<NonNull<u8>> {
        if !self.stress {
            // SAFETY: this helper's caller guarantees the descriptor contract.
            if let Some(pointer) = unsafe { self.raw.try_allocate_known_fixed::<BYTES>(kind) } {
                return Ok(pointer);
            }
        }
        self.reserve_slow(kind, BYTES)
    }

    /// Like `reserve`, for an object whose size is known only once it is written. It
    /// is no larger than `most_bytes`.
    fn reserve_up_to(
        &mut self,
        kind: usize,
        most_bytes: usize,
    ) -> Result<brix_gc::raw::VariableReservation<'_>> {
        if self.stress || !self.raw.has_room(kind, most_bytes) {
            self.make_room(self.raw.allocation_extent(kind, most_bytes)?)?;
            #[cfg(test)]
            if FAIL_SLOW_RESERVATION.get() {
                return Err(Error::OutOfMemory);
            }
        }
        self.raw.reserve_variable(kind, most_bytes)
    }

    /// Collect if it is time to, or if memory is short, so that objects of
    /// `pending` bytes in all can then be allocated without collecting. True if
    /// it did, and objects may have moved.
    fn make_room(&mut self, pending: usize) -> Result<bool> {
        let due = self.raw.collection_due(pending);
        if due {
            self.collect_minor()?;
        }
        if self.raw.claim(pending) {
            return Ok(due);
        }
        self.compact_for(pending)?;
        Ok(true)
    }

    /// The last resort before the heap counts as full.
    #[cfg(not(brix_parallel))]
    fn compact_for(&mut self, pending: usize) -> Result<()> {
        self.collect_generation(true)?;
        self.raw.claim_after_compaction(pending)
    }

    #[cold]
    #[inline(never)]
    fn reserve_slow(&mut self, kind: usize, bytes: usize) -> Result<NonNull<u8>> {
        let extent = self.raw.allocation_extent(kind, bytes)?;
        // RawHeap owns the same immutable stress setting and includes it in
        // collection_due; repeating the wrapper's check adds no safeguard.
        self.make_room(extent)?;
        #[cfg(test)]
        if FAIL_SLOW_RESERVATION.get() {
            return Err(Error::OutOfMemory);
        }
        unsafe { self.raw.allocate_slow(kind, bytes) }
    }
    pub fn view<'v>(&'v self, value: ValueRoot<'_, 'h>) -> ValueView<'v, 'h> {
        self.decode(value.raw.read())
    }
    pub fn read<'v>(&'v self, cell: CellRoot<'_, 'h>) -> ValueView<'v, 'h> {
        self.decode(unsafe { cell.raw.read().as_ref().load() })
    }
    /// Read and classify once for callers whose fast path only accepts WHNF.
    #[inline]
    pub(crate) fn read_whnf<'v>(&'v self, cell: CellRoot<'_, 'h>) -> Option<ValueView<'v, 'h>> {
        // One read for both: another worker may be changing the cell.
        let word = unsafe { cell.raw.read().as_ref().word() };
        word.is_whnf()
            .then(|| self.decode(unsafe { word.decode() }))
    }
    /// Inspect only the cell tag; no borrowed view or snapshot root is needed.
    #[inline]
    pub fn is_whnf(&self, cell: CellRoot<'_, 'h>) -> bool {
        unsafe { cell.raw.read().as_ref().is_whnf() }
    }
    /// Borrowed-cell counterpart of `is_whnf`: inspect the tag without
    /// decoding a value view or registering another root.
    #[inline]
    pub(crate) fn is_whnf_view(&self, cell: CellView<'_, 'h>) -> bool {
        unsafe { cell.pointer.as_ref().is_whnf() }
    }
    pub fn read_view<'v>(&'v self, cell: CellView<'v, 'h>) -> ValueView<'v, 'h> {
        self.decode(unsafe { cell.pointer.as_ref().load() })
    }
    pub fn value<'r>(&self, roots: &Roots<'r, 'h>, cell: CellRoot<'_, 'h>) -> ValueRoot<'r, 'h> {
        roots.push::<ValueKind>(unsafe { cell.raw.read().as_ref().snapshot() })
    }
    /// Snapshot a borrowed cell directly into an independently traced value.
    /// Root registration does not collect; the view's heap borrow keeps its
    /// address valid until the copied payload has been published to the roots.
    pub fn value_from_view<'r, 'v>(
        &'v self,
        roots: &Roots<'r, 'h>,
        cell: CellView<'v, 'h>,
    ) -> ValueRoot<'r, 'h> {
        roots.push::<ValueKind>(unsafe { cell.pointer.as_ref().snapshot() })
    }
    #[inline]
    pub fn cell<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        value: ValueRoot<'_, 'h>,
    ) -> Result<CellRoot<'r, 'h>> {
        // SAFETY: CELL describes RawCell, whose Rust size includes alignment.
        let pointer =
            unsafe { self.reserve_fixed::<{ size_of::<RawCell>() }>(CELL)? }.cast::<RawCell>();
        match Word::encode(value.raw.read()) {
            Ok(word) => {
                unsafe { RawCell::initialize(pointer, word) };
                Ok(roots.push::<CellKind>(pointer))
            }
            Err(_) => self.cell_with_box(roots, pointer, value),
        }
    }
    /// The rest of making a cell whose value needs an object of its own, which may
    /// collect. `pointer` is the cell, still uninitialized.
    #[cold]
    #[inline(never)]
    fn cell_with_box<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        pointer: CellPtr,
        value: ValueRoot<'_, 'h>,
    ) -> Result<CellRoot<'r, 'h>> {
        unsafe { RawCell::initialize(pointer, Word::BLACKHOLE) };
        let cell = roots.push::<CellKind>(pointer);
        let word = self.boxed_word(value)?;
        self.publish_cell(cell, word);
        Ok(cell)
    }
    /// The word for a value that needs an object of its own, which is made here,
    /// after a collection if one is due. It has to be in a cell before the next.
    #[cold]
    #[inline(never)]
    fn boxed_word(&mut self, value: ValueRoot<'_, 'h>) -> Result<Word> {
        // Every kind of box has the same size.
        const { assert!(size_of::<RawNumber>() == size_of::<RawClosure>()) };
        let (kind, bytes) = (NUMBER, size_of::<RawNumber>());
        self.make_room(self.raw.allocation_extent(kind, bytes)?)?;
        unsafe { word_for(&mut self.raw, value.raw.read()) }
    }
    /// Allocate a suspension without rooting an intermediate value payload.
    #[inline]
    pub fn thunk_cell<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        env: EnvRoot<'_, 'h>,
        node: GlobalNode,
    ) -> Result<CellRoot<'r, 'h>> {
        // SAFETY: CELL describes RawCell, whose Rust size includes alignment.
        let pointer =
            unsafe { self.reserve_fixed::<{ size_of::<RawCell>() }>(CELL)? }.cast::<RawCell>();
        // Reservation may collect; reload the environment from its root after it.
        let thunk = RawValue::Thunk {
            node,
            env: env.raw.read(),
        };
        match Word::encode(thunk) {
            Ok(word) => {
                unsafe { RawCell::initialize(pointer, word) };
                Ok(roots.push::<CellKind>(pointer))
            }
            Err(_) => self.cell_with_box(roots, pointer, roots.push::<ValueKind>(thunk)),
        }
    }
    /// The only place a published cell is overwritten; `env_set` and
    /// `env_set_up` are the environment counterparts. Together those three
    /// are the complete audited write-barrier surface of the serial heap —
    /// route every new mutation of a published object through one of them.
    /// Only a word with an edge can introduce an old-to-young one, which floats and
    /// large integers have too; removing an edge needs no barrier, and an existing
    /// dirty bit remains conservative. Does not allocate or collect.
    #[inline]
    #[cfg(not(brix_parallel))]
    fn publish_cell(&mut self, cell: CellRoot<'_, 'h>, word: Word) {
        let pointer = cell.raw.read();
        if word.has_edge() {
            self.raw.write_barrier(pointer.cast());
        }
        unsafe { RawCell::set(pointer, word) };
    }
    /// The parallel publication protocol applies the same edge test before
    /// its deferred barrier; see `parallel_heap`'s `publish`.
    #[inline]
    #[cfg(brix_parallel)]
    fn publish_cell(&mut self, cell: CellRoot<'_, 'h>, word: Word) {
        self.publish(cell, word);
    }
    /// Gives a cell its value. If that needs memory and there is none, the cell
    /// stays as it was, and whoever claimed it has to [`restore`](Self::restore)
    /// it.
    ///
    /// Only what does not fit in a cell, as floats and large integers, needs memory,
    /// and can make this collect. A program may compute many of those in a row
    /// without allocating anything else.
    #[inline]
    pub fn store(&mut self, cell: CellRoot<'_, 'h>, value: ValueRoot<'_, 'h>) -> Result<()> {
        #[cfg(test)]
        if FAIL_STORE.replace(false) {
            return Err(Error::OutOfMemory);
        }
        let word = match Word::encode(value.raw.read()) {
            Ok(word) => word,
            Err(_) => self.boxed_word(value)?,
        };
        self.publish_cell(cell, word);
        Ok(())
    }
    /// Takes the suspension out of a cell and leaves a blackhole, or returns
    /// `None` if the cell holds none. Roots what it takes, as the cell does not
    /// keep it alive any longer. Cannot collect.
    #[inline]
    #[cfg(not(brix_parallel))]
    pub fn claim<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        cell: CellRoot<'_, 'h>,
    ) -> Option<Suspension<'r, 'h>> {
        // A blackhole has no edge, so this needs no write barrier.
        let suspension = unsafe { RawCell::claim(cell.raw.read()) }?;
        Some(Suspension::root(roots, suspension))
    }
    /// Gives a claimed cell its suspension back, to be evaluated another time.
    /// Neither allocates nor collects, so that it can follow any failure.
    #[inline]
    pub fn restore(&mut self, cell: CellRoot<'_, 'h>, suspension: Suspension<'_, 'h>) {
        let word = match suspension {
            Suspension::Thunk {
                boxed: Some(closure),
                ..
            } => Word::boxed_thunk(closure.raw.read()),
            Suspension::Thunk {
                env,
                node,
                boxed: None,
            } => {
                let env = env.raw.read();
                Word::encode(RawValue::Thunk { env, node }).expect("it has been in a cell")
            }
            Suspension::App { saved, .. } => {
                let RawValue::App(app) = saved.raw.read() else {
                    unreachable!("the application that was claimed")
                };
                Word::app(app)
            }
        };
        self.publish_cell(cell, word);
    }
    /// A single-argument lambda frame, using a fixed-size traced allocation.
    #[inline]
    pub fn env_one<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        up: EnvRoot<'_, 'h>,
        value: CellRoot<'_, 'h>,
    ) -> Result<EnvRoot<'r, 'h>> {
        // SAFETY: ENV_ONE is exactly RawEnvOne, without a variable-size prefix.
        let pointer = unsafe { self.reserve_fixed::<{ size_of::<RawEnvOne>() }>(ENV_ONE)? }
            .cast::<RawEnvOne>();
        // Reservation can collect; reload both roots only afterwards. The
        // header and sole slot are initialized before publishing the root.
        unsafe {
            pointer.as_ptr().write(RawEnvOne {
                header: RawEnv {
                    up: Some(EnvRef::new(up.raw.read())),
                    len: 1,
                },
                value: CellRef::new(value.raw.read()),
            });
        }
        Ok(roots.push::<EnvKind>(pointer.cast()))
    }

    /// Construct a single-argument frame directly from its rooted lambda.
    /// The function owns the captured environment across reservation and GC.
    #[inline]
    pub fn env_one_from_lambda<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        function: ValueRoot<'_, 'h>,
        value: CellRoot<'_, 'h>,
    ) -> Result<EnvRoot<'r, 'h>> {
        if !matches!(function.raw.read(), RawValue::Lambda { .. }) {
            return Err(Error::InvalidRange);
        }
        // SAFETY: ENV_ONE is exactly RawEnvOne. Validate the source before
        // reserving any uninitialized object; reservation can only relocate
        // the rooted lambda, never change its variant or invoke user code.
        let pointer = unsafe { self.reserve_fixed::<{ size_of::<RawEnvOne>() }>(ENV_ONE)? }
            .cast::<RawEnvOne>();
        let RawValue::Lambda { env, .. } = function.raw.read() else {
            unreachable!("reservation preserves the rooted lambda")
        };
        unsafe {
            pointer.as_ptr().write(RawEnvOne {
                header: RawEnv {
                    up: Some(EnvRef::new(env)),
                    len: 1,
                },
                value: CellRef::new(value.raw.read()),
            });
        }
        Ok(roots.push::<EnvKind>(pointer.cast()))
    }

    pub fn env<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        up: Option<EnvRoot<'_, 'h>>,
        elems: &[CellRoot<'_, 'h>],
    ) -> Result<EnvRoot<'r, 'h>> {
        let len = u32::try_from(elems.len()).map_err(|_| Error::AllocationTooLarge)?;
        let layout = RawEnv::layout(elems.len()).map_err(|_| Error::AllocationTooLarge)?;
        let pointer = self.reserve(ENV, layout.size())?.cast::<RawEnv>();
        unsafe {
            pointer.as_ptr().write(RawEnv {
                up: up.map(|root| EnvRef::new(root.raw.read())),
                len,
            });
            let slots = RawEnv::slots(pointer);
            for (index, cell) in elems.iter().enumerate() {
                slots.add(index).write(CellRef::new(cell.raw.read()));
            }
        }
        Ok(roots.push::<EnvKind>(pointer))
    }
    /// Construct an environment whose slots initially alias one cell. The
    /// source roots are reloaded after allocation may collect; no intermediate
    /// vector or repeated root reads are needed for the placeholder slots.
    pub fn env_filled<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        up: Option<EnvRoot<'_, 'h>>,
        len: usize,
        value: CellRoot<'_, 'h>,
    ) -> Result<EnvRoot<'r, 'h>> {
        let header_len = u32::try_from(len).map_err(|_| Error::AllocationTooLarge)?;
        let layout = RawEnv::layout(len).map_err(|_| Error::AllocationTooLarge)?;
        let pointer = self.reserve(ENV, layout.size())?.cast::<RawEnv>();
        // SAFETY: the allocation has room for exactly len initialized slots.
        // Read both inputs only after reserve, then initialize without another
        // collecting operation before publishing the completed environment.
        unsafe {
            let value = CellRef::new(value.raw.read());
            pointer.as_ptr().write(RawEnv {
                up: up.map(|root| EnvRef::new(root.raw.read())),
                len: header_len,
            });
            let slots = RawEnv::slots(pointer);
            for index in 0..len {
                slots.add(index).write(value);
            }
        }
        Ok(roots.push::<EnvKind>(pointer))
    }
    pub fn env_view<'v>(&'v self, root: EnvRoot<'_, 'h>) -> EnvView<'v, 'h> {
        EnvView::new(root.raw.read())
    }
    /// With `env_set_up` and `publish_cell`, one of the three audited
    /// mutators of published objects: a stored cell edge is always preceded
    /// by its owner's barrier. Does not allocate or collect.
    pub fn env_set(&mut self, env: EnvRoot<'_, 'h>, index: usize, cell: CellRoot<'_, 'h>) {
        self.raw.write_barrier(env.raw.read().cast());
        unsafe {
            let pointer = env.raw.read();
            assert!(
                index < pointer.as_ref().len as usize,
                "environment slot out of bounds"
            );
            RawEnv::slots(pointer)
                .add(index)
                .write(CellRef::new(cell.raw.read()));
        }
    }
    /// Set a lexical parent after registering a cyclic bootstrap graph.
    /// Part of the audited barrier surface (see `publish_cell`).
    pub fn env_set_up(&mut self, env: EnvRoot<'_, 'h>, up: Option<EnvRoot<'_, 'h>>) {
        self.raw.write_barrier(env.raw.read().cast());
        unsafe {
            (*env.raw.read().as_ptr()).up = up.map(|root| EnvRef::new(root.raw.read()));
        }
    }
    pub fn thunk<'r>(
        &self,
        roots: &Roots<'r, 'h>,
        env: EnvRoot<'_, 'h>,
        node: GlobalNode,
    ) -> ValueRoot<'r, 'h> {
        roots.push::<ValueKind>(RawValue::Thunk {
            env: env.raw.read(),
            node,
        })
    }
    pub fn lambda<'r>(
        &self,
        roots: &Roots<'r, 'h>,
        env: EnvRoot<'_, 'h>,
        node: GlobalNode,
    ) -> ValueRoot<'r, 'h> {
        roots.push::<ValueKind>(RawValue::Lambda {
            env: env.raw.read(),
            node,
        })
    }
    /// Allocate an application cell without an intermediate value root.
    #[inline]
    pub fn app_cell<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        fun: CellRoot<'_, 'h>,
        arg: CellRoot<'_, 'h>,
    ) -> Result<CellRoot<'r, 'h>> {
        // SAFETY: CELL describes the nonzero, unpadded RawCell layout.
        let pointer =
            unsafe { self.reserve_fixed::<{ size_of::<RawCell>() }>(CELL)? }.cast::<RawCell>();
        // Publish an initialized cell before reserving the application. That
        // reservation may collect; a blackhole contains no managed edges.
        unsafe { RawCell::initialize(pointer, Word::BLACKHOLE) };
        let cell = roots.push::<CellKind>(pointer);
        // SAFETY: APP describes the nonzero, unpadded RawApp layout.
        let app = unsafe { self.reserve_fixed::<{ size_of::<RawApp>() }>(APP)? }.cast::<RawApp>();
        // Reload all three roots after the collecting reservation, then publish
        // the application through the cell without another collecting call.
        // The cell may have been promoted while reserving its application;
        // publish_cell therefore takes its barrier only now, on the reloaded root.
        unsafe {
            app.as_ptr().write(RawApp {
                fun: CellRef::new(fun.raw.read()),
                arg: CellRef::new(arg.raw.read()),
            });
        }
        self.publish_cell(cell, Word::app(app));
        Ok(cell)
    }

    pub fn app<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        fun: CellRoot<'_, 'h>,
        arg: CellRoot<'_, 'h>,
        partial: bool,
    ) -> Result<ValueRoot<'r, 'h>> {
        // SAFETY: APP describes RawApp, whose Rust size includes alignment.
        let pointer =
            unsafe { self.reserve_fixed::<{ size_of::<RawApp>() }>(APP)? }.cast::<RawApp>();
        unsafe {
            pointer.as_ptr().write(RawApp {
                fun: CellRef::new(fun.raw.read()),
                arg: CellRef::new(arg.raw.read()),
            })
        };
        Ok(roots.push::<ValueKind>(if partial {
            RawValue::PrimOpApp(pointer)
        } else {
            RawValue::App(pointer)
        }))
    }
    pub fn failed<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        error: crate::Error,
    ) -> Result<ValueRoot<'r, 'h>> {
        // SAFETY: ERROR has the unpadded fixed layout of RawError.
        let pointer =
            unsafe { self.reserve_fixed::<{ size_of::<RawError>() }>(ERROR)? }.cast::<RawError>();
        unsafe { pointer.as_ptr().write(RawError { error }) };
        Ok(roots.push::<ValueKind>(RawValue::Failed(pointer)))
    }
    pub fn primop<'r>(&self, roots: &Roots<'r, 'h>, id: usize) -> ValueRoot<'r, 'h> {
        roots.push::<ValueKind>(RawValue::PrimOp(id))
    }
    fn decode<'v>(&'v self, value: RawValue) -> ValueView<'v, 'h> {
        match value {
            RawValue::Int(v) => ValueView::Int(v),
            RawValue::Float(v) => ValueView::Float(v),
            RawValue::Bool(v) => ValueView::Bool(v),
            RawValue::Null => ValueView::Null,
            RawValue::Blackhole => ValueView::Blackhole,
            RawValue::String(p) => ValueView::String(StringView::new(p)),
            RawValue::Path(p) => ValueView::Path(PathView::new(p)),
            RawValue::List(p) => ValueView::List(ListView::new(p)),
            RawValue::Attrs(p) => ValueView::Attrs(BindingsView::new(p)),
            RawValue::Lambda { env, node } => ValueView::Lambda {
                env: EnvView::new(env),
                node,
            },
            RawValue::Thunk { env, node } => {
                // Evaluating it panics in every build. Tests also catch code
                // that would pass the cell on without evaluating it.
                debug_assert!(node != DEAD_SLOT_NODE, "{DEAD_SLOT_READ}");
                ValueView::Thunk {
                    env: EnvView::new(env),
                    node,
                }
            }
            RawValue::App(p) => ValueView::App(AppView::new(p)),
            RawValue::PrimOpApp(p) => ValueView::PrimOpApp(AppView::new(p)),
            RawValue::PrimOp(id) => ValueView::PrimOp(id),
            RawValue::Failed(p) => ValueView::Failed(unsafe { &p.as_ref().error }),
        }
    }
}

/// What a claimed cell was waiting to have evaluated. The roots in it are what
/// keeps that alive until the cell has its value.
#[derive(Clone, Copy)]
pub(crate) enum Suspension<'r, 'h> {
    /// The environment and the immutable node are the whole thunk.
    Thunk {
        env: EnvRoot<'r, 'h>,
        node: GlobalNode,
        /// The object that holds both, if the node does not fit in a cell: restoring
        /// the cell must not need memory.
        boxed: Option<Root<'r, 'h, ClosureKind>>,
    },
    App {
        /// The application object itself, which restoring the cell needs in
        /// addition to the function and the argument.
        saved: ValueRoot<'r, 'h>,
        fun: CellRoot<'r, 'h>,
        arg: CellRoot<'r, 'h>,
    },
}

impl<'r, 'h> Suspension<'r, 'h> {
    #[inline]
    fn root(roots: &Roots<'r, 'h>, suspension: Word) -> Self {
        // SAFETY: just taken from a live cell.
        let value = unsafe { suspension.decode() };
        match value {
            RawValue::Thunk { env, node } => Self::Thunk {
                env: roots.push::<EnvKind>(env),
                node,
                boxed: suspension
                    .boxed_closure()
                    .map(|closure| roots.push::<ClosureKind>(closure)),
            },
            RawValue::App(pointer) => {
                let app = AppView::new(pointer);
                Self::App {
                    saved: roots.push::<ValueKind>(value),
                    fun: app.fun().root(roots),
                    arg: app.arg().root(roots),
                }
            }
            _ => unreachable!("only a suspension is claimed"),
        }
    }
}

fn array_bytes<T>(len: usize) -> Result<usize> {
    len.checked_mul(size_of::<T>())
        .ok_or(Error::AllocationTooLarge)
}
unsafe fn slice<'v, T>(value: RawSlice<T>) -> &'v [T] {
    unsafe { std::slice::from_raw_parts(value.ptr.as_ptr(), value.len) }
}

macro_rules! view {
    ($name:ident, $raw:ty) => {
        #[derive(Clone, Copy)]
        pub(crate) struct $name<'v, 'h> {
            pointer: NonNull<$raw>,
            borrow: PhantomData<&'v Heap<'h>>,
        }
        impl<'v, 'h> $name<'v, 'h> {
            fn new(pointer: NonNull<$raw>) -> Self {
                Self {
                    pointer,
                    borrow: PhantomData,
                }
            }
        }
    };
}
view!(StringView, RawStr);
view!(PathView, RawPath);
view!(ListView, RawList);
view!(EnvView, RawEnv);
view!(BindingsView, RawBindings);
view!(CellView, RawCell);
view!(AppView, RawApp);

#[derive(Clone, Copy)]
// Match RawValue's variant order so safe decoding can retain its discriminant.
// decode still matches variants explicitly; correctness assumes no shared layout.
pub(crate) enum ValueView<'v, 'h> {
    Null,
    Int(i64),
    Float(f64),
    Bool(bool),
    String(StringView<'v, 'h>),
    Path(PathView<'v, 'h>),
    Attrs(BindingsView<'v, 'h>),
    List(ListView<'v, 'h>),
    Lambda {
        env: EnvView<'v, 'h>,
        node: GlobalNode,
    },
    PrimOp(usize),
    PrimOpApp(AppView<'v, 'h>),
    Failed(&'v crate::Error),
    Blackhole,
    Thunk {
        env: EnvView<'v, 'h>,
        node: GlobalNode,
    },
    App(AppView<'v, 'h>),
}
impl<'v, 'h> CellView<'v, 'h> {
    pub fn root<'r>(self, roots: &Roots<'r, 'h>) -> CellRoot<'r, 'h> {
        roots.push::<CellKind>(self.pointer)
    }
}
impl<'v, 'h> EnvView<'v, 'h> {
    pub fn len(self) -> usize {
        unsafe { self.pointer.as_ref().len as usize }
    }
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
    pub fn up(self) -> Option<Self> {
        unsafe { self.pointer.as_ref().up }.map(|up| Self::new(up.get()))
    }
    pub fn get(self, index: usize) -> Option<CellView<'v, 'h>> {
        if index >= self.len() {
            return None;
        }
        let slot = unsafe { RawEnv::slots(self.pointer).add(index).read() };
        Some(CellView::new(slot.get()))
    }
    pub fn root<'r>(self, roots: &Roots<'r, 'h>) -> EnvRoot<'r, 'h> {
        roots.push::<EnvKind>(self.pointer)
    }
}
impl<'v, 'h> AppView<'v, 'h> {
    pub fn fun(self) -> CellView<'v, 'h> {
        CellView::new(unsafe { self.pointer.as_ref().fun }.get())
    }
    pub fn arg(self) -> CellView<'v, 'h> {
        CellView::new(unsafe { self.pointer.as_ref().arg }.get())
    }
    pub fn root<'r>(self, roots: &Roots<'r, 'h>, partial: bool) -> ValueRoot<'r, 'h> {
        roots.push::<ValueKind>(if partial {
            RawValue::PrimOpApp(self.pointer)
        } else {
            RawValue::App(self.pointer)
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RootedAttr<'r, 'h> {
    pub name: Symbol,
    pub pos: SrcPos,
    pub value: CellRoot<'r, 'h>,
}
/// Immutable compilation metadata, independent of any managed heap.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ThunkAttr {
    pub name: Symbol,
    pub node: GlobalNode,
}

/// The header and size of a flat set that one expression makes. `pos` is that
/// expression, which is then where all of the attributes come from too.
fn plan_block(
    pos: SrcPos,
    names: impl ExactSizeIterator<Item = Symbol> + Clone,
) -> Result<(Source, usize)> {
    let pos = pos.source();
    let len = names.len();
    if len == 0
        || len > crate::bindings::FLAT_MAX
        || pos.of_set() != pos
        || !names.clone().zip(names.skip(1)).all(|(a, b)| a < b)
    {
        return Err(Error::InvalidRange);
    }
    Ok((pos, block_bytes(len, 0)?))
}

/// The size of the objects for those of these nodes that do not fit in a cell.
fn boxes_bytes(nodes: impl Iterator<Item = GlobalNode>) -> usize {
    size_of::<RawClosure>() * nodes.filter(|&node| Word::needs_closure(node)).count()
}

/// A checked, bounded plan. Its fields cannot be changed after validation.
/// A batch constructs at most 64 cells and one flat binding allocation.
pub(crate) struct FlatThunkPlan<'a> {
    attrs: &'a [ThunkAttr],
    pos: Source,
    binding_bytes: usize,
    /// How much its thunks can need in addition to their cells.
    boxes_bytes: usize,
}
impl<'a> FlatThunkPlan<'a> {
    pub fn new(pos: SrcPos, attrs: &'a [ThunkAttr]) -> Result<Self> {
        let (pos, binding_bytes) = plan_block(pos, attrs.iter().map(|attr| attr.name))?;
        Ok(Self {
            attrs,
            pos,
            binding_bytes,
            boxes_bytes: boxes_bytes(attrs.iter().map(|attr| attr.node)),
        })
    }
}

/// Heap-independent sources for a nonrecursive, statically named flat set.
#[derive(Clone, Copy, Debug)]
pub(crate) enum LazyAttrSource {
    Thunk(GlobalNode),
    Variable {
        level: u32,
        displ: u32,
        fallback: GlobalNode,
    },
    Literal(u32),
    EmptyList,
}
#[derive(Clone, Copy, Debug)]
pub(crate) struct LazyAttr {
    pub name: Symbol,
    pub source: LazyAttrSource,
}
pub(crate) struct FlatLazyPlan<'a> {
    attrs: &'a [LazyAttr],
    pos: Source,
    binding_bytes: usize,
    /// How much its thunks can need in addition to their cells.
    boxes_bytes: usize,
}
impl<'a> FlatLazyPlan<'a> {
    pub fn new(pos: SrcPos, attrs: &'a [LazyAttr]) -> Result<Self> {
        let (pos, binding_bytes) = plan_block(pos, attrs.iter().map(|attr| attr.name))?;
        Ok(Self {
            attrs,
            pos,
            binding_bytes,
            boxes_bytes: boxes_bytes(attrs.iter().filter_map(|attr| match attr.source {
                LazyAttrSource::Thunk(node) => Some(node),
                LazyAttrSource::Variable { fallback, .. } => Some(fallback),
                LazyAttrSource::Literal(_) | LazyAttrSource::EmptyList => None,
            })),
        })
    }
}

pub(crate) enum NodeContents<'r, 'h> {
    Leaf(Vec<RootedAttr<'r, 'h>>),
    Inner {
        children: Vec<NodeRoot<'r, 'h>>,
        firsts: Vec<Symbol>,
    },
}
pub(crate) enum BindingsContents<'r, 'h> {
    Flat {
        attrs: Vec<RootedAttr<'r, 'h>>,
        pos: SrcPos,
    },
    Tree {
        root: NodeRoot<'r, 'h>,
        len: usize,
        pos: SrcPos,
    },
}

impl<'h> Heap<'h> {
    pub fn bindings_value<'r>(
        &self,
        roots: &Roots<'r, 'h>,
        set: BindingsRoot<'_, 'h>,
    ) -> ValueRoot<'r, 'h> {
        let view = self.bindings_view(set);
        let pointer = if view.is_empty() && view.pos() == SrcPos::NONE {
            let mut canonical = self.empty_attrs.borrow_mut();
            let canonical = canonical.get_or_insert_with(|| self.persist(set));
            canonical.root().raw.read()
        } else {
            set.raw.read()
        };
        roots.push::<ValueKind>(RawValue::Attrs(pointer))
    }
    pub fn bindings_view<'v>(&'v self, set: BindingsRoot<'_, 'h>) -> BindingsView<'v, 'h> {
        BindingsView::new(set.raw.read())
    }
    pub fn bindings_snapshot<'r>(
        &self,
        roots: &Roots<'r, 'h>,
        set: BindingsRoot<'_, 'h>,
    ) -> BindingsContents<'r, 'h> {
        let view = self.bindings_view(set);
        if view.len() <= crate::bindings::FLAT_MAX {
            BindingsContents::Flat {
                attrs: view.iter().map(|a| a.root(roots)).collect(),
                pos: view.pos(),
            }
        } else {
            let pointer = unsafe { set.raw.read().cast::<RawTreeBindings>().as_ref().root }.get();
            BindingsContents::Tree {
                root: roots.push::<NodeKind>(pointer),
                len: view.len(),
                pos: view.pos(),
            }
        }
    }
    pub fn node_snapshot<'r>(
        &self,
        roots: &Roots<'r, 'h>,
        node: NodeRoot<'_, 'h>,
    ) -> NodeContents<'r, 'h> {
        unsafe {
            match view_node(node.raw.read()) {
                NodeView::Leaf(Attributes { attrs, sources }) => NodeContents::Leaf(
                    attrs
                        .iter()
                        .map(|a| RootedAttr {
                            name: a.name(),
                            pos: SrcPos::new(sources.of(a), a.name()),
                            value: roots.push::<CellKind>(a.value.get()),
                        })
                        .collect(),
                ),
                NodeView::Inner { children, firsts } => NodeContents::Inner {
                    children: children
                        .iter()
                        .map(|p| roots.push::<NodeKind>(p.get()))
                        .collect(),
                    firsts: firsts.to_vec(),
                },
            }
        }
    }
    /// Build a bounded set of suspended expressions with one safepoint and no
    /// temporary cell roots. Every thunk captures the same rooted environment.
    pub fn flat_thunk_attrs<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        env: EnvRoot<'_, 'h>,
        plan: &FlatThunkPlan<'_>,
    ) -> Result<BindingsRoot<'r, 'h>> {
        // The plan validates payload geometry once. Physical extents belong to
        // the backend; account for both kinds without visiting individual attrs.
        let cells = self
            .raw
            .allocation_extent(CELL, size_of::<RawCell>())?
            .checked_mul(plan.attrs.len())
            .ok_or(Error::AllocationTooLarge)?;
        let pending = cells
            .checked_add(plan.boxes_bytes)
            .ok_or(Error::AllocationTooLarge)?
            .checked_add(
                self.raw
                    .allocation_extent(FLAT_BINDINGS, plan.binding_bytes)?,
            )
            .ok_or(Error::AllocationTooLarge)?;
        self.make_room(pending)?;
        // No collecting allocations or callbacks below. Each cell is fully
        // initialized before another allocation can fail. Ordinary scratch
        // storage holds at most 64 entries and cannot spill to the allocator.
        let env = env.raw.read();
        let mut attrs = SmallVec::<[RawAttr; 64]>::new();
        for attr in plan.attrs {
            #[cfg(test)]
            flat_thunk_allocation_checkpoint()?;
            let node = attr.node;
            // SAFETY: CELL is a known fixed RawCell descriptor. Both allocation
            // paths bypass collection, keeping env and prior cells stationary.
            let word = unsafe { word_for(&mut self.raw, RawValue::Thunk { env, node })? };
            let pointer = unsafe {
                match self
                    .raw
                    .try_allocate_known_fixed::<{ size_of::<RawCell>() }>(CELL)
                {
                    Some(pointer) => pointer,
                    None => self.raw.allocate_slow(CELL, size_of::<RawCell>())?,
                }
            }
            .cast::<RawCell>();
            unsafe { RawCell::initialize(pointer, word) };
            attrs.push(RawAttr::new(attr.name, 0, CellRef::new(pointer)));
        }
        #[cfg(test)]
        flat_thunk_allocation_checkpoint()?;
        let header = unsafe {
            match self.raw.try_allocate(FLAT_BINDINGS, plan.binding_bytes) {
                Some(pointer) => pointer,
                None => self.raw.allocate_slow(FLAT_BINDINGS, plan.binding_bytes)?,
            }
        };
        // No fallible operation remains between header allocation and complete
        // initialization. Failed earlier batches contain only valid cells.
        unsafe {
            header.cast::<RawBindings>().as_ptr().write(RawBindings {
                pos: plan.pos,
                len: plan.attrs.len() as u32,
            });
            std::ptr::copy_nonoverlapping(
                attrs.as_ptr(),
                header.as_ptr().add(FLAT_ATTRS_OFFSET).cast(),
                attrs.len(),
            );
        }
        Ok(roots.push::<BindingsKind>(header.cast()))
    }

    /// Build mixed lazy attributes without registering each shared cell as a
    /// temporary root. The environment and persistent leases own every input.
    pub fn flat_lazy_attrs<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        env: EnvRoot<'_, 'h>,
        plan: &FlatLazyPlan<'_>,
        literals: &[Option<Lease<'h, CellKind>>],
        empty_list: CellRoot<'_, 'h>,
        uninit: CellRoot<'_, 'h>,
    ) -> Result<BindingsRoot<'r, 'h>> {
        fn variable<'v, 'h>(
            mut env: EnvView<'v, 'h>,
            level: u32,
            displ: u32,
        ) -> Result<CellView<'v, 'h>> {
            for _ in 0..level {
                env = env.up().ok_or(Error::InvalidRange)?;
            }
            env.get(displ as usize).ok_or(Error::InvalidRange)
        }
        fn prepare<'h>(
            env: EnvView<'_, 'h>,
            plan: &FlatLazyPlan<'_>,
            literals: &[Option<Lease<'h, CellKind>>],
            empty: CellPtr,
            missing: CellPtr,
            attrs: &mut SmallVec<[RawAttr; 64]>,
        ) -> Result<u64> {
            debug_assert!(attrs.is_empty());
            let mut thunks = 0u64;
            for (index, attr) in plan.attrs.iter().enumerate() {
                let value = match attr.source {
                    LazyAttrSource::Thunk(_) => {
                        thunks |= 1u64 << index;
                        missing
                    }
                    LazyAttrSource::Variable { level, displ, .. } => {
                        let value = variable(env, level, displ)?.pointer;
                        if value == missing {
                            thunks |= 1u64 << index;
                        }
                        value
                    }
                    LazyAttrSource::Literal(index) => {
                        let literal = literals
                            .get(index as usize)
                            .and_then(Option::as_ref)
                            .ok_or(Error::InvalidRange)?;
                        literal.root().raw.read()
                    }
                    LazyAttrSource::EmptyList => empty,
                };
                attrs.push(RawAttr::new(attr.name, 0, CellRef::new(value)));
            }
            Ok(thunks)
        }
        let mut attrs = SmallVec::<[RawAttr; 64]>::new();
        let mut thunks = prepare(
            self.env_view(env),
            plan,
            literals,
            empty_list.raw.read(),
            uninit.raw.read(),
            &mut attrs,
        )?;
        let pending = (thunks.count_ones() as usize)
            .checked_mul(size_of::<RawCell>())
            .ok_or(Error::AllocationTooLarge)?
            .checked_add(plan.boxes_bytes)
            .ok_or(Error::AllocationTooLarge)?
            .checked_add(
                self.raw
                    .allocation_extent(FLAT_BINDINGS, plan.binding_bytes)?,
            )
            .ok_or(Error::AllocationTooLarge)?;
        if self.make_room(pending)? {
            // Scratch is not a root, so its pointers are stale. Rebuild it from
            // the rooted environment and persistent leases.
            attrs.clear();
            thunks = prepare(
                self.env_view(env),
                plan,
                literals,
                empty_list.raw.read(),
                uninit.raw.read(),
                &mut attrs,
            )
            .expect("collection preserves validated sources");
        }
        // Without GC, all source pointers remain current and are reused without
        // another environment walk. Raw refill below cannot collect. Each
        // placeholder is a valid sentinel pointer until its thunk is initialized.
        let environment = env.raw.read();
        while thunks != 0 {
            let index = thunks.trailing_zeros() as usize;
            thunks &= thunks - 1;
            let node = match plan.attrs[index].source {
                LazyAttrSource::Thunk(node) => node,
                LazyAttrSource::Variable { fallback, .. } => fallback,
                _ => unreachable!("only suspended sources enter the thunk mask"),
            };
            #[cfg(test)]
            flat_thunk_allocation_checkpoint()?;
            let env = environment;
            let word = unsafe { word_for(&mut self.raw, RawValue::Thunk { env, node })? };
            let pointer = unsafe {
                match self
                    .raw
                    .try_allocate_known_fixed::<{ size_of::<RawCell>() }>(CELL)
                {
                    Some(pointer) => pointer,
                    None => self.raw.allocate_slow(CELL, size_of::<RawCell>())?,
                }
            }
            .cast::<RawCell>();
            unsafe { RawCell::initialize(pointer, word) };
            attrs[index].value = CellRef::new(pointer);
        }
        #[cfg(test)]
        flat_thunk_allocation_checkpoint()?;
        let pointer = unsafe {
            match self.raw.try_allocate(FLAT_BINDINGS, plan.binding_bytes) {
                Some(pointer) => pointer,
                None => self.raw.allocate_slow(FLAT_BINDINGS, plan.binding_bytes)?,
            }
        };
        unsafe {
            pointer.cast::<RawBindings>().as_ptr().write(RawBindings {
                pos: plan.pos,
                len: attrs.len() as u32,
            });
            std::ptr::copy_nonoverlapping(
                attrs.as_ptr(),
                pointer.as_ptr().add(FLAT_ATTRS_OFFSET).cast(),
                attrs.len(),
            );
        }
        Ok(roots.push::<BindingsKind>(pointer.cast()))
    }

    /// Copy only names whose persistent string cells have not been cached yet.
    /// The returned symbols carry no heap references, so callers may allocate
    /// their cells after this bounded view has ended.
    pub fn missing_attr_names(
        &self,
        input: BindingsRoot<'_, 'h>,
        names: &[Option<Lease<'h, CellKind>>],
    ) -> Vec<Symbol> {
        let mut source = BindingsLeafCursor::new(self.bindings_view(input));
        let mut missing = Vec::new();
        while !source.leaf.is_empty() {
            for attr in source.leaf {
                let name = attr.name();
                if names
                    .get(name.0 as usize)
                    .and_then(Option::as_ref)
                    .is_none()
                {
                    missing.push(name);
                }
            }
            source.consume(source.leaf.len());
        }
        missing
    }

    /// Build lazy `function name value` applications with one collecting boundary.
    /// Name cells are persistent leases prepared by the caller; the function is
    /// never forced, including for empty sets. Output positions are discarded.
    pub fn map_attrs_lazy<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        input: BindingsRoot<'_, 'h>,
        function: CellRoot<'_, 'h>,
        names: &[Option<Lease<'h, CellKind>>],
    ) -> Result<BindingsRoot<'r, 'h>> {
        let len = self.bindings_view(input).len();
        if len == 0 {
            return self.alloc_flat_bindings(roots, SrcPos::NONE, &[]);
        }
        let header_len = u32::try_from(len).map_err(|_| Error::AllocationTooLarge)?;
        let flat = len <= crate::bindings::FLAT_MAX;
        let leaf_count = len.div_ceil(LEAF_MAX);
        let mut pending = 0usize;
        let mut account = |kind, bytes, count: usize| -> Result<()> {
            let extent = self.raw.allocation_extent(kind, bytes)?;
            pending = pending
                .checked_add(extent.checked_mul(count).ok_or(Error::AllocationTooLarge)?)
                .ok_or(Error::AllocationTooLarge)?;
            Ok(())
        };
        let applications = len.checked_mul(2).ok_or(Error::AllocationTooLarge)?;
        account(APP, size_of::<RawApp>(), applications)?;
        account(CELL, size_of::<RawCell>(), applications)?;
        if flat {
            account(FLAT_BINDINGS, block_bytes(len, 0)?, 1)?;
        } else {
            for range in even_chunks(len, LEAF_MAX) {
                account(ATTRS, block_bytes(range.len(), 0)?, 1)?;
            }
            let mut count = leaf_count;
            while count > 1 {
                for children in even_chunks(count, INNER_MAX) {
                    account(NODE, inner_bytes(children.len()), 1)?;
                }
                count = count.div_ceil(INNER_MAX);
            }
            account(TREE_BINDINGS, size_of::<RawTreeBindings>(), 1)?;
        }
        let mut nodes = Vec::<NodeRef>::new();
        let mut parents = Vec::<NodeRef>::new();
        if !flat {
            nodes
                .try_reserve_exact(leaf_count)
                .map_err(|_| Error::OutOfMemory)?;
            parents
                .try_reserve_exact(leaf_count.div_ceil(INNER_MAX))
                .map_err(|_| Error::OutOfMemory)?;
        }
        self.make_room(pending)?;
        // No collection or arbitrary callbacks below. Every allocated payload is
        // initialized before another allocation can fail. A failed batch leaves
        // only valid, unreachable objects, safe to trace or destroy afterwards.
        #[inline]
        unsafe fn allocate(raw: &mut RawHeap, kind: usize, bytes: usize) -> Result<NonNull<u8>> {
            #[cfg(test)]
            map_attrs_allocation_checkpoint()?;
            if let Some(pointer) = unsafe { raw.try_allocate(kind, bytes) } {
                return Ok(pointer);
            }
            unsafe { raw.allocate_slow(kind, bytes) }
        }
        // Reload every input after the sole collecting boundary. Views and raw
        // pointers stay private to this construction, whose allocator cannot GC.
        let source: BindingsView<'_, 'h> = BindingsView::new(input.raw.read());
        let mut source = BindingsLeafCursor::new(source);
        let function = CellRef::new(function.raw.read());
        let mut attrs = SmallVec::<[RawAttr; 64]>::new();
        let mut name_cells = SmallVec::<[CellRef; 64]>::new();
        // A flat set can be larger than a leaf.
        let chunk = if flat { len } else { LEAF_MAX };
        for range in even_chunks(len, chunk) {
            let count = range.len();
            attrs.clear();
            name_cells.clear();
            while attrs.len() < count {
                let take = (count - attrs.len()).min(source.leaf.len());
                assert!(take != 0, "validated attribute count");
                for attr in &source.leaf[..take] {
                    // Validate while filling ordinary scratch storage, before
                    // reserving this leaf's managed payload. Earlier apps and
                    // leaves are fully initialized even if a name is missing.
                    let name = names
                        .get(attr.name().0 as usize)
                        .and_then(Option::as_ref)
                        .ok_or(Error::InvalidRange)?;
                    name_cells.push(CellRef::new(unsafe { name.raw.read() }));
                    // None of them has a position, so the block needs no list.
                    attrs.push(RawAttr::new(attr.name(), 0, attr.value));
                }
                source.consume(take);
            }
            // At most128 objects of each kind. The pair reservation commits
            // neither run until BOTH spaces fit, including cold refill failure.
            // Cross-edges are initialized together before any further fallible
            // operation; no temporary Null-cell initialization is necessary.
            #[cfg(test)]
            map_attrs_allocation_checkpoint()?;
            let (cells, apps) = unsafe {
                self.raw
                    .allocate_known_fixed_pair::<{ size_of::<RawCell>() }, { size_of::<RawApp>() }>(
                        CELL,
                        2 * count,
                        APP,
                        2 * count,
                    )?
            };
            let cells = cells.cast::<RawCell>();
            let apps = apps.cast::<RawApp>();
            // Every scratch entry and name cell was validated before either
            // run was reserved. This bounded loop cannot allocate, fail or call
            // user code, and initializes every app and cell exactly once.
            for (index, (attr, name)) in attrs.iter_mut().zip(&name_cells).enumerate() {
                unsafe {
                    let first_cell = cells.add(2 * index);
                    let second_cell = cells.add(2 * index + 1);
                    let first_app = apps.add(2 * index);
                    let second_app = apps.add(2 * index + 1);
                    first_app.as_ptr().write(RawApp {
                        fun: function,
                        arg: *name,
                    });
                    second_app.as_ptr().write(RawApp {
                        fun: CellRef::new(first_cell),
                        arg: attr.value,
                    });
                    RawCell::initialize(first_cell, Word::app(first_app));
                    RawCell::initialize(second_cell, Word::app(second_app));
                    attr.value = CellRef::new(second_cell);
                }
            }
            let kind = if flat { FLAT_BINDINGS } else { ATTRS };
            let block = unsafe { allocate(&mut self.raw, kind, block_bytes(count, 0)?)? }
                .cast::<RawBindings>();
            unsafe {
                block.write(RawBindings {
                    pos: Source::NONE,
                    len: count as u32,
                });
                attrs_start(block)
                    .copy_from_nonoverlapping(NonNull::from(attrs.as_slice()).cast(), count);
            }
            if flat {
                return Ok(roots.push::<BindingsKind>(block));
            }
            nodes.push(NodeRef::new(block.cast()));
        }
        // SAFETY: the nodes are initialized, and the allocator gives the room.
        let root = unsafe {
            link_levels(&mut nodes, &mut parents, |bytes| {
                allocate(&mut self.raw, NODE, bytes)
            })?
        };
        let header =
            unsafe { allocate(&mut self.raw, TREE_BINDINGS, size_of::<RawTreeBindings>())? }
                .cast::<RawTreeBindings>();
        unsafe {
            header.as_ptr().write(RawTreeBindings {
                header: RawBindings {
                    pos: Source::NONE,
                    len: header_len,
                },
                root,
            })
        };
        Ok(roots.push::<BindingsKind>(header.cast()))
    }

    /// Merge with whole-leaf sharing and a single collecting boundary. Both input owners
    /// remain rooted; after preflight, construction only calls the raw allocator
    /// (which cannot collect) and publishes the completed tree once. Separate
    /// leaf allocations allow later path updates to reclaim individual leaves.
    pub fn merge_tree_bindings<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        left: BindingsRoot<'_, 'h>,
        right: BindingsRoot<'_, 'h>,
    ) -> Result<BindingsRoot<'r, 'h>> {
        // The sum bounds the union and all output allocations. Counting exact
        // duplicate names first would traverse overlapping leaves twice. This
        // bounded batch may collect conservatively when that upper bound reaches
        // the threshold; it never reserves the entire bound in the managed heap.
        let len = self
            .bindings_view(left)
            .len()
            .checked_add(self.bindings_view(right).len())
            .ok_or(Error::AllocationTooLarge)?;
        if len <= crate::bindings::FLAT_MAX {
            return Err(Error::InvalidRange);
        }
        // Count leaf boundaries only, without scanning their attributes. Every
        // reused leaf can cause at most one extra partial copied leaf. With B
        // input leaves and T input attrs, and at least M attrs in a full leaf,
        // copied leaves <= ceil(T/M)+B, and total output leaves <= ceil(T/M)+2B
        // (also at most T nonempty leaves).
        let leafs_in = |view| {
            let mut cursor = BindingsLeafCursor::new(view);
            let mut count = 0usize;
            while !cursor.leaf.is_empty() {
                count += 1;
                cursor.consume(cursor.leaf.len());
            }
            count
        };
        let input_leaves = leafs_in(self.bindings_view(left))
            .checked_add(leafs_in(self.bindings_view(right)))
            .ok_or(Error::AllocationTooLarge)?;
        let copied_leaves = len
            .div_ceil(FULL_LEAF_MIN)
            .checked_add(input_leaves)
            .ok_or(Error::AllocationTooLarge)?
            .min(len);
        let leaf_count = copied_leaves
            .checked_add(input_leaves)
            .ok_or(Error::AllocationTooLarge)?
            .min(len);
        // No leaf is larger than this, and its attributes are not if each has a
        // source of its own.
        let mut pending = len
            .checked_mul(size_of::<RawAttr>() + size_of::<Source>())
            .and_then(|bytes| {
                let empty = self.raw.allocation_extent(ATTRS, block_bytes(0, 1).ok()?);
                bytes.checked_add(copied_leaves.checked_mul(empty.ok()?)?)
            })
            .ok_or(Error::AllocationTooLarge)?;
        let mut count = leaf_count;
        while count > 1 {
            for range in even_chunks(count, INNER_MAX) {
                let extent = self.raw.allocation_extent(NODE, inner_bytes(range.len()))?;
                pending = pending
                    .checked_add(extent)
                    .ok_or(Error::AllocationTooLarge)?;
            }
            count = count.div_ceil(INNER_MAX);
        }
        pending = pending
            .checked_add(
                self.raw
                    .allocation_extent(TREE_BINDINGS, size_of::<RawTreeBindings>())?,
            )
            .ok_or(Error::AllocationTooLarge)?;
        // Reserve both work vectors before entering the batch. Their capacities
        // suffice for all levels, so construction never grows a Vec or calls
        // arbitrary code. They contain only private unrooted node pointers.
        let mut nodes = Vec::<NodeRef>::new();
        nodes
            .try_reserve_exact(leaf_count)
            .map_err(|_| Error::OutOfMemory)?;
        let mut parents = Vec::<NodeRef>::new();
        parents
            .try_reserve_exact(leaf_count.div_ceil(INNER_MAX))
            .map_err(|_| Error::OutOfMemory)?;
        self.make_room(pending)?;

        // No collecting operation is allowed below this point until the final
        // root is published. Raw allocation preserves existing object addresses;
        // even a refill only adds a disjoint allocation. Each payload is fully
        // initialized before the next allocation, so an OOM leaves only valid,
        // unreachable objects for the next collection or heap destruction.
        #[inline]
        unsafe fn allocate(raw: &mut RawHeap, kind: usize, bytes: usize) -> Result<NonNull<u8>> {
            #[cfg(test)]
            tree_merge_allocation_checkpoint()?;
            if let Some(pointer) = unsafe { raw.try_allocate(kind, bytes) } {
                return Ok(pointer);
            }
            unsafe { raw.allocate_slow(kind, bytes) }
        }
        // Source roots belong to this heap and were reloaded after the sole
        // collection point. These private views live only inside the batch;
        // no reference or unrooted pointer is returned through the safe API.
        let left: BindingsView<'_, 'h> = BindingsView::new(left.raw.read());
        let right: BindingsView<'_, 'h> = BindingsView::new(right.raw.read());
        let mut left = MergeLeafCursor::new(left);
        let mut right = MergeLeafCursor::new(right);
        struct MergeDecision {
            shared: Option<(NodeRef, usize, usize, usize)>,
            left_disjoint: bool,
            right_disjoint: bool,
        }
        #[inline(always)]
        fn next_run(left: &MergeLeafCursor<'_>, right: &MergeLeafCursor<'_>) -> MergeDecision {
            let a = left.inner.leaf;
            let b = right.inner.leaf;
            let left_node = left.current_whole;
            let right_node = right.current_whole;
            if let Some(node) = left_node {
                if right_node == Some(node) {
                    return MergeDecision {
                        shared: Some((node, a.len(), b.len(), b.len())),
                        left_disjoint: false,
                        right_disjoint: false,
                    };
                }
            }
            let left_disjoint =
                !a.is_empty() && (b.is_empty() || a[a.len() - 1].name() < b[0].name());
            let right_disjoint =
                !b.is_empty() && (a.is_empty() || b[b.len() - 1].name() < a[0].name());
            let shared = if left_disjoint {
                left_node.map(|node| (node, a.len(), 0, a.len()))
            } else if right_disjoint {
                right_node.map(|node| (node, 0, b.len(), b.len()))
            } else {
                None
            };
            MergeDecision {
                shared,
                left_disjoint,
                right_disjoint,
            }
        }
        let mut output_len = 0usize;
        while !left.inner.leaf.is_empty() || !right.inner.leaf.is_empty() {
            let mut decision = next_run(&left, &right);
            if let Some((node, take_left, take_right, count)) = decision.shared {
                nodes.push(node);
                output_len += count;
                if take_left != 0 {
                    left.consume(take_left);
                }
                if take_right != 0 {
                    right.consume(take_right);
                }
                continue;
            }
            // No shared leaf is pending. Fill a bounded uncommitted payload
            // directly, stopping before the next reusable leaf. The guard owns
            // the raw heap borrow: neither allocation nor GC can intervene.
            // Cancellation exposes no object; RawAttr owns no drop resources.
            #[cfg(test)]
            tree_merge_allocation_checkpoint()?;
            let reservation = self.raw.reserve_variable(ATTRS, LEAF_BYTES)?;
            // SAFETY: the room just reserved, which nobody else has seen.
            let mut leaf = unsafe { BlockWriter::new(reservation.payload(), LEAF_BYTES) };
            left.numbers.reset();
            right.numbers.reset();
            loop {
                let a = left.inner.leaf;
                let b = right.inner.leaf;
                if decision.left_disjoint {
                    left.copy(a.len(), &mut leaf);
                } else if decision.right_disjoint {
                    right.copy(b.len(), &mut leaf);
                } else {
                    let (mut i, mut j) = (0, 0);
                    while i < a.len() && j < b.len() && !leaf.is_full() {
                        if b[j].name() <= a[i].name() {
                            i += usize::from(a[i].name() == b[j].name());
                            leaf.push(&b[j], right.inner.sources, &mut right.numbers);
                            j += 1;
                        } else {
                            leaf.push(&a[i], left.inner.sources, &mut left.numbers);
                            i += 1;
                        }
                    }
                    left.consume(i);
                    right.consume(j);
                }
                if leaf.is_full() || (left.inner.leaf.is_empty() && right.inner.leaf.is_empty()) {
                    break;
                }
                decision = next_run(&left, &right);
                if decision.shared.is_some() {
                    break;
                }
            }
            // Publish only the initialized prefix, with its exact length, before
            // the next fallible allocation. The unfilled tail stays available to
            // subsequent payloads and retains no pointer edges.
            output_len += leaf.len();
            let bytes = leaf.finish()?;
            let leaf = unsafe { reservation.commit(bytes)? };
            nodes.push(NodeRef::new(leaf.cast()));
        }
        let header_len = u32::try_from(output_len).map_err(|_| Error::AllocationTooLarge)?;
        if output_len <= crate::bindings::FLAT_MAX {
            return Err(Error::InvalidRange);
        }
        // SAFETY: the nodes are initialized, and the allocator gives the room.
        let root = unsafe {
            link_levels(&mut nodes, &mut parents, |bytes| {
                allocate(&mut self.raw, NODE, bytes)
            })?
        };
        let header =
            unsafe { allocate(&mut self.raw, TREE_BINDINGS, size_of::<RawTreeBindings>())? }
                .cast::<RawTreeBindings>();
        unsafe {
            header.as_ptr().write(RawTreeBindings {
                header: RawBindings {
                    pos: Source::NONE,
                    len: header_len,
                },
                root,
            });
        }
        Ok(roots.push::<BindingsKind>(header.cast()))
    }

    /// Merge two flat sets directly into one flat allocation, when their union
    /// fits. The right operand wins; a newly constructed result has no position.
    /// Empty-operand identity is handled by the bindings operation's caller.
    pub fn merge_flat_bindings<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        left: BindingsRoot<'_, 'h>,
        right: BindingsRoot<'_, 'h>,
    ) -> Result<Option<BindingsRoot<'r, 'h>>> {
        let left_len = self.bindings_view(left).len();
        let right_len = self.bindings_view(right).len();
        if left_len > crate::bindings::FLAT_MAX || right_len > crate::bindings::FLAT_MAX {
            return Ok(None);
        }
        // Most unions fit whatever they have in common. Count the others first.
        if left_len + right_len > crate::bindings::FLAT_MAX {
            let left = self.bindings_view(left).block().attrs;
            let right = self.bindings_view(right).block().attrs;
            let (mut i, mut j, mut shared) = (0, 0, 0);
            while i < left.len() && j < right.len() {
                let (a, b) = (left[i].name(), right[j].name());
                i += usize::from(a <= b);
                j += usize::from(b <= a);
                shared += usize::from(a == b);
            }
            if left_len + right_len - shared > crate::bindings::FLAT_MAX {
                return Ok(None);
            }
        }
        let most = (left_len + right_len).min(crate::bindings::FLAT_MAX);
        let sources = self.bindings_view(left).block().sources.len()
            + self.bindings_view(right).block().sources.len();
        // The writer wants room for one source more.
        let most_bytes = block_bytes(most, sources.min(most) + 1)?;
        let reservation = self.reserve_up_to(FLAT_BINDINGS, most_bytes)?;
        // That may have moved both operands. Reload their rooted owners here;
        // neither these borrows nor unrooted cell pointers cross another GC.
        let left: BindingsView<'_, 'h> = BindingsView::new(left.raw.read());
        let right: BindingsView<'_, 'h> = BindingsView::new(right.raw.read());
        let (left, right) = (left.block(), right.block());
        let (a, b) = (left.attrs, right.attrs);
        let (mut a_numbers, mut b_numbers) = (Renumbering::new(), Renumbering::new());
        // SAFETY: the room just reserved, which nobody else has seen.
        let mut block = unsafe { BlockWriter::new(reservation.payload(), most_bytes) };
        let (mut i, mut j) = (0, 0);
        while i < a.len() && j < b.len() {
            if b[j].name() <= a[i].name() {
                i += usize::from(a[i].name() == b[j].name());
                block.push(&b[j], right.sources, &mut b_numbers);
                j += 1;
            } else {
                block.push(&a[i], left.sources, &mut a_numbers);
                i += 1;
            }
        }
        for attr in &a[i..] {
            block.push(attr, left.sources, &mut a_numbers);
        }
        for attr in &b[j..] {
            block.push(attr, right.sources, &mut b_numbers);
        }
        let bytes = block.finish()?;
        // SAFETY: the writer initialized a block of this size. No managed allocation
        // occurred since its values were read.
        let pointer = unsafe { reservation.commit(bytes)? };
        Ok(Some(roots.push::<BindingsKind>(pointer.cast())))
    }

    pub fn alloc_flat_bindings<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        pos: SrcPos,
        attrs: &[RootedAttr<'_, 'h>],
    ) -> Result<BindingsRoot<'r, 'h>> {
        if attrs.len() > crate::bindings::FLAT_MAX {
            return Err(Error::InvalidRange);
        }
        if attrs.is_empty() && pos == SrcPos::NONE {
            if let Some(set) = self.empty_attrs.borrow().as_ref() {
                return Ok(roots.copy(set.root()));
            }
        }
        let pointer = self.alloc_block(FLAT_BINDINGS, pos.source(), attrs)?;
        let set = roots.push::<BindingsKind>(pointer);
        if attrs.is_empty() && pos == SrcPos::NONE {
            *self.empty_attrs.borrow_mut() = Some(self.persist(set));
        }
        Ok(set)
    }
    pub fn alloc_leaf<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        attrs: &[RootedAttr<'_, 'h>],
    ) -> Result<NodeRoot<'r, 'h>> {
        if attrs.is_empty() || attrs.len() > LEAF_MAX {
            return Err(Error::InvalidRange);
        }
        let leaf = self.alloc_block(ATTRS, Source::NONE, attrs)?;
        Ok(roots.push::<NodeKind>(leaf.cast()))
    }

    /// A flat set or leaf. It has to be rooted before the next collection.
    fn alloc_block(
        &mut self,
        kind: usize,
        own: Source,
        attrs: &[RootedAttr<'_, 'h>],
    ) -> Result<NonNull<RawBindings>> {
        validate_attrs(attrs)?;
        let mut sources = SourceList::default();
        let numbers: SmallVec<[u8; crate::bindings::FLAT_MAX]> = attrs
            .iter()
            .map(|attr| sources.number(attr.pos.source_of(attr.name)))
            .collect();
        let bytes = block_bytes(attrs.len(), sources.header(own).entries_after())?;
        let block = self.reserve(kind, bytes)?.cast::<RawBindings>();
        // SAFETY: a fresh allocation of the size that these attributes need. The
        // values are read after the collection that making it may have caused.
        unsafe {
            let out = attrs_start(block);
            for (index, (attr, &number)) in attrs.iter().zip(&numbers).enumerate() {
                let value = CellRef::new(attr.value.raw.read());
                out.add(index).write(RawAttr::new(attr.name, number, value));
            }
            sources.finish(block, attrs.len(), own);
        }
        Ok(block)
    }
    pub fn alloc_inner<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        children: &[NodeRoot<'_, 'h>],
    ) -> Result<NodeRoot<'r, 'h>> {
        if children.is_empty() || children.len() > INNER_MAX {
            return Err(Error::InvalidRange);
        }
        let firsts = |child: &NodeRoot<'_, 'h>| unsafe { first_name(child.raw.read()) };
        if children
            .windows(2)
            .any(|pair| firsts(&pair[0]) >= firsts(&pair[1]))
        {
            return Err(Error::InvalidRange);
        }
        let node = self
            .reserve(NODE, inner_bytes(children.len()))?
            .cast::<RawNode>();
        // Making room may have moved the children.
        let children: SmallVec<[NodeRef; INNER_MAX]> = children
            .iter()
            .map(|child| NodeRef::new(child.raw.read()))
            .collect();
        // SAFETY: a fresh allocation of this size, and rooted children.
        unsafe { write_inner(node, &children) };
        Ok(roots.push::<NodeKind>(node))
    }
    pub fn alloc_tree_bindings<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        pos: SrcPos,
        len: usize,
        node: NodeRoot<'_, 'h>,
    ) -> Result<BindingsRoot<'r, 'h>> {
        if len <= crate::bindings::FLAT_MAX {
            return Err(Error::InvalidRange);
        }
        let len = u32::try_from(len).map_err(|_| Error::AllocationTooLarge)?;
        // SAFETY: TREE_BINDINGS has the unpadded fixed layout of RawTreeBindings.
        let pointer =
            unsafe { self.reserve_fixed::<{ size_of::<RawTreeBindings>() }>(TREE_BINDINGS)? }
                .cast::<RawTreeBindings>();
        unsafe {
            pointer.as_ptr().write(RawTreeBindings {
                header: RawBindings {
                    pos: pos.source(),
                    len,
                },
                root: NodeRef::new(node.raw.read()),
            })
        };
        Ok(roots.push::<BindingsKind>(pointer.cast()))
    }
}
#[cfg(test)]
std::thread_local! {
    static FAIL_SLOW_RESERVATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The next `store` runs out of memory.
    pub(crate) static FAIL_STORE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Fail a slow reservation after its collecting boundary, before allocating.
#[cfg(test)]
fn with_slow_reservation_failure<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            FAIL_SLOW_RESERVATION.set(self.0);
        }
    }
    let _restore = Restore(FAIL_SLOW_RESERVATION.replace(true));
    f()
}

#[cfg(test)]
std::thread_local! {
    static TREE_MERGE_FAILURE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Test only: fail before the nth batch allocation, after all preceding
/// allocations have been initialized. Scope restores the previous injection.
#[cfg(test)]
pub(crate) fn with_tree_merge_failure<R>(after: usize, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TREE_MERGE_FAILURE.set(self.0);
        }
    }
    let _restore = Restore(TREE_MERGE_FAILURE.replace(Some(after)));
    f()
}

#[cfg(test)]
fn tree_merge_allocation_checkpoint() -> Result<()> {
    match TREE_MERGE_FAILURE.get() {
        Some(0) => Err(Error::OutOfMemory),
        Some(remaining) => {
            TREE_MERGE_FAILURE.set(Some(remaining - 1));
            Ok(())
        }
        None => Ok(()),
    }
}

#[cfg(test)]
std::thread_local! {
    static CONCAT_FAILURE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}
#[cfg(test)]
fn with_concat_failure<R>(after: usize, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CONCAT_FAILURE.set(self.0);
        }
    }
    let _restore = Restore(CONCAT_FAILURE.replace(Some(after)));
    f()
}
#[cfg(test)]
fn concat_allocation_checkpoint() -> Result<()> {
    match CONCAT_FAILURE.get() {
        Some(0) => Err(Error::OutOfMemory),
        Some(remaining) => {
            CONCAT_FAILURE.set(Some(remaining - 1));
            Ok(())
        }
        None => Ok(()),
    }
}

#[cfg(test)]
std::thread_local! {
    static FLAT_THUNK_FAILURE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}
#[cfg(test)]
fn with_flat_thunk_failure<R>(after: usize, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FLAT_THUNK_FAILURE.set(self.0);
        }
    }
    let _restore = Restore(FLAT_THUNK_FAILURE.replace(Some(after)));
    f()
}
#[cfg(test)]
fn flat_thunk_allocation_checkpoint() -> Result<()> {
    match FLAT_THUNK_FAILURE.get() {
        Some(0) => Err(Error::OutOfMemory),
        Some(remaining) => {
            FLAT_THUNK_FAILURE.set(Some(remaining - 1));
            Ok(())
        }
        None => Ok(()),
    }
}

#[cfg(test)]
std::thread_local! {
    static MAP_ATTRS_FAILURE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Test only: fail before the nth batch allocation, after all preceding
/// allocations have been initialized. Scope restores the previous injection.
#[cfg(test)]
pub(crate) fn with_map_attrs_failure<R>(after: usize, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            MAP_ATTRS_FAILURE.set(self.0);
        }
    }
    let _restore = Restore(MAP_ATTRS_FAILURE.replace(Some(after)));
    f()
}

#[cfg(test)]
fn map_attrs_allocation_checkpoint() -> Result<()> {
    match MAP_ATTRS_FAILURE.get() {
        Some(0) => Err(Error::OutOfMemory),
        Some(remaining) => {
            MAP_ATTRS_FAILURE.set(Some(remaining - 1));
            Ok(())
        }
        None => Ok(()),
    }
}

fn validate_attrs(attrs: &[RootedAttr<'_, '_>]) -> Result<()> {
    if attrs.windows(2).any(|pair| pair[0].name >= pair[1].name) {
        Err(Error::InvalidRange)
    } else {
        Ok(())
    }
}

/// `len` things in as few groups of at most `most` as possible, of almost the same
/// size. A set's tree has the same shape however it was made.
pub(crate) fn even_chunks(len: usize, most: usize) -> impl Iterator<Item = Range<usize>> {
    let chunks = len.div_ceil(most).max(1);
    let base = len / chunks;
    let extra = len % chunks;
    let mut start = 0;
    (0..chunks).map(move |index| {
        let size = base + usize::from(index < extra);
        let range = start..start + size;
        start += size;
        range
    })
}

/// Builds the inner nodes above `nodes`, which are in order, and returns the root.
/// `parents` is scratch space.
///
/// # Safety
/// The nodes are initialized. `allocate` returns room for an inner node of the
/// given size and does not collect.
unsafe fn link_levels(
    nodes: &mut Vec<NodeRef>,
    parents: &mut Vec<NodeRef>,
    mut allocate: impl FnMut(usize) -> Result<NonNull<u8>>,
) -> Result<NodeRef> {
    while nodes.len() > 1 {
        parents.clear();
        for range in even_chunks(nodes.len(), INNER_MAX) {
            let children = &nodes[range];
            let node = allocate(inner_bytes(children.len()))?.cast::<RawNode>();
            // SAFETY: room for these children, as the caller promises.
            unsafe { write_inner(node, children) };
            parents.push(NodeRef::new(node));
        }
        std::mem::swap(nodes, parents);
    }
    Ok(nodes[0])
}

#[derive(Clone, Copy)]
pub(crate) struct AttrView<'v, 'h> {
    pub name: Symbol,
    pub pos: SrcPos,
    pub value: CellView<'v, 'h>,
}
impl<'h> AttrView<'_, 'h> {
    /// Callers that leave the position alone do not pay for it: the optimizer drops
    /// the reads for it.
    #[inline(always)]
    fn new(attr: &RawAttr, sources: Sources<'_>) -> Self {
        let name = attr.name();
        Self {
            name,
            pos: SrcPos::new(sources.of(attr), name),
            value: CellView::new(attr.value.get()),
        }
    }

    pub fn root<'r>(self, roots: &Roots<'r, 'h>) -> RootedAttr<'r, 'h> {
        RootedAttr {
            name: self.name,
            pos: self.pos,
            value: self.value.root(roots),
        }
    }
}
/// Whole-leaf identity cache used only by merging. Other batch operations keep
/// the smaller cursor, and no cached pointer survives the input view's borrow.
struct MergeLeafCursor<'v> {
    inner: BindingsLeafCursor<'v>,
    current_whole: Option<NodeRef>,
    /// For the current leaf, in the leaf that is being written.
    numbers: Renumbering,
}
impl<'v> MergeLeafCursor<'v> {
    fn new(view: BindingsView<'v, '_>) -> Self {
        let inner = BindingsLeafCursor::new(view);
        let current_whole = inner.whole_leaf_node();
        Self {
            inner,
            current_whole,
            numbers: Renumbering::new(),
        }
    }

    #[inline]
    fn consume(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let previous_len = self.inner.leaf.len();
        self.inner.consume(count);
        self.current_whole = if count == previous_len {
            self.numbers.reset();
            self.inner.whole_leaf_node()
        } else {
            None
        };
    }

    /// Moves up to `count` attributes of the current leaf, as many as fit.
    fn copy(&mut self, count: usize, to: &mut BlockWriter) {
        let mut taken = 0;
        for attr in &self.inner.leaf[..count] {
            if to.is_full() {
                break;
            }
            to.push(attr, self.inner.sources, &mut self.numbers);
            taken += 1;
        }
        self.consume(taken);
    }
}

/// Private cursor for batch operations over complete leaf slices. Unlike the
/// public iterator it has no cached attribute/Option state or per-item counter.
/// Its references are bounded by the input view; batching creates views only
/// after preflight and never collects while cursors exist.
struct BindingsLeafCursor<'v> {
    /// The children of the nodes above the current leaf, and which is next.
    stack: SmallVec<[(&'v [NodeRef], usize); 8]>,
    leaf: &'v [RawAttr],
    sources: Sources<'v>,
}
impl<'v> BindingsLeafCursor<'v> {
    /// Only complete tree leaves can be reused. An interior slice would retain
    /// every cell in its allocation owner, including discarded attributes.
    fn whole_leaf_node(&self) -> Option<NodeRef> {
        let &(children, next) = self.stack.last()?;
        let node = children[next - 1];
        let NodeView::Leaf(Attributes { attrs, .. }) = (unsafe { view_node(node.get()) }) else {
            unreachable!("innermost parent selects the current leaf")
        };
        std::ptr::eq(attrs, self.leaf).then_some(node)
    }

    // Resume using only immutable symbol metadata across collections. Rebuild
    // the borrowed traversal path after each safepoint, never retain raw views.
    fn after(view: BindingsView<'v, '_>, after: Option<Symbol>) -> Self {
        let Some(after) = after else {
            return Self::new(view);
        };
        let mut cursor = Self::empty();
        match view.root_node() {
            None => cursor.enter(view.block()),
            Some(mut node) => loop {
                match unsafe { view_node(node.get()) } {
                    NodeView::Leaf(leaf) => {
                        cursor.enter(leaf);
                        break;
                    }
                    NodeView::Inner { children, firsts } => {
                        let index = firsts.partition_point(|first| *first <= after).max(1) - 1;
                        cursor.stack.push((children, index + 1));
                        node = children[index];
                    }
                }
            },
        }
        let consumed = cursor.leaf.partition_point(|attr| attr.name() <= after);
        cursor.consume(consumed);
        cursor
    }

    fn new(view: BindingsView<'v, '_>) -> Self {
        let mut cursor = Self::empty();
        match view.root_node() {
            None => cursor.enter(view.block()),
            Some(root) => cursor.descend(root),
        }
        cursor
    }

    fn empty() -> Self {
        let Attributes { attrs, sources } = Attributes::EMPTY;
        Self {
            stack: SmallVec::new(),
            leaf: attrs,
            sources,
        }
    }

    fn enter(&mut self, leaf: Attributes<'v>) {
        self.leaf = leaf.attrs;
        self.sources = leaf.sources;
    }

    fn descend(&mut self, mut node: NodeRef) {
        loop {
            // SAFETY: the view keeps the whole tree alive and in its place.
            match unsafe { view_node(node.get()) } {
                NodeView::Leaf(leaf) => return self.enter(leaf),
                NodeView::Inner { children, .. } => {
                    // Any unusually deep stack spill uses only the ordinary
                    // allocator, never a managed allocation, GC or callback.
                    self.stack.push((children, 1));
                    node = children[0];
                }
            }
        }
    }

    #[inline]
    fn consume(&mut self, count: usize) {
        self.leaf = &self.leaf[count..];
        if self.leaf.is_empty() {
            self.advance();
        }
    }

    #[inline(never)]
    fn advance(&mut self) {
        while let Some((children, next)) = self.stack.last_mut() {
            if let Some(&child) = children.get(*next) {
                *next += 1;
                self.descend(child);
                return;
            }
            self.stack.pop();
        }
    }
}

pub(crate) struct BindingsIter<'v, 'h> {
    // These references are bounded by the immutable Heap borrow of the view;
    // allocation and collection require &mut Heap and cannot overlap iteration.
    // The children of the nodes above the current leaf, and which is next.
    stack: SmallVec<[(&'v [NodeRef], usize); 8]>,
    leaf: std::slice::Iter<'v, RawAttr>,
    sources: Sources<'v>,
    remaining: usize,
    borrow: PhantomData<&'v Heap<'h>>,
}
impl<'v, 'h> BindingsIter<'v, 'h> {
    fn enter(&mut self, leaf: Attributes<'v>) {
        self.leaf = leaf.attrs.iter();
        self.sources = leaf.sources;
    }

    fn descend(&mut self, mut node: NodeRef) {
        loop {
            // SAFETY: node and all of its descendants belong to the immutably
            // borrowed heap and remain alive and stationary.
            match unsafe { view_node(node.get()) } {
                NodeView::Leaf(leaf) => return self.enter(leaf),
                NodeView::Inner { children, .. } => {
                    self.stack.push((children, 1));
                    // Inner construction rejects an empty child slice.
                    node = children[0];
                }
            }
        }
    }

    // Keep traversal out of the per-attribute fast path. Leaves contain up to
    // LEAF_MAX attributes, so this is called only at boundaries and on exhaustion.
    #[inline(never)]
    fn advance(&mut self) -> Option<&'v RawAttr> {
        while let Some((children, next)) = self.stack.last_mut() {
            if let Some(&child) = children.get(*next) {
                *next += 1;
                self.descend(child);
                // Leaf construction rejects empty attribute slices.
                return self.leaf.next();
            }
            self.stack.pop();
        }
        None
    }
}
impl<'v, 'h> Iterator for BindingsIter<'v, 'h> {
    type Item = AttrView<'v, 'h>;
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let attr = match self.leaf.next() {
            Some(attr) => attr,
            None => self.advance()?,
        };
        self.remaining -= 1;
        Some(AttrView::new(attr, self.sources))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}
impl ExactSizeIterator for BindingsIter<'_, '_> {}
impl std::iter::FusedIterator for BindingsIter<'_, '_> {}
impl<'v, 'h> BindingsView<'v, 'h> {
    /// Root a bounded ordered batch for comparisons that may collect between
    /// elements. The continuation contains names only; no heap view escapes.
    pub fn comparison_batch<'r>(
        self,
        other: Self,
        roots: &Roots<'r, 'h>,
        after: Option<(Symbol, Symbol)>,
    ) -> SmallVec<[(Symbol, Symbol, CellRoot<'r, 'h>, CellRoot<'r, 'h>); 32]> {
        let mut left = BindingsLeafCursor::after(self, after.map(|pair| pair.0));
        let mut right = BindingsLeafCursor::after(other, after.map(|pair| pair.1));
        let mut pairs = SmallVec::new();
        while pairs.len() < 32 {
            let (Some(a), Some(b)) = (left.leaf.first(), right.leaf.first()) else {
                break;
            };
            pairs.push((
                a.name(),
                b.name(),
                roots.push::<CellKind>(a.value.get()),
                roots.push::<CellKind>(b.value.get()),
            ));
            left.consume(1);
            right.consume(1);
        }
        pairs
    }

    pub fn len(self) -> usize {
        unsafe { self.pointer.as_ref().len as usize }
    }
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
    pub fn pos(self) -> SrcPos {
        let source = match self.root_node() {
            Some(_) => unsafe { self.pointer.as_ref().pos },
            None => self.block().own_pos(),
        };
        SrcPos::new(source, Symbol(0))
    }
    pub fn root<'r>(self, roots: &Roots<'r, 'h>) -> BindingsRoot<'r, 'h> {
        roots.push::<BindingsKind>(self.pointer)
    }
    /// The attributes of a flat set.
    #[inline(always)]
    fn block(self) -> Attributes<'v> {
        debug_assert!(self.len() <= crate::bindings::FLAT_MAX);
        // SAFETY: a flat set is a block, and the view carries the immutable borrow
        // of the heap that keeps it in its place.
        unsafe { Attributes::new(self.pointer) }
    }
    /// The root of the tree, if the set is not flat.
    #[inline(always)]
    fn root_node(self) -> Option<NodeRef> {
        // SAFETY: a larger set than a flat one starts with a RawTreeBindings.
        (self.len() > crate::bindings::FLAT_MAX)
            .then(|| unsafe { self.pointer.cast::<RawTreeBindings>().as_ref().root })
    }
    pub fn iter(self) -> BindingsIter<'v, 'h> {
        let Attributes { attrs, sources } = Attributes::EMPTY;
        let mut iter = BindingsIter {
            stack: SmallVec::new(),
            leaf: attrs.iter(),
            sources,
            remaining: self.len(),
            borrow: PhantomData,
        };
        match self.root_node() {
            None => iter.enter(self.block()),
            Some(root) => iter.descend(root),
        }
        iter
    }
    /// Keep field projection at the call site: existence checks need no field
    /// loads, and value-only lookups need not copy the name and source position.
    #[inline]
    pub fn get(self, name: Symbol) -> Option<AttrView<'v, 'h>> {
        let (attr, block) = self.lookup_attr(name)?;
        // SAFETY: the block that the lookup has just read.
        let sources = unsafe { Attributes::new(block) }.sources;
        Some(AttrView::new(attr, sources))
    }

    // Return two pointers from the shared search routine, to the attribute and to
    // the block it is in, rather than writing a complete AttrView into a
    // caller-provided return buffer.
    fn lookup_attr(self, name: Symbol) -> Option<(&'v RawAttr, NonNull<RawBindings>)> {
        let Some(mut node) = self.root_node() else {
            return Some((find(self.block().attrs, name)?, self.pointer));
        };
        loop {
            // SAFETY: this tree and every child remain stationary for 'v.
            match unsafe { view_node(node.get()) } {
                NodeView::Leaf(Attributes { attrs, .. }) => {
                    return Some((find(attrs, name)?, node.get().cast()));
                }
                NodeView::Inner { children, firsts } => {
                    // These fixed, low symbol IDs need at most four
                    // comparisons, even in a very wide tree node.
                    let index = if name <= crate::symbol::sym::TYPE {
                        firsts
                            .iter()
                            .take_while(|first| **first <= name)
                            .count()
                            .checked_sub(1)?
                    } else {
                        firsts
                            .partition_point(|first| *first <= name)
                            .checked_sub(1)?
                    };
                    node = children[index];
                }
            }
        }
    }
}

#[cfg(all(test, not(brix_parallel)))]
#[path = "managed_heap_tests.rs"]
mod tests;

#[cfg(test)]
mod attributes_tests;
#[cfg(test)]
mod boxes_tests;
#[cfg(test)]
mod contexts_tests;
#[cfg(test)]
mod edges_tests;
#[cfg(test)]
mod environment_slots_tests;
#[cfg(test)]
mod strings_tests;

#[cfg(feature = "work-counters")]
mod equality_profile;

mod attribute_cache;
pub(crate) mod attributes;
mod derivation_cache;
// No unsafe: identity turns addresses into integers without dereferencing.
#[deny(unsafe_code)]
mod identity;
