//! How attribute sets lie in the heap.
//!
//! An attribute takes 8 bytes: its name, its value and a small number that says
//! which *source* it comes from. Hardly anybody asks for the position of an
//! attribute, and nearly all attributes of a set come from a few places, so the
//! set names those once ([`Source`]) and the evaluator finds the position in the
//! program, by the attribute's name, when it is wanted.
//!
//! Attributes lie in blocks, sorted by name:
//!
//! ```text
//! RawBindings { pos, len } | RawAttr * len | Source * n | unused, up to 8 bytes
//! ```
//!
//! A flat set is one block. A larger set is a tree whose leaves are blocks and
//! whose inner nodes are ([`RawNode`])
//!
//! ```text
//! RawBindings { -, INNER + len } | first name of each child * len | child * len
//! ```
//!
//! `pos` of a block says where its attributes come from. If that is a single place
//! it is the source itself, and there is no list; otherwise it tells the length of
//! the list. It also gives the position of the set ([`Attributes::own_pos`]).

use std::marker::PhantomData;
use std::mem::{align_of, size_of};
use std::ptr::NonNull;

use brix_gc::compressed::{self, Compressed};
use brix_gc::{Error, Result};
use smallvec::SmallVec;

use super::heap_layout::{CellRef, NodeRef};
use crate::bindings::FLAT_MAX;
use crate::symbol::{sym, Symbol};
use crate::value::{Source, SrcPos};

/// The start of every set and of every node of a tree.
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawBindings {
    /// Of a block, where its attributes come from and where the set is. Of a tree,
    /// where the set is.
    pub pos: Source,
    /// The attributes of a set or leaf. Of an inner node, [`INNER`] and its
    /// children.
    pub len: u32,
}

/// Marks the length of an inner node.
const INNER: u32 = 1 << 31;

pub(crate) const FLAT_ATTRS_OFFSET: usize = size_of::<RawBindings>();

/// Blocks that could be of any size take up to this much, which is one of the sizes
/// of the slots in the old generation. The next one is 640.
pub(crate) const LEAF_BYTES: usize = 512;
/// Most attributes in a leaf: as many as fit if they have a single source.
pub(crate) const LEAF_MAX: usize = (LEAF_BYTES - FLAT_ATTRS_OFFSET) / size_of::<RawAttr>();
/// Most children of an inner node.
pub(crate) const INNER_MAX: usize = 64;
/// A leaf that [`BlockWriter`] calls full has at least this many attributes, even
/// if each has a source of its own.
pub(crate) const FULL_LEAF_MIN: usize =
    (LEAF_BYTES - FLAT_ATTRS_OFFSET) / (size_of::<RawAttr>() + size_of::<Source>()) - 1;

/// The low bits of an attribute's key say which source it has, the others which name.
/// Keys therefore sort as names do.
const SOURCE_BITS: u32 = 8;
// An attribute's source is a position in the list of its block, and no block has a
// source that none of its attributes uses.
const _: () = assert!(FLAT_MAX < 1 << SOURCE_BITS && LEAF_MAX < 1 << SOURCE_BITS);
// The symbol table refuses to make a name whose number would not fit.
const _: () = assert!(crate::symbol::MAX_SYMBOLS <= 1 << (u32::BITS - SOURCE_BITS));

/// One attribute of a block.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawAttr {
    key: u32,
    pub value: CellRef,
}

const _: () = {
    assert!(size_of::<RawAttr>() == 8);
    assert!(size_of::<RawBindings>() == 8);
    assert!(FLAT_ATTRS_OFFSET % align_of::<RawAttr>() == 0);
    assert!(align_of::<Source>() <= align_of::<RawAttr>());
    assert!(align_of::<Symbol>() == align_of::<NodeRef>());
};

impl RawAttr {
    #[inline(always)]
    pub fn new(name: Symbol, source: u8, value: CellRef) -> Self {
        assert!(name.0 >> (u32::BITS - SOURCE_BITS) == 0, "no such name");
        Self {
            key: name.0 << SOURCE_BITS | u32::from(source),
            value,
        }
    }

