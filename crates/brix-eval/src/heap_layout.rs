//! Movable evaluator storage and its exact tracing descriptors.
//!
//! Every object starts on a multiple of 8, on wasm32 too, so that four bytes can
//! name it ([`brix_gc::compressed`]). Where the fields of a type do not ask for
//! that, `align(8)` does.
//!
//! These types contain no references into the managed heap. Access is through
//! the rooted evaluator interface; collection only reads and rewrites raw
//! pointer fields. Permanent code/primop pointers and owned error `Rc`s are
//! independent of the moving heap.

#![allow(unsafe_code)]
#![allow(dead_code)] // The managed evaluator interface is integrated separately.

use std::alloc::{Layout, LayoutError};
use std::mem::{align_of, size_of};
use std::ptr::{addr_of_mut, from_mut, NonNull};

use brix_gc::compressed::{self, Compressed};
use brix_gc::raw::{Descriptor, Tracer};

use super::attributes::{self, RawBindings, RawNode};
pub(crate) use super::cell::RawCell;
use super::cell::{trace_cell, trace_closure, RawClosure, RawNumber};
use super::lists::{self, RawList};
use super::strings::{self, RawContext, RawPath, RawStr};
use super::{cell_word, environments};
use crate::symbol::Symbol;
use crate::value::{GlobalNode, Source};

pub(crate) type CellPtr = NonNull<RawCell>;

/// A [`CellPtr`] in four bytes, as heap objects store it. The target has to be in
/// heap memory, whether or not the collector manages it.
pub(crate) type CellRef = Compressed<RawCell>;

/// A pointer to an environment in four bytes, as its children store it.
pub(crate) type EnvRef = Compressed<RawEnv>;

/// A pointer to a node of a large set in four bytes.
pub(crate) type NodeRef = Compressed<RawNode>;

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

/// A value as roots and local variables hold it, with ordinary pointers. Cells hold
/// a [`cell_word::Word`].
///
/// The layout is defined, and the tags are those of the words, because
/// `Word::snapshot` assembles a value from its parts. `node` is declared before
/// `env` to take the place next to the tag; the other order would need 24 bytes.
#[repr(u8)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum RawValue {
    Null = 0,
    Int(i64) = cell_word::INT as u8,
    Float(f64) = cell_word::NUMBER as u8,
    Bool(bool) = cell_word::CONST as u8,
    String(NonNull<RawStr>) = cell_word::STRING as u8,
    Path(NonNull<RawPath>) = cell_word::PATH as u8,
    Attrs(NonNull<RawBindings>) = cell_word::ATTRS as u8,
    List(NonNull<RawList>) = cell_word::LIST as u8,
    Lambda {
        node: GlobalNode,
        env: NonNull<RawEnv>,
    } = cell_word::LAMBDA as u8,
    /// The number of a built-in function. Never traced.
    PrimOp(usize) = cell_word::PRIMOP as u8,
    PrimOpApp(NonNull<RawApp>) = cell_word::PRIMOP_APP as u8,
    Failed(NonNull<RawError>) = cell_word::FAILED as u8,
    Blackhole = cell_word::HOLE as u8,
    Thunk {
        node: GlobalNode,
        env: NonNull<RawEnv>,
    } = cell_word::THUNK as u8,
    App(NonNull<RawApp>) = cell_word::APP as u8,
}

/// Both suspended applications and partial primop applications. No object can be
/// smaller: the collector leaves an address of 8 bytes in what it has moved.
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawApp {
    pub fun: CellRef,
    pub arg: CellRef,
}

/// A frame's `len` slots, each a [`CellRef`], follow this header in the same
/// allocation. After an odd number of them come 4 unused bytes.
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawEnv {
    pub up: Option<EnvRef>,
    pub len: u32,
}

/// Fixed allocation layout for the common single-argument lambda frame.
/// Its prefix is exactly RawEnv, so the ordinary environment views and tracer
/// also work for this descriptor without a second runtime representation.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawEnvOne {
    pub header: RawEnv,
    pub value: CellRef,
}

pub(crate) const ENV_SLOTS_OFFSET: usize = size_of::<RawEnv>();

impl RawEnv {
    pub fn layout(len: usize) -> Result<Layout, LayoutError> {
        let (layout, _) = Layout::new::<Self>().extend(Layout::array::<CellRef>(len)?)?;
        Ok(layout.pad_to_align())
    }

