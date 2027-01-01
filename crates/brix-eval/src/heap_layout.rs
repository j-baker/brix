//! Movable evaluator storage and its exact tracing descriptors.
//!
//! These types contain no references into the managed heap. Access is through
//! the rooted evaluator interface; collection only reads and rewrites raw
//! pointer fields. Permanent code/primop pointers and owned error `Rc`s are
//! independent of the moving heap.

#![allow(unsafe_code)]
#![allow(dead_code)] // The managed evaluator interface is integrated separately.

use std::alloc::{Layout, LayoutError};
#[cfg(brix_parallel)]
use std::cell::UnsafeCell;
#[cfg(brix_parallel)]
use std::mem::MaybeUninit;
use std::mem::{align_of, size_of};
use std::ptr::{addr_of_mut, from_mut, NonNull};

use brix_gc::raw::{Descriptor, Tracer};
use brix_store::AccessorId;

#[cfg(brix_parallel)]
use crate::parallel::{
    publication::{Publication, State},
    WorkerId,
};
use crate::symbol::Symbol;
use crate::value::{GlobalNode, SrcPos};

pub(crate) type CellPtr = NonNull<RawCell>;

/// A possibly interior slice. Empty slices have an aligned dangling pointer,
/// never an allocation's one-past-end address, and are not traced.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct RawSlice<T> {
    pub ptr: NonNull<T>,
    pub len: usize,
}

impl<T> Copy for RawSlice<T> {}
impl<T> Clone for RawSlice<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> RawSlice<T> {
    pub const fn empty() -> Self {
        Self {
            ptr: NonNull::dangling(),
            len: 0,
        }
    }

    pub const fn new(ptr: NonNull<T>, len: usize) -> Self {
        if len == 0 {
            Self::empty()
        } else {
            Self { ptr, len }
        }
    }
}

/// The parallel build needs a defined layout, because its [`RawCell`] stores a
/// value as separate words: the tag is byte 0, a boolean is byte 1, a node is
/// bytes 4 to 8, and every other payload is the word at 8. `node` is declared
/// before `env` to take that place; the other order would need 24 bytes.
#[cfg_attr(brix_parallel, repr(u8))]
#[derive(Clone, Copy, Debug)]
pub(crate) enum RawValue {
    Int(i64),
    Float(f64),
    Bool(bool),
    Null,
    String(NonNull<RawStr>),
    Path(NonNull<RawPath>),
    Attrs(NonNull<RawBindings>),
    List(NonNull<RawList>),
    Lambda {
        node: GlobalNode,
        env: NonNull<RawEnv>,
    },
    /// Permanent, evaluator-owned primop metadata. Never traced.
    PrimOp(usize),
    PrimOpApp(NonNull<RawApp>),
    Thunk {
        node: GlobalNode,
        env: NonNull<RawEnv>,
    },
    App(NonNull<RawApp>),
    Blackhole,
    Failed(NonNull<RawError>),
}

#[repr(C)]
#[cfg(not(brix_parallel))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawCell {
    pub value: RawValue,
}

#[cfg(not(brix_parallel))]
impl RawCell {
    pub const fn new(value: RawValue) -> Self {
        Self { value }
    }
    #[inline]
    pub fn load(&self) -> RawValue {
        self.value
    }
    #[inline]
    pub fn load_for_whnf(&self) -> RawValue {
        self.value
    }
}

/// A [`RawValue`] split into the words a parallel cell stores. The parts a
/// variant does not use are its padding, hence uninitialized.
#[cfg(brix_parallel)]
#[repr(C)]
#[derive(Clone, Copy)]
struct ValueWords {
    head: MaybeUninit<u32>,
    node: MaybeUninit<u32>,
    payload: MaybeUninit<u64>,
}

#[cfg(brix_parallel)]
impl ValueWords {
    /// The words of `value` and its head as an integer: the tag in the low
    /// byte and, above it, a boolean's bit. Padding never reaches the integer.
    #[inline(always)]
    const fn split(value: RawValue) -> (u32, Self) {
        // SAFETY: a repr(u8) enum starts with its initialized tag byte.
        let tag = unsafe { (&raw const value).cast::<u8>().read() };
        let boolean = match value {
            RawValue::Bool(boolean) => boolean as u32,
            _ => 0,
        };
        // SAFETY: both types have the same size (the transmute checks it), and
        // every byte pattern, initialized or not, is a valid ValueWords.
        let words = unsafe { std::mem::transmute::<RawValue, ValueWords>(value) };
        ((tag as u32) | (boolean << 8), words)
    }

    /// # Safety
    /// `head`, `node` and `payload` must come from one call of `split`, whose
    /// managed pointer may have been relocated since.
    #[inline(always)]
    unsafe fn join(head: u32, node: MaybeUninit<u32>, payload: MaybeUninit<u64>) -> RawValue {
        let words = Self {
            head: MaybeUninit::new(head),
            node,
            payload,
        };
        // SAFETY: the caller's words are a RawValue's own bytes, except for
        // padding, which is now initialized.
        unsafe { std::mem::transmute::<ValueWords, RawValue>(words) }
    }
}

/// A value and its publication state in 16 bytes. The first word holds the
/// value's head and, in the bits the head leaves free, the state. Mutators
/// access it only atomically, except to initialize a cell nobody else can
/// see: while the cell is running, waiters change it. The owner of a running
/// cell may write the other two words, and everyone else may read them after
/// acquiring a state that allows it.
///
/// The tag byte and the payload word are where a [`RawValue`] has them, so one
/// tracer serves cells and rooted value snapshots.
#[cfg(brix_parallel)]
#[repr(C)]
pub(crate) struct RawCell {
    pub publication: Publication,
    node: UnsafeCell<MaybeUninit<u32>>,
    payload: UnsafeCell<MaybeUninit<u64>>,
}

#[cfg(brix_parallel)]
impl RawCell {
    #[inline]
    pub const fn new(value: RawValue) -> Self {
        let (head, words) = ValueWords::split(value);
        Self {
            publication: match value {
                RawValue::Thunk { .. } | RawValue::App(_) => Publication::suspended(head),
                _ => Publication::ready(head),
            },
            node: UnsafeCell::new(words.node),
            payload: UnsafeCell::new(words.payload),
        }
    }

    /// # Safety
    /// `head` must come from this cell's publication word, in a state which
    /// keeps every other thread from writing the cell until this returns:
    /// published, under inspection by this thread, or owned by it.
    #[inline(always)]
    unsafe fn value(&self, head: u32) -> RawValue {
        // SAFETY: the caller excludes writers, and acquiring the state made
        // the node and payload written with this head visible.
        unsafe { ValueWords::join(head, self.node.get().read(), self.payload.get().read()) }
    }

    /// The whole value in one read. Assembling it from the cell's words would
    /// have callers, which copy values whole, wait for several smaller stores.
    ///
    /// # Safety
    /// The cell must have been observed as published.
    #[inline(always)]
    unsafe fn published_value(&self) -> RawValue {
        // SAFETY: a published cell is immutable, so this does not race with
        // the atomic word. Its bytes are those of a RawValue except for the
        // state, which is in bytes 2 and 3: padding in every variant.
        unsafe { std::ptr::from_ref(self).cast::<RawValue>().read() }
    }

    /// A running cell is observed as a blackhole without reading its changing
    /// payload. Only the force owner may read the original suspension.
    #[inline(always)]
    pub fn load(&self) -> RawValue {
        match self.publication.published() {
            // SAFETY: just observed as published.
            Some(_) => unsafe { self.published_value() },
            None => self.load_unpublished(),
        }
    }

    #[cold]
    #[inline(never)]
    fn load_unpublished(&self) -> RawValue {
        loop {
            // SAFETY: an inspected suspension cannot be claimed meanwhile.
            let inspected = self.publication.inspect(|head| unsafe { self.value(head) });
            match inspected {
                Ok(value) => return value,
                Err(State::Running(_)) => return RawValue::Blackhole,
                // Published since the caller looked.
                Err(State::Ready) => {
                    if self.publication.published().is_some() {
                        // SAFETY: just observed as published.
                        return unsafe { self.published_value() };
                    }
                }
                Err(State::Suspended) => unreachable!("a suspension is inspected"),
            }
        }
    }