    #[inline(always)]
    pub fn name(&self) -> Symbol {
        Symbol(self.key >> SOURCE_BITS)
    }

    #[inline(always)]
    fn source(&self) -> usize {
        (self.key & ((1 << SOURCE_BITS) - 1)) as usize
    }

    #[inline(always)]
    fn with_source(self, source: u8) -> Self {
        Self {
            key: self.key >> SOURCE_BITS << SOURCE_BITS | u32::from(source),
            ..self
        }
    }
}

/// The attribute called `name` among `attrs`, which are those of one block.
#[inline]
pub(crate) fn find(attrs: &[RawAttr], name: Symbol) -> Option<&RawAttr> {
    if name <= sym::TYPE {
        // These few names have the lowest numbers, so they come first.
        attrs
            .iter()
            .take_while(|attr| attr.name() <= name)
            .find(|attr| attr.name() == name)
    } else if attrs.len() <= 8 {
        attrs.iter().find(|attr| attr.name() == name)
    } else {
        // Below the key of this name with any source.
        let key = name.0 << SOURCE_BITS;
        attrs
            .get(attrs.partition_point(|attr| attr.key < key))
            .filter(|attr| attr.name() == name)
    }
}

/// Where an attribute is, for finding its source later; or the name of one that is
/// missing. Good until something is collected.
#[derive(Clone, Copy)]
pub(crate) struct AttrPlace {
    key: u32,
    block: Option<Compressed<RawBindings>>,
}

impl AttrPlace {
    #[inline]
    pub fn new(attr: &RawAttr, block: NonNull<RawBindings>) -> Self {
        Self {
            key: attr.key,
            block: Some(Compressed::new(block)),
        }
    }

    pub const fn missing(name: Symbol) -> Self {
        Self {
            key: name.0 << SOURCE_BITS,
            block: None,
        }
    }

    #[inline(always)]
    pub fn name(self) -> Symbol {
        Symbol(self.key >> SOURCE_BITS)
    }

    /// The attribute's position.
    ///
    /// # Safety
    /// Nothing has moved, freed or changed the block since this was made.
    pub unsafe fn pos(self) -> SrcPos {
        let Some(block) = self.block else {
            return SrcPos::NONE;
        };
        // SAFETY: as the caller promises.
        let sources = unsafe { Attributes::new(block.get()) }.sources;
        let index = (self.key & ((1 << SOURCE_BITS) - 1)) as usize;
        SrcPos::new(sources.get(index), self.name())
    }
}

/// Bytes of a block that has `listed` sources after its attributes.
pub(crate) fn block_bytes(len: usize, listed: usize) -> Result<usize> {
    let attrs = len.checked_mul(size_of::<RawAttr>());
    attrs
        .and_then(|bytes| bytes.checked_add(FLAT_ATTRS_OFFSET + listed * size_of::<Source>()))
        // Every allocation is rounded up to 8 bytes anyway. Saying so gives the
        // small sets sizes that the collector copies without calling memcpy.
        .and_then(|bytes| bytes.checked_next_multiple_of(compressed::ALIGNMENT))
        .ok_or(Error::AllocationTooLarge)
}

/// Where the attributes of a block are.
///
/// # Safety
/// `block` has room for its header.
#[inline(always)]
pub(crate) unsafe fn attrs_start(block: NonNull<RawBindings>) -> NonNull<RawAttr> {
    // SAFETY: as the caller promises.
    unsafe { block.cast::<u8>().add(FLAT_ATTRS_OFFSET).cast() }
}

/// The attributes of a block, for the collector to change.
///
/// # Safety
/// The header of `block` is initialized.
#[inline(always)]
pub(crate) unsafe fn attrs_of(block: NonNull<RawBindings>) -> (NonNull<RawAttr>, usize) {
    // SAFETY: as the caller promises.
    unsafe { (attrs_start(block), block.read().len as usize) }
}

/// A block of attributes, borrowed from the heap.
#[derive(Clone, Copy)]
pub(crate) struct Attributes<'v> {
    pub attrs: &'v [RawAttr],
    pub sources: Sources<'v>,
}