    /// The first slot of an environment. That of an empty one is past its end.
    #[inline(always)]
    pub fn slots(env: NonNull<Self>) -> NonNull<CellRef> {
        // SAFETY: every environment's allocation includes the whole header.
        unsafe { env.cast::<u8>().add(ENV_SLOTS_OFFSET).cast() }
    }
}

/// A set of more attributes than a block holds: see `attributes`.
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawTreeBindings {
    pub header: RawBindings,
    pub root: NodeRef,
}

/// `crate::Error` is `Rc<EvalError>`: moving this wrapper transfers its one
/// strong reference; only an unreachable/final wrapper runs its destructor.
#[repr(C, align(8))]
#[derive(Debug)]
pub(crate) struct RawError {
    pub error: crate::Error,
}

const _: () = {
    assert!(size_of::<RawValue>() == 16);
    assert!(size_of::<RawCell>() == 8);
    assert!(size_of::<RawNumber>() == 8);
    assert!(size_of::<RawClosure>() == 8);
    assert!(size_of::<RawTreeBindings>() == 16);
    assert!(size_of::<RawApp>() == 8);
    assert!(size_of::<RawEnv>() == 8);
    assert!(ENV_SLOTS_OFFSET == 8);
    assert!(std::mem::offset_of!(RawEnvOne, header) == 0);
    assert!(std::mem::offset_of!(RawEnvOne, value) == ENV_SLOTS_OFFSET);
    assert!(size_of::<RawEnvOne>() == 16);
    assert!(align_of::<RawEnvOne>() == align_of::<RawEnv>());
    assert!(size_of::<RawError>() == 8);
};