    /// Like `load`, but any unpublished cell reads as a blackhole: the caller
    /// only distinguishes values in WHNF from everything else.
    #[inline(always)]
    pub fn load_for_whnf(&self) -> RawValue {
        match self.publication.published() {
            // SAFETY: just observed as published.
            Some(_) => unsafe { self.published_value() },
            None => RawValue::Blackhole,
        }
    }

    /// The suspension which the calling worker `owner` has claimed.
    #[inline]
    pub fn load_owned(&self, owner: WorkerId) -> RawValue {
        let head = self.publication.owned(owner);
        // SAFETY: only the owner, which is the caller, writes a running cell.
        unsafe { self.value(head) }
    }

    /// Replace the running cell's suspension with `value` and give up its
    /// ownership: a suspension can be claimed again, and anything else is the
    /// cell's final value. Returns whether to notify the wait registry.
    ///
    /// # Safety
    /// The calling worker must be `owner`. Roots and the write barrier are the
    /// caller's responsibility.
    #[inline]
    pub unsafe fn publish_owned(&self, owner: WorkerId, value: RawValue) -> bool {
        // Checks the ownership before anything is written.
        self.publication.owned(owner);
        let (head, words) = ValueWords::split(value);
        // SAFETY: nobody else reads or writes these words of a running cell.
        // The first word is left to the release below, which publishes the new
        // head and state together and keeps a concurrent waiter's mark.
        unsafe {
            self.node.get().write(words.node);
            self.payload.get().write(words.payload);
        }
        if matches!(value, RawValue::Thunk { .. } | RawValue::App(_)) {
            self.publication.abandon(owner, head)
        } else {
            self.publication.finish(owner, head)
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawStr {
    pub bytes: RawSlice<u8>,
    pub context: RawSlice<RawContext>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum RawContext {
    LazyHash {
        offset: u32,
        tree: u32,
    },
    LazyPath(u32),
    Opaque(RawSlice<u8>),
    DrvDeep(RawSlice<u8>),
    Built {
        drv: RawSlice<u8>,
        output: RawSlice<u8>,
    },
    Path(RawSlice<u8>),
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawPath {
    pub accessor: AccessorId,
    pub path: RawSlice<u8>,
    pub literal: Option<GlobalNode>,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawList {
    pub elems: RawSlice<CellPtr>,
}

/// Both suspended applications and partial primop applications.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawApp {
    pub fun: CellPtr,
    pub arg: CellPtr,
}

/// A frame's `len` cell pointers follow this header in the same allocation.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawEnv {
    pub up: Option<NonNull<RawEnv>>,
    pub len: u32,
}

/// Fixed allocation layout for the common single-argument lambda frame.
/// Its prefix is exactly RawEnv, so the ordinary environment views and tracer
/// also work for this descriptor without a second runtime representation.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawEnvOne {
    pub header: RawEnv,
    pub value: CellPtr,
}

pub(crate) const ENV_SLOTS_OFFSET: usize = size_of::<RawEnv>();

impl RawEnv {
    pub fn layout(len: usize) -> Result<Layout, LayoutError> {
        let (layout, _) = Layout::new::<Self>().extend(Layout::array::<CellPtr>(len)?)?;
        Ok(layout.pad_to_align())
    }
}

/// Shared header. Flat bindings have inline attributes; a tree has a root.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawBindings {
    pub pos: SrcPos,
    pub len: u32,
}

pub(crate) const FLAT_ATTRS_OFFSET: usize =
    size_of::<RawBindings>().next_multiple_of(align_of::<RawAttr>());

impl RawBindings {
    pub fn flat_layout(len: usize) -> Result<Layout, LayoutError> {
        let (layout, _) = Layout::new::<Self>().extend(Layout::array::<RawAttr>(len)?)?;
        Ok(layout.pad_to_align())
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawTreeBindings {
    pub header: RawBindings,
    pub root: NonNull<RawNode>,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawAttr {
    pub name: Symbol,
    pub pos: SrcPos,
    pub value: CellPtr,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum RawNode {
    Leaf(RawSlice<RawAttr>),
    Inner {
        children: RawSlice<NonNull<RawNode>>,
        firsts: RawSlice<Symbol>,
    },
}

/// `crate::Error` is `Rc<EvalError>`: moving this wrapper transfers its one
/// strong reference; only an unreachable/final wrapper runs its destructor.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct RawError {
    pub error: crate::Error,
}

// `ValueWords::split` puts the tag in the low bits of a cell's first word, and
// the collector reads it as the cell's first byte.
#[cfg(all(brix_parallel, not(target_endian = "little")))]
compile_error!("the parallel evaluator's cell layout needs a little-endian target");

const _: () = {
    assert!(size_of::<RawValue>() == 16);
    assert!(size_of::<RawCell>() == 16);
    #[cfg(brix_parallel)]
    {
        assert!(align_of::<RawCell>() == align_of::<RawValue>());
        assert!(std::mem::offset_of!(RawCell, publication) == 0);
        assert!(std::mem::offset_of!(RawCell, node) == std::mem::offset_of!(ValueWords, node));
        assert!(
            std::mem::offset_of!(RawCell, payload) == std::mem::offset_of!(ValueWords, payload)
        );
        // The only word that can hold a managed pointer is the payload.
        assert!(size_of::<usize>() == size_of::<u64>());
    }
    assert!(size_of::<RawAttr>() == 8 + size_of::<usize>());
    assert!(size_of::<RawTreeBindings>() == 8 + size_of::<usize>());
    assert!(size_of::<Option<NonNull<RawEnv>>>() == size_of::<usize>());
    assert!(ENV_SLOTS_OFFSET % align_of::<CellPtr>() == 0);
    assert!(std::mem::offset_of!(RawEnvOne, header) == 0);
    assert!(std::mem::offset_of!(RawEnvOne, value) == ENV_SLOTS_OFFSET);
    assert!(size_of::<RawEnvOne>() == ENV_SLOTS_OFFSET + size_of::<CellPtr>());
    assert!(align_of::<RawEnvOne>() == align_of::<RawEnv>());
    assert!(FLAT_ATTRS_OFFSET == 8);
    assert!(size_of::<RawError>() == size_of::<usize>());
};

// Layouts traced through another kind's descriptor, destructured here with no
// `..` so adding a field fails to compile until the shared tracer is extended.
// trace_env walks RawEnvOne through its RawEnv prefix plus the slot array;
// trace_cell finds a RawValue's tag and pointer in either RawCell variant.
const _: () = {
    #[allow(unused)]
    fn env_one(
        RawEnvOne {
            header: _,
            value: _,
        }: &RawEnvOne,
    ) {
    }
    #[cfg(not(brix_parallel))]
    #[allow(unused)]
    fn cell(RawCell { value: _ }: &RawCell) {}
    #[cfg(brix_parallel)]
    #[allow(unused)]
    fn cell(
        RawCell {
            publication: _,
            node: _,
            payload: _,
        }: &RawCell,
    ) {
    }
};

pub(crate) const CELL: usize = 0;
pub(crate) const STRING: usize = 1;
pub(crate) const PATH: usize = 2;
pub(crate) const LIST: usize = 3;
pub(crate) const APP: usize = 4;
pub(crate) const ENV: usize = 5;
pub(crate) const FLAT_BINDINGS: usize = 6;
pub(crate) const TREE_BINDINGS: usize = 7;
pub(crate) const NODE: usize = 8;
pub(crate) const ERROR: usize = 9;
pub(crate) const BYTES: usize = 10;
pub(crate) const CONTEXTS: usize = 11;
pub(crate) const ATTRS: usize = 12;
pub(crate) const CELLS: usize = 13;
pub(crate) const NODES: usize = 14;
pub(crate) const SYMBOLS: usize = 15;
pub(crate) const ENV_ONE: usize = 16;

const fn fixed<T>(
    name: &'static str,
    trace: unsafe fn(NonNull<u8>, usize, &mut Tracer<'_>),
) -> Descriptor {
    Descriptor {
        name,
        fixed_size: Some(size_of::<T>()),
        alignment: align_of::<T>(),
        trace,
        drop: None,
    }
}

const fn variable<T>(
    name: &'static str,
    trace: unsafe fn(NonNull<u8>, usize, &mut Tracer<'_>),
) -> Descriptor {
    Descriptor {
        name,
        fixed_size: None,
        alignment: align_of::<T>(),
        trace,
        drop: None,
    }
}

pub(crate) static DESCRIPTORS: [Descriptor; 17] = [
    fixed::<RawCell>("cell", trace_cell),
    fixed::<RawStr>("string", trace_string),
    fixed::<RawPath>("path", trace_path),
    fixed::<RawList>("list", trace_list),
    fixed::<RawApp>("application", trace_app),
    variable::<RawEnv>("environment", trace_env),
    // Inline attributes require their alignment even though the header has 4.
    variable::<RawAttr>("flat bindings", trace_flat_bindings),
    fixed::<RawTreeBindings>("tree bindings", trace_tree_bindings),
    fixed::<RawNode>("bindings node", trace_node),
    Descriptor {
        drop: Some(drop_error),
        ..fixed::<RawError>("error", trace_none)
    },
    variable::<u8>("bytes", trace_none),
    variable::<RawContext>("contexts", trace_contexts),
    variable::<RawAttr>("attributes", trace_attrs),
    variable::<CellPtr>("cell edges", trace_cell_edges),
    variable::<NonNull<RawNode>>("node edges", trace_node_edges),
    variable::<Symbol>("symbols", trace_none),
    fixed::<RawEnvOne>("single-slot environment", trace_env),
];

// All trace callbacks receive initialized payloads of their declared kind.
// Reads copy pointer/scalar values into locals; only raw writes modify the
// payload. No reference into an allocation survives a relocation call.
//
// Drift defense: every field of a traced layout is visited through TraceField,
// struct tracers destructure their layout with no `..`, and enum tracers have
// no wildcard arm. Adding a field or variant therefore fails to compile until
// its tracing behavior is chosen explicitly.

/// Exact tracing for one field of a managed object. Every field type that can
/// appear in a traced layout chooses its behavior here once; `trace_fields!`
/// fails to compile when a struct gains a field, forcing that choice. The
/// root registry's slice descriptors delegate here too, so slice
/// canonicalization has a single implementation.
pub(super) trait TraceField {
    unsafe fn trace_field(slot: *mut Self, tracer: &mut Tracer<'_>);
}

/// Edges pointing at the start of their target's allocation, relocated through
/// the generic owner lookup. `CellPtr` and `NonNull<RawApp>` are excluded:
/// they use the cheaper fixed-kind relocation below.
macro_rules! trace_owner_pointer {
    ($($ty:ty),+ $(,)?) => {$(
        impl TraceField for NonNull<$ty> {
            #[inline(always)]
            unsafe fn trace_field(slot: *mut Self, tracer: &mut Tracer<'_>) {
                // SAFETY: the descriptor identifies this initialized managed
                // pointer field; relocation preserves the target's identity.
                unsafe { slot.write(tracer.relocate(slot.read().cast()).cast()) };
            }
        }
    )+};
}

trace_owner_pointer!(
    RawStr,
    RawPath,
    RawBindings,
    RawList,
    RawEnv,
    RawError,
    RawNode
);

impl TraceField for CellPtr {
    #[inline(always)]
    unsafe fn trace_field(slot: *mut Self, tracer: &mut Tracer<'_>) {
        // SAFETY: these fields always point to the start of a CELL allocation.
        unsafe { slot.write(tracer.relocate_fixed::<RawCell, CELL>(slot.read())) };
    }
}

impl TraceField for NonNull<RawApp> {
    #[inline(always)]
    unsafe fn trace_field(slot: *mut Self, tracer: &mut Tracer<'_>) {
        // SAFETY: application edges point to the exact start of an APP
        // allocation, for ordinary and partial primop applications alike.
        unsafe { slot.write(tracer.relocate_fixed::<RawApp, APP>(slot.read())) };
    }
}

impl TraceField for Option<NonNull<RawEnv>> {
    #[inline(always)]
    unsafe fn trace_field(slot: *mut Self, tracer: &mut Tracer<'_>) {
        // SAFETY: an initialized optional parent edge; None traces nothing.
        unsafe {
            if let Some(mut parent) = slot.read() {
                trace_in_place(&mut parent, tracer);
                slot.write(Some(parent));
            }
        }
    }
}

impl<T> TraceField for RawSlice<T> {
    #[inline(always)]
    unsafe fn trace_field(slot: *mut Self, tracer: &mut Tracer<'_>) {
        // SAFETY: the descriptor identifies an initialized slice, whose nonempty
        // data pointer is in bounds of a live owner; relocation preserves offset.
        // The destructure and rebuild are exhaustive: a new field needs tracing.
        unsafe {
            let RawSlice { ptr, len } = slot.read();
            let ptr = if len == 0 {
                NonNull::dangling()
            } else {
                tracer.relocate(ptr.cast()).cast()
            };
            slot.write(RawSlice { ptr, len });
        }
    }
}

/// Field types with no managed edges. Each is listed deliberately with the
/// reason; a blanket implementation would silently skip a future
/// pointer-bearing field type.
macro_rules! trace_nothing {
    ($($ty:ty: $why:literal),+ $(,)?) => {$(
        #[doc = $why]
        impl TraceField for $ty {
            #[inline(always)]
            unsafe fn trace_field(_: *mut Self, _: &mut Tracer<'_>) {}
        }
    )+};
}

trace_nothing! {
    Symbol: "interned id into permanent symbol storage",
    SrcPos: "scalar source position",
    AccessorId: "scalar store accessor id",
    GlobalNode: "id of a permanent compiled-code node",
    Option<GlobalNode>: "id of a permanent compiled-code node",
    u32: "plain scalar",
}

impl TraceField for RawBindings {
    #[inline(always)]
    unsafe fn trace_field(slot: *mut Self, tracer: &mut Tracer<'_>) {
        // Exhaustive: a field added to the shared bindings header must be
        // traced here (it is embedded in TREE_BINDINGS and flat bindings).
        #[allow(unused)]
        fn exhaustive(RawBindings { pos: _, len: _ }: &RawBindings) {}
        // SAFETY: the header's initialized fields, visited in place.
        unsafe {
            TraceField::trace_field(addr_of_mut!((*slot).pos), tracer);
            TraceField::trace_field(addr_of_mut!((*slot).len), tracer);
        }
    }
}

impl TraceField for RawAttr {
    #[inline(always)]
    unsafe fn trace_field(slot: *mut Self, tracer: &mut Tracer<'_>) {
        // Exhaustive: a new attribute field must choose its tracing here.
        #[allow(unused)]
        fn exhaustive(
            RawAttr {
                name: _,
                pos: _,
                value: _,
            }: &RawAttr,
        ) {
        }
        // SAFETY: an initialized attribute; each field is visited in place and
        // only the cell edge is rewritten.
        unsafe {
            TraceField::trace_field(addr_of_mut!((*slot).name), tracer);
            TraceField::trace_field(addr_of_mut!((*slot).pos), tracer);
            TraceField::trace_field(addr_of_mut!((*slot).value), tracer);
        }
    }
}

/// Trace one field of an enum payload copied to a local. The borrow pins the
/// element type, so match arms stay free of pointer casts.
#[inline(always)]
unsafe fn trace_in_place<T: TraceField>(slot: &mut T, tracer: &mut Tracer<'_>) {
    // SAFETY: forwarded to the field's tracer; `slot` is an exclusive borrow
    // of a local copy, never a reference into the moving allocation.
    unsafe { T::trace_field(slot, tracer) };
}

/// A descriptor trace function for a fixed-layout struct. The destructure has
/// no `..`, so adding a field fails to compile until it is listed here and has
/// a TraceField implementation.
macro_rules! trace_fields {
    ($fn_name:ident, $ty:ident { $($field:ident),+ $(,)? }) => {
        unsafe fn $fn_name(object: NonNull<u8>, _: usize, tracer: &mut Tracer<'_>) {
            #[allow(unused)]
            fn exhaustive($ty { $($field: _),+ }: &$ty) {}
            let p = object.cast::<$ty>().as_ptr();
            // SAFETY: the descriptor identifies an initialized object of this
            // layout; every field projection is in bounds and visited once.
            unsafe { $(TraceField::trace_field(addr_of_mut!((*p).$field), tracer);)+ }
        }
    };
}

/// Also traces rooted `RawValue` snapshots, which have no publication state.
/// So the first word is never interpreted beyond the tag, and never written:
/// in a parallel cell it holds the state (a running or awaited cell stays so
/// across a collection), and copying a whole RawValue need not preserve it.
/// The edge of a running cell is its original suspension, which its owner
/// keeps rooted anyway.
unsafe fn trace_cell(object: NonNull<u8>, _: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: matching the place reads its tag and, in the active variant
    // only, borrows the pointer field, which becomes a raw slot before any
    // relocation; an Int's bits are not examined even when they resemble an
    // allocated address. Mutators are stopped, so nothing changes the tag.
    // No wildcard arm: a new variant must choose its tracing here.
    unsafe {
        match *object.cast::<RawValue>().as_ptr() {
            RawValue::String(ref mut p) => TraceField::trace_field(from_mut(p), tracer),
            RawValue::Path(ref mut p) => TraceField::trace_field(from_mut(p), tracer),
            RawValue::Attrs(ref mut p) => TraceField::trace_field(from_mut(p), tracer),
            RawValue::List(ref mut p) => TraceField::trace_field(from_mut(p), tracer),
            RawValue::Lambda {
                ref mut env,
                node: _,
            }
            | RawValue::Thunk {
                ref mut env,
                node: _,
            } => TraceField::trace_field(from_mut(env), tracer),
            // Both variants point to the exact start of an APP allocation.
            RawValue::PrimOpApp(ref mut p) | RawValue::App(ref mut p) => {
                TraceField::trace_field(from_mut(p), tracer)
            }
            RawValue::Failed(ref mut p) => TraceField::trace_field(from_mut(p), tracer),
            RawValue::Int(_)
            | RawValue::Float(_)
            | RawValue::Bool(_)
            | RawValue::Null
            | RawValue::PrimOp(_)
            | RawValue::Blackhole => {}
        }
    }
}

trace_fields!(trace_string, RawStr { bytes, context });
trace_fields!(
    trace_path,
    RawPath {
        accessor,
        path,
        literal
    }
);
trace_fields!(trace_list, RawList { elems });
trace_fields!(trace_app, RawApp { fun, arg });
trace_fields!(trace_tree_bindings, RawTreeBindings { header, root });

unsafe fn trace_env(object: NonNull<u8>, _: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: the initialized header is followed by len initialized cell edges.
    // The exhaustive header rebuild means a new RawEnv field must be traced.
    unsafe {
        let p = object.cast::<RawEnv>().as_ptr();
        let RawEnv { mut up, len } = p.read();
        trace_in_place(&mut up, tracer);
        p.write(RawEnv { up, len });
        let edges = object.as_ptr().add(ENV_SLOTS_OFFSET).cast::<CellPtr>();
        for i in 0..len as usize {
            TraceField::trace_field(edges.add(i), tracer);
        }
    }
}

unsafe fn trace_flat_bindings(object: NonNull<u8>, _: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: the header is followed by len initialized RawAttrs; the header's
    // own fields are visited through its exhaustive TraceField.
    unsafe {
        TraceField::trace_field(object.cast::<RawBindings>().as_ptr(), tracer);
        let len = addr_of_mut!((*object.cast::<RawBindings>().as_ptr()).len).read() as usize;
        let attrs = object.as_ptr().add(FLAT_ATTRS_OFFSET).cast::<RawAttr>();
        for i in 0..len {
            TraceField::trace_field(attrs.add(i), tracer);
        }
    }
}

unsafe fn trace_node(object: NonNull<u8>, _: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: copy the discriminated node to a local before relocating slices.
    // No wildcard arm: a new variant must choose its tracing here.
    unsafe {
        let p = object.cast::<RawNode>().as_ptr();
        let mut node = p.read();
        match &mut node {
            RawNode::Leaf(attrs) => trace_in_place(attrs, tracer),
            RawNode::Inner { children, firsts } => {
                trace_in_place(children, tracer);
                trace_in_place(firsts, tracer);
            }
        }
        p.write(node);
    }
}

unsafe fn trace_contexts(object: NonNull<u8>, bytes: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: payload is a whole number of initialized context elements; only
    // active variants contain edges. The local copies have no destructors.
    // No wildcard arm: a new variant must choose its tracing here.
    unsafe {
        for i in 0..bytes / size_of::<RawContext>() {
            let p = object.cast::<RawContext>().as_ptr().add(i);
            let mut context = p.read();
            match &mut context {
                RawContext::Opaque(path) | RawContext::DrvDeep(path) | RawContext::Path(path) => {
                    trace_in_place(path, tracer)
                }
                RawContext::Built { drv, output } => {
                    trace_in_place(drv, tracer);
                    trace_in_place(output, tracer);
                }
                RawContext::LazyHash { offset: _, tree: _ } | RawContext::LazyPath(_) => {}
            }
            p.write(context);
        }
    }
}

unsafe fn trace_attrs(object: NonNull<u8>, bytes: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: every whole RawAttr in the payload is initialized.
    unsafe {
        for i in 0..bytes / size_of::<RawAttr>() {
            TraceField::trace_field(object.cast::<RawAttr>().as_ptr().add(i), tracer);
        }
    }
}

unsafe fn trace_cell_edges(object: NonNull<u8>, bytes: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: every whole cell pointer in the payload is initialized.
    unsafe {
        for i in 0..bytes / size_of::<CellPtr>() {
            TraceField::trace_field(object.cast::<CellPtr>().as_ptr().add(i), tracer);
        }
    }
}

unsafe fn trace_node_edges(object: NonNull<u8>, bytes: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: every whole node pointer in the payload is initialized.
    unsafe {
        for i in 0..bytes / size_of::<NonNull<RawNode>>() {
            TraceField::trace_field(object.cast::<NonNull<RawNode>>().as_ptr().add(i), tracer);
        }
    }
}

fn trace_none(_: NonNull<u8>, _: usize, _: &mut Tracer<'_>) {}

unsafe fn drop_error(object: NonNull<u8>, _: usize) {
    // SAFETY: the collector calls this once for a dead owning wrapper, never
    // for its forwarded source copy. Rc targets are outside the moving heap.
    // An error's source-loader captures can have user-defined destructors.
    // Collection has already changed roots, so such a panic must not unwind
    // back into the mutator with a partially evacuated heap.
    let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        object.cast::<RawError>().as_ptr().drop_in_place();
    }));
    if dropped.is_err() {
        std::process::abort();
    }
}

#[cfg(all(test, not(brix_parallel)))]
mod tests {
    use super::*;
    use std::rc::Rc;

    use crate::error::{ErrorKind, EvalError};
    use brix_gc::raw::RawHeap;

    fn heap() -> RawHeap {
        RawHeap::new(
            brix_gc::Config {
                chunk_bytes: 256,
                ..Default::default()
            },
            &DESCRIPTORS,
        )
        .unwrap()
    }

    // The test builders initialize each allocation completely before the next
    // heap call. They never collect; each caller supplies the matching kind.
    // Constructing every object through exhaustive struct literals is part of
    // the drift defense: a new field breaks these literals as well.
    unsafe fn put<T>(heap: &mut RawHeap, kind: usize, value: T) -> NonNull<T> {
        unsafe {
            let p = heap
                .allocate_slow(kind, size_of::<T>())
                .unwrap()
                .cast::<T>();
            p.as_ptr().write(value);
            p
        }
    }

    unsafe fn array<T: Copy>(heap: &mut RawHeap, kind: usize, values: &[T]) -> RawSlice<T> {
        if values.is_empty() {
            return RawSlice::empty();
        }
        unsafe {
            let p = heap
                .allocate_slow(kind, size_of_val(values))
                .unwrap()
                .cast::<T>();
            std::ptr::copy_nonoverlapping(values.as_ptr(), p.as_ptr(), values.len());
            RawSlice::new(p, values.len())
        }
    }

    unsafe fn cell(heap: &mut RawHeap, value: RawValue) -> CellPtr {
        unsafe { put(heap, CELL, RawCell::new(value)) }
    }

    unsafe fn env(
        heap: &mut RawHeap,
        up: Option<NonNull<RawEnv>>,
        values: &[CellPtr],
    ) -> NonNull<RawEnv> {
        unsafe {
            let p = heap
                .allocate_slow(ENV, RawEnv::layout(values.len()).unwrap().size())
                .unwrap();
            p.cast::<RawEnv>().as_ptr().write(RawEnv {
                up,
                len: values.len() as u32,
            });
            std::ptr::copy_nonoverlapping(
                values.as_ptr(),
                p.as_ptr().add(ENV_SLOTS_OFFSET).cast(),
                values.len(),
            );
            p.cast()
        }
    }

    unsafe fn flat(heap: &mut RawHeap, attrs: &[RawAttr]) -> NonNull<RawBindings> {
        unsafe {
            let p = heap
                .allocate_slow(
                    FLAT_BINDINGS,
                    RawBindings::flat_layout(attrs.len()).unwrap().size(),
                )
                .unwrap();
            p.cast::<RawBindings>().as_ptr().write(RawBindings {
                pos: SrcPos(7),
                len: attrs.len() as u32,
            });
            std::ptr::copy_nonoverlapping(
                attrs.as_ptr(),
                p.as_ptr().add(FLAT_ATTRS_OFFSET).cast(),
                attrs.len(),
            );
            p.cast()
        }
    }

    unsafe fn list(heap: &mut RawHeap, values: &[CellPtr]) -> CellPtr {
        unsafe {
            let elems = array(heap, CELLS, values);
            let list = put(heap, LIST, RawList { elems });
            cell(heap, RawValue::List(list))
        }
    }

    unsafe fn elements(root: CellPtr) -> RawSlice<CellPtr> {
        unsafe {
            let RawValue::List(list) = root.as_ptr().read().value else {
                panic!("expected list")
            };
            list.as_ptr().read().elems
        }
    }

    unsafe fn collect(heap: &mut RawHeap, root: &mut CellPtr) {
        // No payload references survive the call, and root is the only strong
        // root. The graph's descriptors account for every managed child.
        unsafe {
            let mut raw = root.cast::<u8>();
            heap.collect(|tracer| tracer.visit(&mut raw), |_| {})
                .unwrap();
            *root = raw.cast();
        }
    }

    #[test]
    fn all_layouts_and_active_variants_survive_a_cyclic_collection() {
        // Every heap use below is through initialized raw pointers, and only
        // root is accessed across a collection. Local scalar metadata survives.
        unsafe {
            let mut heap = heap();
            let mut permanent_primop = 0_u8;
            let permanent = NonNull::from(&mut permanent_primop).cast::<()>();
            let error = EvalError::new(ErrorKind::Eval, "remembered failure");
            let mut root = cell(&mut heap, RawValue::Null);
            let bytes = array(&mut heap, BYTES, b"/shared/path");
            let contexts = array(
                &mut heap,
                CONTEXTS,
                &[
                    RawContext::LazyHash { offset: 1, tree: 2 },
                    RawContext::LazyPath(3),
                    RawContext::Opaque(bytes),
                    RawContext::DrvDeep(bytes),
                    RawContext::Built {
                        drv: bytes,
                        output: bytes,
                    },
                    RawContext::Path(bytes),
                ],
            );
            let string = put(
                &mut heap,
                STRING,
                RawStr {
                    bytes,
                    context: contexts,
                },
            );
            let string_cell = cell(&mut heap, RawValue::String(string));
            let path = put(
                &mut heap,
                PATH,
                RawPath {
                    accessor: AccessorId(7),
                    path: bytes,
                    literal: Some(GlobalNode(23)),
                },
            );
            let path_cell = cell(&mut heap, RawValue::Path(path));
            let failed = put(
                &mut heap,
                ERROR,
                RawError {
                    error: error.clone(),
                },
            );
            let failed_cell = cell(&mut heap, RawValue::Failed(failed));
            let application = put(
                &mut heap,
                APP,
                RawApp {
                    fun: root,
                    arg: failed_cell,
                },
            );
            let app_cell = cell(&mut heap, RawValue::App(application));
            let partial_cell = cell(&mut heap, RawValue::PrimOpApp(application));
            let parent = env(&mut heap, None, &[root]);
            let frame = env(&mut heap, Some(parent), &[string_cell, app_cell]);
            let lambda = cell(
                &mut heap,
                RawValue::Lambda {
                    env: frame,
                    node: GlobalNode(11),
                },
            );
            let thunk = cell(
                &mut heap,
                RawValue::Thunk {
                    env: frame,
                    node: GlobalNode(12),
                },
            );
            let attrs: Vec<_> = (0..65)
                .map(|i| RawAttr {
                    name: Symbol(i),
                    pos: SrcPos(i + 20),
                    value: if i % 2 == 0 { lambda } else { path_cell },
                })
                .collect();
            let flat = flat(&mut heap, &attrs[..2]);
            let flat_cell = cell(&mut heap, RawValue::Attrs(flat));
            let attrs = array(&mut heap, ATTRS, &attrs);
            let left = put(&mut heap, NODE, RawNode::Leaf(RawSlice::new(attrs.ptr, 32)));
            let right = put(
                &mut heap,
                NODE,
                RawNode::Leaf(RawSlice::new(
                    NonNull::new_unchecked(attrs.ptr.as_ptr().add(32)),
                    33,
                )),
            );
            let children = array(&mut heap, NODES, &[left, right]);
            let firsts = array(&mut heap, SYMBOLS, &[Symbol(0), Symbol(32)]);
            let node = put(&mut heap, NODE, RawNode::Inner { children, firsts });
            let tree = put(
                &mut heap,
                TREE_BINDINGS,
                RawTreeBindings {
                    header: RawBindings {
                        pos: SrcPos(9),
                        len: 65,
                    },
                    root: node,
                },
            );
            let tree_cell = cell(&mut heap, RawValue::Attrs(tree.cast()));
            let mut values = vec![
                string_cell,
                path_cell,
                failed_cell,
                app_cell,
                partial_cell,
                lambda,
                thunk,
                flat_cell,
                tree_cell,
                root,
            ];
            for value in [
                RawValue::Int(42),
                RawValue::Float(1.5),
                RawValue::Bool(true),
                RawValue::Null,
                RawValue::Blackhole,
                RawValue::PrimOp(permanent.as_ptr() as usize),
            ] {
                values.push(cell(&mut heap, value));
            }
            let elems = array(&mut heap, CELLS, &values);
            let root_list = put(&mut heap, LIST, RawList { elems });
            root.as_ptr().write(RawCell::new(RawValue::List(root_list)));
            // Exact survivor accounting per kind, checked after each cycle: an
            // untraced edge leaves its target dead and shrinks a kind's
            // occupancy; a false retention inflates it. Occupancy counts each
            // allocation's extent: variable-size kinds store a pointer-sized
            // length prefix and round every allocation to the kind's (at least
            // word) alignment, mirroring the raw heap's `Space::extent`.
            fn extent(alignment: usize, bytes: usize) -> usize {
                let alignment = alignment.max(size_of::<usize>());
                let prefix = size_of::<usize>().next_multiple_of(alignment);
                (bytes.max(1) + prefix).next_multiple_of(alignment)
            }
            let env = |len| extent(align_of::<RawEnv>(), RawEnv::layout(len).unwrap().size());
            let expected_occupancy: [(usize, usize); 17] = [
                (CELL, 16 * size_of::<RawCell>()),
                (STRING, size_of::<RawStr>()),
                (PATH, size_of::<RawPath>()),
                (LIST, size_of::<RawList>()),
                (APP, size_of::<RawApp>()),
                (ENV, env(1) + env(2)),
                (
                    FLAT_BINDINGS,
                    extent(
                        align_of::<RawAttr>(),
                        RawBindings::flat_layout(2).unwrap().size(),
                    ),
                ),
                (TREE_BINDINGS, size_of::<RawTreeBindings>()),
                (NODE, 3 * size_of::<RawNode>()),
                (ERROR, size_of::<RawError>()),
                (BYTES, extent(1, b"/shared/path".len())),
                (
                    CONTEXTS,
                    extent(align_of::<RawContext>(), 6 * size_of::<RawContext>()),
                ),
                (
                    ATTRS,
                    extent(align_of::<RawAttr>(), 65 * size_of::<RawAttr>()),
                ),
                (
                    CELLS,
                    extent(align_of::<CellPtr>(), 16 * size_of::<CellPtr>()),
                ),
                (
                    NODES,
                    extent(
                        align_of::<NonNull<RawNode>>(),
                        2 * size_of::<NonNull<RawNode>>(),
                    ),
                ),
                (
                    SYMBOLS,
                    extent(align_of::<Symbol>(), 2 * size_of::<Symbol>()),
                ),
                (ENV_ONE, 0),
            ];
            for iteration in 0..3 {
                let old_address = root.as_ptr() as usize;
                collect(&mut heap, &mut root);
                if iteration == 0 {
                    assert_ne!(root.as_ptr() as usize, old_address);
                }
                let usage = heap.space_usage();
                for (kind, bytes) in expected_occupancy {
                    assert_eq!(usage[kind].1, bytes, "occupancy of {}", usage[kind].0);
                }
                assert_eq!(Rc::strong_count(&error), 2);
                let elems = elements(root);
                let at = |i| elems.ptr.as_ptr().add(i).read().as_ptr().read().value;
                assert_eq!(elems.ptr.as_ptr().add(9).read(), root);
                let RawValue::String(string) = at(0) else {
                    panic!("string")
                };
                let string = string.as_ptr().read();
                assert_eq!(
                    std::slice::from_raw_parts(string.bytes.ptr.as_ptr(), string.bytes.len),
                    b"/shared/path"
                );
                assert_eq!(string.context.len, 6);
                for i in 2..6 {
                    let context = string.context.ptr.as_ptr().add(i).read();
                    match context {
                        RawContext::Opaque(p) | RawContext::DrvDeep(p) | RawContext::Path(p) => {
                            assert_eq!(p.ptr, string.bytes.ptr)
                        }
                        RawContext::Built { drv, output } => {
                            assert_eq!(drv.ptr, string.bytes.ptr);
                            assert_eq!(output.ptr, drv.ptr);
                        }
                        _ => panic!("context variant"),
                    }
                }
                let RawValue::Path(path) = at(1) else {
                    panic!("path")
                };
                assert_eq!(path.as_ptr().read().path.ptr, string.bytes.ptr);
                let RawValue::Failed(failed) = at(2) else {
                    panic!("failed")
                };
                assert!(Rc::ptr_eq(&(*failed.as_ptr()).error, &error));
                let RawValue::App(app) = at(3) else {
                    panic!("app")
                };
                assert_eq!(app.as_ptr().read().fun, root);
                let RawValue::PrimOpApp(partial) = at(4) else {
                    panic!("partial")
                };
                assert_eq!(partial, app);
                let RawValue::Lambda { env, node } = at(5) else {
                    panic!("lambda")
                };
                assert_eq!(node, GlobalNode(11));
                let RawValue::Thunk {
                    env: thunk_env,
                    node,
                } = at(6)
                else {
                    panic!("thunk")
                };
                assert_eq!(thunk_env, env);
                assert_eq!(node, GlobalNode(12));
                let slots = env.as_ptr().byte_add(ENV_SLOTS_OFFSET).cast::<CellPtr>();
                assert_eq!(slots.read(), elems.ptr.as_ptr().read());
                assert_eq!(slots.add(1).read(), elems.ptr.as_ptr().add(3).read());
                let parent = env.as_ptr().read().up.unwrap();
                assert_eq!(
                    parent
                        .as_ptr()
                        .byte_add(ENV_SLOTS_OFFSET)
                        .cast::<CellPtr>()
                        .read(),
                    root
                );
                let RawValue::Attrs(flat) = at(7) else {
                    panic!("flat")
                };
                assert_eq!(flat.as_ptr().read().len, 2);
                assert_eq!(
                    flat.as_ptr()
                        .byte_add(FLAT_ATTRS_OFFSET)
                        .cast::<RawAttr>()
                        .read()
                        .value,
                    elems.ptr.as_ptr().add(5).read()
                );
                let RawValue::Attrs(tree) = at(8) else {
                    panic!("tree")
                };
                let tree = tree.cast::<RawTreeBindings>().as_ptr().read();
                let RawNode::Inner { children, firsts } = tree.root.as_ptr().read() else {
                    panic!("inner")
                };
                assert_eq!(firsts.ptr.as_ptr().add(1).read(), Symbol(32));
                let RawNode::Leaf(left) = children.ptr.as_ptr().read().as_ptr().read() else {
                    panic!("left")
                };
                let RawNode::Leaf(right) = children.ptr.as_ptr().add(1).read().as_ptr().read()
                else {
                    panic!("right")
                };
                assert_eq!(right.ptr.as_ptr(), left.ptr.as_ptr().add(32));
                assert_eq!(
                    left.ptr.as_ptr().read().value,
                    elems.ptr.as_ptr().add(5).read()
                );
                assert_eq!(
                    right.ptr.as_ptr().add(1).read().value,
                    elems.ptr.as_ptr().add(1).read()
                );
                assert!(matches!(at(10), RawValue::Int(42)));
                assert!(matches!(at(11), RawValue::Float(f) if f == 1.5));
                assert!(matches!(at(12), RawValue::Bool(true)));
                assert!(matches!(at(13), RawValue::Null));
                assert!(matches!(at(14), RawValue::Blackhole));
                assert!(matches!(at(15), RawValue::PrimOp(p) if p == permanent.as_ptr() as usize));
            }
            drop(heap);
            assert_eq!(Rc::strong_count(&error), 1);
        }
    }

    #[test]
    fn interior_and_empty_slices_preserve_sharing_without_false_roots() {
        // Empty slices deliberately name a dead owner's start here; tracing
        // must canonicalize them without looking up or retaining that owner.
        unsafe {
            let mut heap = heap();
            let error = EvalError::new(ErrorKind::Eval, "not rooted by an empty slice");
            let dead = put(
                &mut heap,
                ERROR,
                RawError {
                    error: error.clone(),
                },
            );
            let bytes = array(&mut heap, BYTES, b"abcdef");
            let part = RawSlice::new(NonNull::new_unchecked(bytes.ptr.as_ptr().add(2)), 3);
            let s1 = put(
                &mut heap,
                STRING,
                RawStr {
                    bytes,
                    context: RawSlice::empty(),
                },
            );
            let s2 = put(
                &mut heap,
                STRING,
                RawStr {
                    bytes: part,
                    context: RawSlice::empty(),
                },
            );
            let empty = put(
                &mut heap,
                STRING,
                RawStr {
                    bytes: RawSlice {
                        ptr: dead.cast(),
                        len: 0,
                    },
                    context: RawSlice::empty(),
                },
            );
            let a = cell(&mut heap, RawValue::String(s1));
            let b = cell(&mut heap, RawValue::String(s2));
            let c = cell(&mut heap, RawValue::String(empty));
            // An integer with the dead object's address is not a root either.
            let bits = cell(&mut heap, RawValue::Int(dead.as_ptr() as usize as i64));
            let mut root = list(&mut heap, &[a, b, c, bits]);
            collect(&mut heap, &mut root);
            assert_eq!(Rc::strong_count(&error), 1);
            let elems = elements(root);
            let string = |i| {
                let RawValue::String(p) = elems.ptr.as_ptr().add(i).read().as_ptr().read().value
                else {
                    panic!("string")
                };
                p.as_ptr().read()
            };
            let a = string(0).bytes;
            let b = string(1).bytes;
            assert_eq!(b.ptr.as_ptr(), a.ptr.as_ptr().add(2));
            assert_eq!(std::slice::from_raw_parts(b.ptr.as_ptr(), b.len), b"cde");
            assert_eq!(string(2).bytes.ptr, NonNull::dangling());
            assert_eq!(string(2).bytes.len, 0);
            assert_eq!(RawSlice::new(a.ptr, 0).ptr, NonNull::dangling());
        }
    }

    #[test]
    fn failed_errors_drop_once_when_dead_or_when_the_heap_is_dropped() {
        unsafe {
            let mut heap = heap();
            let error = EvalError::new(ErrorKind::Eval, "shared error");
            let _dead = put(
                &mut heap,
                ERROR,
                RawError {
                    error: error.clone(),
                },
            );
            let live = put(
                &mut heap,
                ERROR,
                RawError {
                    error: error.clone(),
                },
            );
            let mut root = cell(&mut heap, RawValue::Failed(live));
            assert_eq!(Rc::strong_count(&error), 3);
            collect(&mut heap, &mut root);
            assert_eq!(Rc::strong_count(&error), 2);
            collect(&mut heap, &mut root);
            assert_eq!(Rc::strong_count(&error), 2);
            heap.collect(|_| {}, |_| {}).unwrap();
            assert_eq!(Rc::strong_count(&error), 1);
            let _remaining = put(
                &mut heap,
                ERROR,
                RawError {
                    error: error.clone(),
                },
            );
            drop(heap);
            assert_eq!(Rc::strong_count(&error), 1);
        }
    }
}

/// The parallel cell: its packed words, and its state across collections.
#[cfg(all(test, brix_parallel))]
mod parallel_tests {
    use super::*;
    use crate::parallel::{publication::Claim, wait::WaitRegistry};
    use brix_gc::raw::RawHeap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A pointer that is stored and compared, never dereferenced.
    fn fake<T>(address: usize) -> NonNull<T> {
        NonNull::new(std::ptr::without_provenance_mut(address)).unwrap()
    }

    /// One value of every variant, with the extremes of scalar payloads.
    fn every_variant() -> Vec<RawValue> {
        // No wildcard arm: a new variant must be added to the list below.
        #[allow(unused)]
        fn exhaustive(value: RawValue) {
            match value {
                RawValue::Int(_)
                | RawValue::Float(_)
                | RawValue::Bool(_)
                | RawValue::Null
                | RawValue::String(_)
                | RawValue::Path(_)
                | RawValue::Attrs(_)
                | RawValue::List(_)
                | RawValue::Lambda { .. }
                | RawValue::PrimOp(_)
                | RawValue::PrimOpApp(_)
                | RawValue::Thunk { .. }
                | RawValue::App(_)
                | RawValue::Blackhole
                | RawValue::Failed(_) => {}
            }
        }
        vec![
            RawValue::Int(0),
            RawValue::Int(-1),
            RawValue::Int(i64::MIN),
            RawValue::Float(-0.0),
            RawValue::Float(f64::MAX),
            RawValue::Bool(false),
            RawValue::Bool(true),
            RawValue::Null,
            RawValue::String(fake(0x1000)),
            RawValue::Path(fake(0x2000)),
            RawValue::Attrs(fake(0x3000)),
            RawValue::List(fake(0x4000)),
            RawValue::Lambda {
                env: fake(0x5000),
                node: GlobalNode(u32::MAX),
            },
            RawValue::PrimOp(usize::MAX),
            RawValue::PrimOpApp(fake(0x6000)),
            RawValue::Thunk {
                env: fake(0x7000),
                node: GlobalNode(u32::MAX - 1),
            },
            RawValue::App(fake(0x8000)),
            RawValue::Blackhole,
            RawValue::Failed(fake(0x9000)),
        ]
    }

    fn is_suspension(value: RawValue) -> bool {
        matches!(value, RawValue::Thunk { .. } | RawValue::App(_))
    }

    /// The derived output names the variant and every field, including a
    /// float's sign and a pointer's address.
    fn shown(value: RawValue) -> String {
        format!("{value:?}")
    }

    #[test]
    fn every_value_survives_the_packed_cell() {
        let a = WorkerId::from_index(0);
        let b = WorkerId::from_index(1);
        for value in every_variant() {
            let cell = RawCell::new(value);
            assert_eq!(shown(cell.load()), shown(value));
            if !is_suspension(value) {
                assert_eq!(cell.publication.state(), State::Ready);
                assert_eq!(shown(cell.load_for_whnf()), shown(value));
                assert_eq!(cell.publication.claim(a), Claim::Ready);
                continue;
            }
            assert_eq!(cell.publication.state(), State::Suspended);
            assert_eq!(shown(cell.load_for_whnf()), "Blackhole");
            // Claiming and awaiting keep the suspension for its owner alone.
            assert_eq!(cell.publication.claim(a), Claim::Acquired);
            assert!(cell.publication.mark_awaited(a));
            assert_eq!(cell.publication.claim(b), Claim::Running(a));
            assert_eq!(shown(cell.load()), "Blackhole");
            assert_eq!(shown(cell.load_for_whnf()), "Blackhole");
            assert_eq!(shown(cell.load_owned(a)), shown(value));
        }
    }

    #[test]
    fn every_value_can_replace_either_suspension() {
        let a = WorkerId::from_index(0);
        let suspensions = every_variant().into_iter().filter(|&v| is_suspension(v));
        for suspension in suspensions {
            for value in every_variant() {
                for awaited in [false, true] {
                    let cell = RawCell::new(suspension);
                    assert_eq!(cell.publication.claim(a), Claim::Acquired);
                    if awaited {
                        assert!(cell.publication.mark_awaited(a));
                    }
                    // SAFETY: this thread acts as worker `a`.
                    assert_eq!(unsafe { cell.publish_owned(a, value) }, awaited);
                    assert_eq!(shown(cell.load()), shown(value));
                    let state = if is_suspension(value) {
                        State::Suspended
                    } else {
                        State::Ready
                    };
                    assert_eq!(cell.publication.state(), state);
                }
            }
        }
    }

    /// A cell shared by this module's threads.
    struct SharedCell(RawCell);
    // SAFETY: the publication protocol, which the test exercises, orders every
    // access to the payload; the payloads are never dereferenced.
    unsafe impl Sync for SharedCell {}
    impl SharedCell {
        fn get(&self) -> &RawCell {
            &self.0
        }
    }

    /// Workers take turns evaluating one cell, abandoning it with a different
    /// suspension each time, while the others read it and sleep on it. A lost
    /// awaited bit hangs the test; a torn cell fails `check`.
    #[test]
    fn contended_cell_is_never_torn_and_never_loses_a_waiter() {
        const WORKERS: usize = 4;
        const ROUNDS: usize = 20_000;
        const LAST: i64 = -7;
        // Each suspension's fields all derive from its round number, and the
        // two kinds use different addresses.
        fn suspension(round: usize) -> RawValue {
            if round % 2 == 0 {
                RawValue::Thunk {
                    env: fake(0x10_0000 + 16 * round),
                    node: GlobalNode(round as u32),
                }
            } else {
                RawValue::App(fake(0x1000_0000 + 16 * round))
            }
        }
        /// Whether the value is one that some worker published, whole.
        fn whole(value: RawValue) -> bool {
            match value {
                RawValue::Thunk { env, node } => {
                    node.0 % 2 == 0 && env == fake(0x10_0000 + 16 * node.0 as usize)
                }
                RawValue::App(app) => {
                    (0x1000_0000..0x1000_0000 + 16 * ROUNDS).contains(&app.addr().get())
                }
                RawValue::Blackhole => true,
                RawValue::Int(value) => value == LAST,
                _ => false,
            }
        }
        let cell = SharedCell(RawCell::new(suspension(0)));
        let round = AtomicUsize::new(1);
        let registry = WaitRegistry::new(WORKERS);
        // Counted instead of asserted in the threads: a panicking owner would
        // leave the others asleep.
        let torn = AtomicUsize::new(0);
        let check = |value: RawValue| {
            if !whole(value) {
                torn.fetch_add(1, Ordering::Relaxed);
            }
        };
        std::thread::scope(|scope| {
            for index in 0..WORKERS {
                let (cell, round, registry) = (&cell, &round, &registry);
                let (torn, check) = (&torn, &check);
                scope.spawn(move || {
                    let me = WorkerId::from_index(index);
                    let cell = cell.get();
                    loop {
                        check(cell.load());
                        match cell.publication.claim(me) {
                            Claim::Acquired => {
                                let original = cell.load_owned(me);
                                check(original);
                                if !is_suspension(original) {
                                    torn.fetch_add(1, Ordering::Relaxed);
                                }
                                let next = round.fetch_add(1, Ordering::Relaxed);
                                if next % 8 == 0 {
                                    // Let the others reach the running cell.
                                    std::thread::yield_now();
                                }
                                let value = if next < ROUNDS {
                                    suspension(next)
                                } else {
                                    RawValue::Int(LAST)
                                };
                                // SAFETY: this thread is worker `me`.
                                if unsafe { cell.publish_owned(me, value) } {
                                    registry.notify(me);
                                }
                            }
                            Claim::Running(owner) => {
                                let ticket = registry
                                    .register(me, owner, || cell.publication.mark_awaited(owner))
                                    .unwrap();
                                if let Some(ticket) = ticket {
                                    ticket.wait().unwrap();
                                }
                            }
                            Claim::Ready => {
                                check(cell.load_for_whnf());
                                break;
                            }
                        }
                    }
                });
            }
        });
        assert_eq!(torn.into_inner(), 0);
        assert_eq!(round.into_inner(), ROUNDS + 1);
        assert!(matches!(cell.get().load(), RawValue::Int(LAST)));
    }

    /// Copies `value` to a new object of the given kind.
    unsafe fn put<T>(heap: &mut RawHeap, kind: usize, value: T) -> NonNull<T> {
        // SAFETY: the caller passes the kind whose descriptor describes T.
        unsafe {
            let p = heap
                .allocate_slow(kind, size_of::<T>())
                .unwrap()
                .cast::<T>();
            p.as_ptr().write(value);
            p
        }
    }

    #[test]
    fn collections_relocate_edges_and_keep_every_state() {
        let a = WorkerId::from_index(0);
        let b = WorkerId::from_index(1);
        // Both the serial and the parallel collector copy and trace cells.
        for workers in [1, 2] {
            let mut heap = RawHeap::new(
                brix_gc::Config {
                    chunk_bytes: 256,
                    workers,
                    ..Default::default()
                },
                &DESCRIPTORS,
            )
            .unwrap();
            // SAFETY: every object is initialized before the next heap call,
            // with the kind of its type, and the allocations never collect.
            // Only `cells` and `snapshot` are used after a collection, which
            // relocates them as its roots.
            unsafe {
                // heap_layout's tracers only touch the object they are given.
                heap.enable_parallel_tracing();
                let env = |heap: &mut RawHeap, up| {
                    let frame = heap
                        .allocate_slow(ENV, RawEnv::layout(0).unwrap().size())
                        .unwrap()
                        .cast::<RawEnv>();
                    frame.as_ptr().write(RawEnv { up, len: 0 });
                    frame
                };
                let shared = env(&mut heap, None);
                // Reachable only through the running thunk.
                let captured = env(&mut heap, Some(shared));
                let lambda = RawCell::new(RawValue::Lambda {
                    env: shared,
                    node: GlobalNode(1),
                });
                let lambda = put(&mut heap, CELL, lambda);
                let application = RawApp {
                    fun: lambda,
                    arg: lambda,
                };
                let application = put(&mut heap, APP, application);
                let thunk = |env, node| RawValue::Thunk {
                    env,
                    node: GlobalNode(node),
                };
                let mut cells = [lambda; 7];
                for (slot, value) in cells[1..].iter_mut().zip([
                    thunk(shared, 2),
                    RawValue::App(application),
                    thunk(captured, 3),
                    RawValue::App(application),
                    RawValue::Bool(true),
                    RawValue::Blackhole,
                ]) {
                    *slot = put(&mut heap, CELL, RawCell::new(value));
                }
                let [_, _, _, running, awaited, _, _] = cells;
                assert_eq!(running.as_ref().publication.claim(a), Claim::Acquired);
                assert_eq!(awaited.as_ref().publication.claim(b), Claim::Acquired);
                assert!(awaited.as_ref().publication.mark_awaited(b));
                // A value root is traced by the same function as a cell.
                let mut snapshot = thunk(shared, 4);

                for major in [false, true, false, true] {
                    let before = cells[0];
                    let roots = |tracer: &mut Tracer<'_>| {
                        for cell in &mut cells {
                            let mut raw = cell.cast::<u8>();
                            tracer.visit(&mut raw);
                            *cell = raw.cast();
                        }
                        let value = NonNull::from(&mut snapshot).cast();
                        (DESCRIPTORS[CELL].trace)(value, size_of::<RawValue>(), tracer);
                    };
                    if major {
                        heap.collect(roots, |_| {}).unwrap();
                    } else {
                        heap.collect_minor(roots, |_| {}).unwrap();
                        // Later collections may leave old objects in place.
                        if heap.stats().collections == 1 {
                            assert_ne!(cells[0], before);
                        }
                    }

                    let [lambda, thunk, app, running, awaited, boolean, hole] =
                        cells.map(|cell| cell.as_ref());
                    let RawValue::Lambda {
                        env: shared,
                        node: GlobalNode(1),
                    } = lambda.load()
                    else {
                        panic!("lambda")
                    };
                    assert_eq!(shared.as_ref().up, None);
                    assert_eq!(thunk.publication.state(), State::Suspended);
                    assert!(matches!(
                        thunk.load(),
                        RawValue::Thunk { env, node: GlobalNode(2) } if env == shared
                    ));
                    assert_eq!(app.publication.state(), State::Suspended);
                    let RawValue::App(application) = app.load() else {
                        panic!("application")
                    };
                    assert_eq!(application.as_ref().fun, cells[0]);
                    assert_eq!(application.as_ref().arg, cells[0]);
                    assert_eq!(running.publication.state(), State::Running(a));
                    assert!(matches!(running.load(), RawValue::Blackhole));
                    let RawValue::Thunk {
                        env: captured,
                        node: GlobalNode(3),
                    } = running.load_owned(a)
                    else {
                        panic!("running thunk")
                    };
                    assert_eq!(captured.as_ref().up, Some(shared));
                    assert_eq!(awaited.publication.state(), State::Running(b));
                    assert!(matches!(
                        awaited.load_owned(b),
                        RawValue::App(p) if p == application
                    ));
                    assert!(matches!(boolean.load_for_whnf(), RawValue::Bool(true)));
                    assert!(matches!(hole.load_for_whnf(), RawValue::Blackhole));
                    assert!(matches!(
                        snapshot,
                        RawValue::Thunk { env, node: GlobalNode(4) } if env == shared
                    ));
                }
                // The collections kept the one waiter's mark, and added none.
                let [_, _, _, running, awaited, _, _] = cells.map(|cell| cell.as_ref());
                assert!(!running.publish_owned(a, RawValue::Bool(false)));
                assert!(awaited.publish_owned(b, RawValue::Int(5)));
                assert!(matches!(running.load(), RawValue::Bool(false)));
                assert!(matches!(awaited.load(), RawValue::Int(5)));
            }
        }
    }
}