impl<'v> Attributes<'v> {
    pub const EMPTY: Self = Self {
        attrs: &[],
        sources: Sources {
            pos: Source::NONE,
            list: NonNull::dangling(),
            borrow: PhantomData,
        },
    };

    /// # Safety
    /// `block` is an initialized flat set or leaf, which nothing moves, frees or
    /// writes to for as long as `'v`.
    #[inline(always)]
    pub unsafe fn new(block: NonNull<RawBindings>) -> Self {
        // SAFETY: the header tells how many attributes follow it, and the sources
        // are after those. (The list may be empty, but its start is in the block or
        // at its end.)
        unsafe {
            let RawBindings { pos, len } = block.read();
            let attrs = attrs_start(block);
            let len = len as usize;
            Self {
                attrs: std::slice::from_raw_parts(attrs.as_ptr(), len),
                sources: Sources {
                    pos,
                    list: attrs.add(len).cast(),
                    borrow: PhantomData,
                },
            }
        }
    }

    /// The position of the set, if this is a flat one.
    pub fn own_pos(self) -> Source {
        let Sources { pos, list, .. } = self.sources;
        match pos.listed() {
            // SAFETY: the set's own position comes after its attributes' sources.
            Some((sources, true)) => unsafe { list.add(sources).read() },
            Some((_, false)) => Source::NONE,
            None => pos.of_set(),
        }
    }
}

/// Where the attributes of a block come from.
#[derive(Clone, Copy)]
pub(crate) struct Sources<'v> {
    /// [`RawBindings::pos`] of the block.
    pos: Source,
    list: NonNull<Source>,
    borrow: PhantomData<&'v Source>,
}

impl Sources<'_> {
    /// The source of an attribute of this block.
    #[inline(always)]
    pub fn of(self, attr: &RawAttr) -> Source {
        self.get(attr.source())
    }

    #[inline(always)]
    fn get(self, index: usize) -> Source {
        if self.pos.is_list() {
            debug_assert!(index < self.pos.listed().expect("a list").0);
            // SAFETY: the attributes of a block have valid indices into its list.
            unsafe { self.list.add(index).read() }
        } else {
            self.pos.of_attributes()
        }
    }

    /// Whether the attributes of this block have different sources.
    #[inline(always)]
    fn differ(self) -> bool {
        self.pos.is_list()
    }

    /// At most this many attributes' sources.
    pub fn len(self) -> usize {
        self.pos.listed().map_or(1, |(sources, _)| sources)
    }
}

/// The sources of a block that is being made, each once. There is room for as many
/// as a block has attributes.
#[derive(Default)]
pub(crate) struct SourceList(SmallVec<[Source; FLAT_MAX]>);

impl SourceList {
    /// The number of `source` in the block.
    #[inline]
    pub fn number(&mut self, source: Source) -> u8 {
        // Neighbours tend to come from the same place.
        let index = self.0.iter().rposition(|&other| other == source);
        let index = index.unwrap_or_else(|| {
            self.0.push(source);
            self.0.len() - 1
        });
        u8::try_from(index).expect("a block has fewer attributes than this")
    }

    /// What the header of the block says, given the set's own position.
    pub fn header(&self, own: Source) -> Source {
        match *self.0.as_slice() {
            // A literal set has its own position and is where its attributes come
            // from, both in one.
            [] if own.of_set() == own => own,
            [only] if own.is_none() => only,
            [only] if own.of_set() == own && own.of_attributes() == only => own,
            _ => Source::list(self.0.len(), own.is_some()),
        }
    }

    /// Writes the header of a block and, after its `len` attributes, its list.
    ///
    /// # Safety
    /// `block` has room for `block_bytes(len, self.header(own).entries_after())`,
    /// and nobody else has a reference to it.
    pub unsafe fn finish(&self, block: NonNull<RawBindings>, len: usize, own: Source) {
        let pos = self.header(own);
        // SAFETY: as the caller promises.
        unsafe {
            block.write(RawBindings {
                pos,
                len: len as u32,
            });
            if let Some((sources, with_own)) = pos.listed() {
                let list = attrs_start(block).add(len).cast::<Source>();
                for (index, &source) in self.0.iter().enumerate() {
                    list.add(index).write(source);
                }
                if with_own {
                    list.add(sources).write(own);
                }
            }
        }
    }
}