// Layouts traced through another kind's descriptor, destructured here with no
// `..` so adding a field fails to compile until the shared tracer is extended.
// trace_env walks RawEnvOne through its RawEnv prefix plus the slot array.
const _: () = {
    #[allow(unused)]
    fn env_one(
        RawEnvOne {
            header: _,
            value: _,
        }: &RawEnvOne,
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
pub(crate) const ENV_ONE: usize = 13;
pub(crate) const NUMBER: usize = 14;
pub(crate) const CLOSURE: usize = 15;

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
    // The elements can be smaller than what a compressed pointer needs.
    let alignment = if align_of::<T>() > compressed::ALIGNMENT {
        align_of::<T>()
    } else {
        compressed::ALIGNMENT
    };
    Descriptor {
        name,
        fixed_size: None,
        alignment,
        trace,
        drop: None,
    }
}

pub(crate) static DESCRIPTORS: [Descriptor; 16] = [
    fixed::<RawCell>("cell", trace_cell),
    variable::<RawStr>("string", strings::trace_string),
    variable::<RawPath>("path", strings::trace_nothing),
    variable::<RawList>("list", lists::trace_list),
    fixed::<RawApp>("application", trace_app),
    variable::<RawEnv>("environment", trace_env),
    variable::<RawBindings>("flat bindings", trace_block),
    fixed::<RawTreeBindings>("tree bindings", trace_tree_bindings),
    variable::<RawNode>("bindings node", trace_node),
    Descriptor {
        drop: Some(drop_error),
        ..fixed::<RawError>("error", trace_none)
    },
    variable::<u8>("bytes", trace_none),
    variable::<RawContext>("contexts", strings::trace_nothing),
    variable::<RawBindings>("attributes", trace_block),
    fixed::<RawEnvOne>("single-slot environment", trace_env),
    fixed::<RawNumber>("number", trace_none),
    fixed::<RawClosure>("closure", trace_closure),
];

// A compressed pointer can name an object of any kind, on every target. An object
// whose size is no multiple of 8 would put the next one at an address that cannot be stored.
const _: () = {
    let mut kind = 0;
    while kind < DESCRIPTORS.len() {
        assert!(DESCRIPTORS[kind].is_compressible());
        kind += 1;
    }
};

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
/// fails to compile when a struct gains a field, forcing that choice. The root
/// registry's descriptors delegate here too.
pub(super) trait TraceField {
    unsafe fn trace_field(slot: *mut Self, tracer: &mut Tracer<'_>);
}

/// Edges pointing at the start of their target's allocation, relocated through
/// the generic owner lookup. `NonNull<RawApp>` is excluded: it uses the cheaper
/// fixed-kind relocation below, as the compressed edges do.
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

trace_owner_pointer!(RawStr, RawPath, RawBindings, RawList, RawEnv, RawError);

impl TraceField for CellRef {
    #[inline(always)]
    unsafe fn trace_field(slot: *mut Self, tracer: &mut Tracer<'_>) {
        // SAFETY: these fields always point to the start of a CELL allocation.
        unsafe { slot.write(tracer.relocate_compressed::<RawCell, CELL>(slot.read())) };
    }
}

impl TraceField for NodeRef {
    #[inline(always)]
    unsafe fn trace_field(slot: *mut Self, tracer: &mut Tracer<'_>) {
        // SAFETY: these fields always point to the start of a node. It is a NODE or,
        // if it is a leaf, an ATTRS, so its kind is looked up.
        unsafe { slot.write(tracer.relocate_compressed_any(slot.read())) };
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

impl TraceField for Option<EnvRef> {
    #[inline(always)]
    unsafe fn trace_field(slot: *mut Self, tracer: &mut Tracer<'_>) {
        // SAFETY: an initialized optional parent edge; None traces nothing. The
        // parent is an ENV or an ENV_ONE, so its kind is looked up.
        unsafe {
            if let Some(parent) = slot.read() {
                slot.write(Some(tracer.relocate_compressed_any(parent)));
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
    Source: "names a place in the program",
    GlobalNode: "id of a permanent compiled-code node",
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

/// Traces a rooted value snapshot. `cell::trace_cell` is its counterpart for cells.
pub(super) unsafe fn trace_raw_value(value: NonNull<RawValue>, tracer: &mut Tracer<'_>) {
    // SAFETY: matching the place reads its tag and, in the active variant
    // only, borrows the pointer field, which becomes a raw slot before any
    // relocation; an Int's bits are not examined even when they resemble an
    // allocated address. Mutators are stopped, so nothing changes the tag.
    // No wildcard arm: a new variant must choose its tracing here.
    unsafe {
        match *value.as_ptr() {
            RawValue::String(ref mut p) => TraceField::trace_field(from_mut(p), tracer),
            RawValue::Path(ref mut p) => TraceField::trace_field(from_mut(p), tracer),
            RawValue::Attrs(ref mut p) => TraceField::trace_field(from_mut(p), tracer),
            RawValue::List(ref mut p) => TraceField::trace_field(from_mut(p), tracer),
            RawValue::Lambda { ref mut env, node } | RawValue::Thunk { ref mut env, node } => {
                let edge = *env;
                TraceField::trace_field(from_mut(env), tracer);
                environments::trace_captured(edge, *env, node, tracer);
            }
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

trace_fields!(trace_app, RawApp { fun, arg });
trace_fields!(trace_tree_bindings, RawTreeBindings { header, root });

/// Traces the parent and every slot, unless this collection prunes environments:
/// then it traces the parent only, and writes nothing, as closures that other
/// threads are tracing read the environment. `environments::relink_env` rewrites
/// it afterwards.
unsafe fn trace_env(object: NonNull<u8>, _: usize, tracer: &mut Tracer<'_>) {
    let pruning = environments::pruning(tracer);
    if pruning.is_some() && !tracer.is_remembered() {
        // SAFETY: an initialized header. No `..`: a new field has to be traced
        // here, and rewritten in `relink_env`.
        unsafe {
            let RawEnv { up, len: _ } = object.cast::<RawEnv>().read();
            if let Some(up) = up {
                tracer.relocate(up.get().cast());
            }
        }
        return;
    }
    // SAFETY: the initialized header is followed by len initialized cell edges.
    // The exhaustive header rebuild means a new RawEnv field must be traced.
    unsafe {
        let p = object.cast::<RawEnv>().as_ptr();
        let RawEnv { mut up, len } = p.read();
        let edge = up;
        trace_in_place(&mut up, tracer);
        p.write(RawEnv { up, len });
        // Only reached by an environment that was old before a minor collection.
        // Closures made in it may not have changed since, and then nobody has
        // seen them: they can read anything in a parent it was given later.
        if let Some(((environments, edge), up)) = pruning.zip(edge).zip(up) {
            environments::request_whole_chain(environments, edge.get(), up.get(), tracer);
        }
        let slots = RawEnv::slots(object.cast()).as_ptr();
        for i in 0..len as usize {
            TraceField::trace_field(slots.add(i), tracer);
        }
    }
}

/// A flat set or a leaf. Its attributes' keys and the sources after them are numbers.
unsafe fn trace_block(object: NonNull<u8>, _: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: an initialized block. Each value is visited in place.
    unsafe {
        TraceField::trace_field(object.cast::<RawBindings>().as_ptr(), tracer);
        let (attrs, len) = attributes::attrs_of(object.cast());
        for index in 0..len {
            let attr = attrs.as_ptr().add(index);
            TraceField::trace_field(addr_of_mut!((*attr).value), tracer);
        }
    }
}

/// An inner node. Leaves are blocks.
unsafe fn trace_node(object: NonNull<u8>, _: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: an initialized inner node. Each child is visited in place.
    unsafe {
        let (children, len) = attributes::children_of(object.cast());
        for index in 0..len {
            TraceField::trace_field(children.as_ptr().add(index), tracer);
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

    use super::super::attributes::{block_bytes, inner_bytes, view_node, write_inner};
    use super::super::attributes::{Attributes, NodeView, RawAttr, SourceList};
    use super::super::cell::{word_for, Word};
    use super::super::strings::RawPlace;
    use crate::context_table::{ContextItem, ContextTable};
    use crate::error::{ErrorKind, EvalError};
    use crate::value::SrcPos;
    use brix_gc::raw::RawHeap;
    use brix_store::AccessorId;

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
        unsafe {
            let word = word_for(heap, value).unwrap();
            put(heap, CELL, RawCell::new(word))
        }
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
                up: up.map(EnvRef::new),
                len: values.len() as u32,
            });
            for (index, &value) in values.iter().enumerate() {
                let slot = RawEnv::slots(p.cast()).add(index);
                slot.write(CellRef::new(value));
            }
            p.cast()
        }
    }

    /// A flat set or leaf, whose attributes all have sources of their own.
    unsafe fn block(
        heap: &mut RawHeap,
        kind: usize,
        attrs: impl ExactSizeIterator<Item = (Symbol, CellPtr)>,
    ) -> (NonNull<RawBindings>, usize) {
        unsafe {
            let len = attrs.len();
            let bytes = block_bytes(len, len + 1).unwrap();
            let p = heap.allocate_slow(kind, bytes).unwrap();
            let out = attributes::attrs_start(p.cast());
            let mut sources = SourceList::default();
            for (index, (name, value)) in attrs.enumerate() {
                let source = sources.number(SrcPos::at(name.0 + 20).source());
                out.add(index)
                    .write(RawAttr::new(name, source, CellRef::new(value)));
            }
            sources.finish(p.cast(), len, SrcPos::at(7).source());
            (p.cast(), bytes)
        }
    }

    unsafe fn list(heap: &mut RawHeap, values: &[CellPtr]) -> CellPtr {
        unsafe {
            let list = list_object(heap, values);
            cell(heap, RawValue::List(list))
        }
    }

    unsafe fn list_object(heap: &mut RawHeap, values: &[CellPtr]) -> NonNull<RawList> {
        unsafe {
            let bytes = RawList::bytes(values.len()).unwrap();
            let list = heap.allocate_slow(LIST, bytes).unwrap().cast();
            let elements = RawList::start(list, values.len());
            for (index, &value) in values.iter().enumerate() {
                elements.add(index).write(CellRef::new(value));
            }
            list
        }
    }

    unsafe fn elements(root: CellPtr) -> Vec<CellPtr> {
        unsafe {
            let RawValue::List(list) = root.as_ref().load() else {
                panic!("expected list")
            };
            RawList::elements(list)
                .iter()
                .map(|cell| cell.get())
                .collect()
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
            const PRIMOP: usize = u32::MAX as usize;
            let error = EvalError::new(ErrorKind::Eval, "remembered failure");
            let mut root = cell(&mut heap, RawValue::Null);
            let bytes = array(&mut heap, BYTES, b"/shared/path");
            let context_table = ContextTable::new();
            let path_id = context_table.path_from_text(b"/shared/path");
            let context_items = [
                ContextItem::LazyHash { offset: 1, tree: 2 },
                ContextItem::LazyPath(3),
                ContextItem::Opaque(path_id),
                ContextItem::DrvDeep(path_id),
                ContextItem::Built {
                    drv: path_id,
                    output: context_table.output(b"/shared/path"),
                },
                ContextItem::Path(path_id),
            ];
            let context_bytes = RawContext::bytes(context_items.len()).unwrap();
            let contexts = heap.allocate_slow(CONTEXTS, context_bytes).unwrap();
            let contexts = RawContext::write(contexts.cast(), &context_items);
            let string = put(
                &mut heap,
                STRING,
                RawStr::outside(Some(contexts), RawPlace::new(bytes.ptr, 0), 12),
            );
            let string_cell = cell(&mut heap, RawValue::String(string));
            let path_bytes = RawPath::bytes(b"/a/path".len()).unwrap();
            let path = heap.allocate_slow(PATH, path_bytes).unwrap().cast();
            RawPath::write(path, AccessorId(7), b"/a/path");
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
                    fun: CellRef::new(root),
                    arg: CellRef::new(failed_cell),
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
            let attr = |i| (Symbol(i), if i % 2 == 0 { lambda } else { path_cell });
            let (flat, flat_bytes) = block(&mut heap, FLAT_BINDINGS, (0..2).map(attr));
            let flat_cell = cell(&mut heap, RawValue::Attrs(flat));
            let (left, left_bytes) = block(&mut heap, ATTRS, (0..32).map(attr));
            let (right, right_bytes) = block(&mut heap, ATTRS, (32..65).map(attr));
            let children = [left, right].map(|leaf| NodeRef::new(leaf.cast()));
            let node = heap.allocate_slow(NODE, inner_bytes(2)).unwrap().cast();
            write_inner(node, &children);
            let tree = put(
                &mut heap,
                TREE_BINDINGS,
                RawTreeBindings {
                    header: RawBindings {
                        pos: SrcPos::at(9).source(),
                        len: 65,
                    },
                    root: NodeRef::new(node),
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
                RawValue::PrimOp(PRIMOP),
                // Too large for a cell.
                RawValue::Thunk {
                    env: frame,
                    node: GlobalNode(u32::MAX),
                },
            ] {
                values.push(cell(&mut heap, value));
            }
            let root_list = list_object(&mut heap, &values);
            RawCell::set(root, Word::encode(RawValue::List(root_list)).unwrap());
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
            let expected_occupancy: [(usize, usize); 16] = [
                (CELL, 17 * size_of::<RawCell>()),
                (STRING, extent(align_of::<RawStr>(), size_of::<RawStr>())),
                (PATH, extent(align_of::<RawPath>(), path_bytes)),
                (
                    LIST,
                    extent(align_of::<RawList>(), RawList::bytes(17).unwrap()),
                ),
                (APP, size_of::<RawApp>()),
                (ENV, env(1) + env(2)),
                (FLAT_BINDINGS, extent(align_of::<RawBindings>(), flat_bytes)),
                (TREE_BINDINGS, size_of::<RawTreeBindings>()),
                (NODE, extent(align_of::<RawNode>(), inner_bytes(2))),
                (ERROR, size_of::<RawError>()),
                (BYTES, extent(1, b"/shared/path".len())),
                (CONTEXTS, extent(align_of::<RawContext>(), context_bytes)),
                (
                    ATTRS,
                    extent(align_of::<RawBindings>(), left_bytes)
                        + extent(align_of::<RawBindings>(), right_bytes),
                ),
                (ENV_ONE, 0),
                (NUMBER, size_of::<RawNumber>()),
                (CLOSURE, size_of::<RawClosure>()),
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
                let at = |i: usize| elems[i].as_ref().load();
                assert_eq!(elems[9], root);
                let RawValue::String(string) = at(0) else {
                    panic!("string")
                };
                let text = RawStr::text(string);
                assert_eq!(
                    std::slice::from_raw_parts(text.ptr.as_ptr(), text.len),
                    b"/shared/path"
                );
                assert_eq!(RawContext::items(string.as_ref().context), context_items);
                let RawValue::Path(path) = at(1) else {
                    panic!("path")
                };
                assert_eq!(RawPath::text(path), b"/a/path");
                let RawValue::Failed(failed) = at(2) else {
                    panic!("failed")
                };
                assert!(Rc::ptr_eq(&(*failed.as_ptr()).error, &error));
                let RawValue::App(app) = at(3) else {
                    panic!("app")
                };
                assert_eq!(app.as_ptr().read().fun.get(), root);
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
                let slots = RawEnv::slots(env);
                assert_eq!(slots.read().get(), elems[0]);
                assert_eq!(slots.add(1).read().get(), elems[3]);
                let parent = env.as_ptr().read().up.unwrap().get();
                assert_eq!(RawEnv::slots(parent).read().get(), root);
                let RawValue::Attrs(flat) = at(7) else {
                    panic!("flat")
                };
                let check = |block: Attributes<'_>, names: std::ops::Range<u32>| {
                    assert_eq!(block.attrs.len(), names.len());
                    for (attr, name) in block.attrs.iter().zip(names) {
                        assert_eq!(attr.name(), Symbol(name));
                        let source = SrcPos::at(name + 20).source();
                        assert_eq!(block.sources.of(attr), source);
                        let value = elems[if name % 2 == 0 { 5 } else { 1 }];
                        assert_eq!(attr.value.get(), value);
                    }
                    assert_eq!(block.own_pos(), SrcPos::at(7).source());
                };
                check(Attributes::new(flat), 0..2);
                let RawValue::Attrs(tree) = at(8) else {
                    panic!("tree")
                };
                let tree = tree.cast::<RawTreeBindings>().as_ptr().read();
                let NodeView::Inner { children, firsts } = view_node(tree.root.get()) else {
                    panic!("inner")
                };
                assert_eq!(firsts, [Symbol(0), Symbol(32)]);
                for (child, names) in children.iter().zip([0..32, 32..65]) {
                    let NodeView::Leaf(leaf) = view_node(child.get()) else {
                        panic!("leaf")
                    };
                    check(leaf, names);
                }
                assert!(matches!(at(10), RawValue::Int(42)));
                assert!(matches!(at(11), RawValue::Float(f) if f == 1.5));
                assert!(matches!(at(12), RawValue::Bool(true)));
                assert!(matches!(at(13), RawValue::Null));
                assert!(matches!(at(14), RawValue::Blackhole));
                assert!(matches!(at(15), RawValue::PrimOp(PRIMOP)));
                let RawValue::Thunk { env: boxed, node } = at(16) else {
                    panic!("boxed thunk")
                };
                assert_eq!((boxed, node), (env, GlobalNode(u32::MAX)));
            }
            drop(heap);
            assert_eq!(Rc::strong_count(&error), 1);
        }
    }

    #[test]
    fn outside_texts_preserve_sharing_and_inside_texts_are_not_roots() {
        unsafe {
            let mut heap = heap();
            let error = EvalError::new(ErrorKind::Eval, "not rooted by a text");
            let dead = put(
                &mut heap,
                ERROR,
                RawError {
                    error: error.clone(),
                },
            );
            let bytes = array(&mut heap, BYTES, b"abcdef").ptr;
            let whole = RawStr::outside(None, RawPlace::new(bytes, 0), 6);
            let whole = put(&mut heap, STRING, whole);
            let part = RawStr::outside(None, RawPlace::new(bytes, 2), 3);
            let part = put(&mut heap, STRING, part);
            // A text that is the reference an outside text would have here.
            let fake = compressed::Compressed::new(dead);
            let fake: [u8; 4] = std::mem::transmute(fake);
            let size = RawStr::bytes_with_text_inside(4).unwrap();
            let inside = heap.allocate_slow(STRING, size).unwrap().cast();
            RawStr::write_inside(inside, None, 4, |text| text.cast().write(fake));
            // A part of a text that is inside another string.
            let of_inside = RawStr::outside(None, RawPlace::new(inside.cast(), 9), 2);
            let of_inside = put(&mut heap, STRING, of_inside);
            let a = cell(&mut heap, RawValue::String(whole));
            let b = cell(&mut heap, RawValue::String(part));
            let c = cell(&mut heap, RawValue::String(inside));
            let d = cell(&mut heap, RawValue::String(of_inside));
            // Integers with the dead object's address, or what a cell would have for
            // it, are not roots either.
            let bits = cell(&mut heap, RawValue::Int(dead.as_ptr() as usize as i64));
            let reference = i64::from(u32::from_ne_bytes(fake));
            let reference = cell(&mut heap, RawValue::Int(reference));
            let mut root = list(&mut heap, &[a, b, c, d, bits, reference]);
            for _ in 0..3 {
                collect(&mut heap, &mut root);
                assert_eq!(Rc::strong_count(&error), 1);
                let elems = elements(root);
                let text = |i: usize| {
                    let RawValue::String(p) = elems[i].as_ref().load() else {
                        panic!("string")
                    };
                    let text = RawStr::text(p);
                    std::slice::from_raw_parts(text.ptr.as_ptr(), text.len)
                };
                assert_eq!(text(0), b"abcdef");
                assert_eq!(text(1), b"cde");
                assert!(std::ptr::eq(text(1), &text(0)[2..5]));
                assert_eq!(text(2), fake);
                assert_eq!(text(3), &fake[1..3]);
                assert!(std::ptr::eq(text(3), &text(2)[1..3]));
            }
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