/// How the sources of a block that is being copied from are numbered in the one that
/// is being written.
pub(crate) struct Renumbering([u8; FLAT_MAX]);

impl Renumbering {
    const UNKNOWN: u8 = u8::MAX;

    pub fn new() -> Self {
        Self([Self::UNKNOWN; FLAT_MAX])
    }

    /// To be called when either block is done with.
    #[inline]
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

/// Writes a block of attributes that come from other blocks, in the order of their
/// names. Only the sources of attributes that are copied get into its list, so lists
/// do not grow from one `//` to the next.
pub(crate) struct BlockWriter {
    block: NonNull<RawBindings>,
    len: usize,
    /// The bytes that are left for attributes if the next has a new source. Below
    /// zero if there is not even room for that source.
    room: isize,
    bytes: usize,
    sources: SourceList,
}

impl BlockWriter {
    /// # Safety
    /// `block` has room for `bytes`, a multiple of 8, and is the writer's alone until
    /// it finishes.
    pub unsafe fn new(block: NonNull<u8>, bytes: usize) -> Self {
        Self {
            block: block.cast(),
            len: 0,
            room: bytes as isize - (FLAT_ATTRS_OFFSET + size_of::<Source>()) as isize,
            bytes,
            sources: SourceList::default(),
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether another attribute may not fit.
    #[inline(always)]
    pub fn is_full(&self) -> bool {
        self.room < size_of::<RawAttr>() as isize
    }

    /// The number here of the source that is number `old` in the block that
    /// `sources` and `numbers` are for.
    #[inline(always)]
    fn renumber(&mut self, old: usize, sources: Sources<'_>, numbers: &mut Renumbering) -> u8 {
        let new = numbers.0[old];
        if new != Renumbering::UNKNOWN {
            return new;
        }
        let before = self.sources.0.len();
        let new = self.sources.number(sources.get(old));
        numbers.0[old] = new;
        self.room -= ((self.sources.0.len() - before) * size_of::<Source>()) as isize;
        new
    }

    /// Copies an attribute of the block that `sources` and `numbers` are for.
    #[inline(always)]
    pub fn push(&mut self, attr: &RawAttr, sources: Sources<'_>, numbers: &mut Renumbering) {
        assert!(!self.is_full(), "no room for another attribute");
        let number = self.renumber(attr.source(), sources, numbers);
        // SAFETY: not full, so in the room this writer was given.
        unsafe {
            attrs_start(self.block)
                .add(self.len)
                .write(attr.with_source(number));
        }
        self.len += 1;
        self.room -= size_of::<RawAttr>() as isize;
    }

    /// Copies the first of `attrs`, as many as fit, and returns how many. They are
    /// attributes of the block that `sources` and `numbers` are for.
    pub fn copy(
        &mut self,
        attrs: &[RawAttr],
        sources: Sources<'_>,
        numbers: &mut Renumbering,
    ) -> usize {
        if attrs.is_empty() || self.is_full() {
            return 0;
        }
        if sources.differ() {
            let mut copied = 0;
            while copied < attrs.len() && !self.is_full() {
                self.push(&attrs[copied], sources, numbers);
                copied += 1;
            }
            return copied;
        }
        // All have the same source, and there is room for the first one in any case.
        let number = self.renumber(0, sources, numbers);
        let room = (self.room / size_of::<RawAttr>() as isize).max(1) as usize;
        let attrs = &attrs[..attrs.len().min(room)];
        // SAFETY: in the room this writer was given, as just computed.
        let to = unsafe { attrs_start(self.block).add(self.len) };
        for (index, attr) in attrs.iter().enumerate() {
            debug_assert!(attr.source() == 0, "the only source of its block");
            // SAFETY: as above.
            unsafe { to.add(index).write(attr.with_source(number)) };
        }
        self.len += attrs.len();
        self.room -= size_of_val(attrs) as isize;
        attrs.len()
    }

    /// Completes the block, of a set or leaf that has no position, and returns its
    /// size.
    pub fn finish(self) -> Result<usize> {
        let listed = self.sources.header(Source::NONE).entries_after();
        let bytes = block_bytes(self.len, listed)?;
        assert!(bytes <= self.bytes, "the limit leaves room for the sources");
        // SAFETY: the room this writer was given is large enough.
        unsafe { self.sources.finish(self.block, self.len, Source::NONE) };
        Ok(bytes)
    }
}

/// A node of a large set: the header of a leaf or of an inner node.
#[repr(transparent)]
#[derive(Debug)]
pub(crate) struct RawNode(RawBindings);

/// What a [`RawNode`] is: at least one attribute, or at least one child.
#[derive(Clone, Copy)]
pub(crate) enum NodeView<'v> {
    Leaf(Attributes<'v>),
    Inner {
        children: &'v [NodeRef],
        /// The first name in each child.
        firsts: &'v [Symbol],
    },
}

pub(crate) fn inner_bytes(children: usize) -> usize {
    size_of::<RawBindings>() + children * (size_of::<Symbol>() + size_of::<NodeRef>())
}

/// The two arrays of an inner node with `len` children.
#[inline(always)]
unsafe fn inner_arrays(node: NonNull<RawNode>, len: usize) -> (NonNull<Symbol>, NonNull<NodeRef>) {
    // SAFETY: the caller's node has room for the header and both arrays.
    unsafe {
        let firsts = node.cast::<RawBindings>().add(1).cast::<Symbol>();
        (firsts, firsts.add(len).cast())
    }
}

/// Where the collector finds the children of a node, if it is an inner one.
///
/// # Safety
/// `node` is initialized.
#[inline(always)]
pub(crate) unsafe fn children_of(node: NonNull<RawNode>) -> (NonNull<NodeRef>, usize) {
    // SAFETY: as the caller promises.
    unsafe {
        let len = node.cast::<RawBindings>().read().len;
        debug_assert!(len & INNER != 0, "a leaf has no children");
        let len = (len & !INNER) as usize;
        (inner_arrays(node, len).1, len)
    }
}

/// # Safety
/// `node` is initialized, and nothing moves, frees or writes to it or what is below
/// it for as long as `'v`.
#[inline(always)]
pub(crate) unsafe fn view_node<'v>(node: NonNull<RawNode>) -> NodeView<'v> {
    // SAFETY: as the caller promises. Both kinds of node start with a header.
    unsafe {
        let len = node.cast::<RawBindings>().read().len;
        if len & INNER == 0 {
            return NodeView::Leaf(Attributes::new(node.cast()));
        }
        let len = (len & !INNER) as usize;
        let (firsts, children) = inner_arrays(node, len);
        NodeView::Inner {
            children: std::slice::from_raw_parts(children.as_ptr(), len),
            firsts: std::slice::from_raw_parts(firsts.as_ptr(), len),
        }
    }
}

/// The lowest name in a node.
///
/// # Safety
/// As for [`view_node`], during the call.
pub(crate) unsafe fn first_name(node: NonNull<RawNode>) -> Symbol {
    // SAFETY: as the caller promises.
    match unsafe { view_node(node) } {
        NodeView::Leaf(Attributes { attrs, .. }) => attrs[0].name(),
        NodeView::Inner { firsts, .. } => firsts[0],
    }
}

/// Writes an inner node.
///
/// # Safety
/// `node` has room for `inner_bytes(children.len())`, and the children are
/// initialized.
pub(crate) unsafe fn write_inner(node: NonNull<RawNode>, children: &[NodeRef]) {
    let len = children.len();
    assert!((1..=INNER_MAX).contains(&len), "children of a node");
    // SAFETY: as the caller promises.
    unsafe {
        node.cast::<RawBindings>().write(RawBindings {
            pos: Source::NONE,
            len: INNER | len as u32,
        });
        let (firsts, edges) = inner_arrays(node, len);
        for (index, child) in children.iter().enumerate() {
            firsts.add(index).write(first_name(child.get()));
            edges.add(index).write(*child);
        }
    }
}
