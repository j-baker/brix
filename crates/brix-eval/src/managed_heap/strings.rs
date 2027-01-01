//! Strings, their contexts, and paths.
//!
//! A string is one object, which holds its text:
//!
//! ```text
//!   0        4         8
//! +--------+---------+---------------------------+
//! | length | context | text, padded with zeros   |
//! +--------+---------+---------------------------+
//! ```
//!
//! If the top bit of the length is set, the text is *outside*, and the string
//! says where:
//!
//! ```text
//!   0        4         8       12
//! +--------+---------+-------+--------+
//! | length | context | owner | offset |
//! +--------+---------+-------+--------+
//! ```
//!
//! The owner is a byte block, which equal large strings share (`shared_bytes`),
//! or a string with its text inside, for a longer substring of that. It never is
//! a string whose text is outside too: a substring of one refers to the same
//! owner, so a text is always one step away.
//!
//! [`RawStr::text`] finds the text of both forms without a branch. All it reads
//! are the string's first 16 bytes, which every string has and which are in one
//! cache line with the beginning of a text that is inside.
//!
//! A context is an object too, because strings share contexts: a count and that
//! many [`ContextItem`]s. An empty one is no object but the absence of one.

use std::mem::{align_of, offset_of, size_of};
use std::ops::Range;
use std::ptr::{addr_of_mut, null_mut, NonNull};

use brix_gc::compressed::{Compressed, ALIGNMENT};
use brix_gc::raw::Tracer;
use brix_gc::{Error, Result};
use brix_store::AccessorId;
use smallvec::SmallVec;

use super::heap_layout::{RawSlice, RawValue, TraceField, BYTES, CONTEXTS, PATH, STRING};
use super::shared_bytes::{self, SharedBytes, MIN_SHARED_BYTES};
use super::*;
use crate::context_table::ContextItem;
use crate::value::GlobalNode;

/// A pointer to a context in four bytes, as strings store it.
pub(crate) type ContextRef = Compressed<RawContext>;

/// A substring of at most this many bytes is a copy. A longer one refers to the
/// text it is part of, which takes 16 bytes but keeps all of that text alive.
/// The limit also bounds the time a program spends that takes a string apart one
/// character at a time.
const MAX_COPIED_SUBSTRING: usize = 32;

/// Set in [`RawStr::head`] if the text is outside.
const OUTSIDE: u32 = 1 << 31;

/// The most bytes that a string can have.
const MAX_LENGTH: usize = (OUTSIDE - 1) as usize;

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub(crate) struct RawStr {
    /// The length, and [`OUTSIDE`].
    head: u32,
    pub context: Option<ContextRef>,
    /// Only meaningful if the text is outside. Otherwise these are the text's
    /// first bytes.
    place: RawPlace,
}

/// Where a text is that is outside its string. Every eight bytes are a valid
/// value of this type, so that one can also be read from the middle of a text.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct RawPlace {
    /// The start of a BYTES object, or of a STRING that has its text inside.
    owner: Option<Compressed<u8>>,
    offset: u32,
}

const TEXT_OFFSET: usize = offset_of!(RawStr, place);

/// The number of [`ContextItem`]s that follow. Never zero.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct RawContext {
    len: u32,
}

/// A path, which always has its text inside: `len` bytes, from `text` on and
/// past the end of this header.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub(crate) struct RawPath {
    accessor: AccessorId,
    len: u32,
    /// The literal this path was made from, or [`DEAD_SLOT_NODE`], which is the
    /// node of no literal.
    literal: GlobalNode,
    text: [u8; 4],
}

const PATH_TEXT_OFFSET: usize = offset_of!(RawPath, text);

const _: () = {
    assert!(size_of::<RawStr>() == 16 && align_of::<RawStr>() == ALIGNMENT);
    assert!(TEXT_OFFSET == 8 && size_of::<RawPlace>() == 8);
    assert!(size_of::<RawPath>() == 16 && align_of::<RawPath>() == ALIGNMENT);
    assert!(PATH_TEXT_OFFSET == 12);
    assert!(size_of::<RawContext>() == 4 && align_of::<ContextItem>() == 4);
};

/// The size of an object with a text of `len` bytes from `offset` on. It is at
/// least 16, which is what reading a string or a path takes, and a multiple of 8,
/// which objects are rounded up to anyway: the collector copies the small sizes
/// without calling memcpy.
fn text_object_bytes(offset: usize, len: usize) -> Result<usize> {
    offset
        .checked_add(len)
        .and_then(|bytes| bytes.checked_next_multiple_of(ALIGNMENT))
        .map(|bytes| bytes.max(16))
        .ok_or(Error::AllocationTooLarge)
}

/// Zero the last word of an object that is about to get a text of `len` bytes from
/// `offset` on, so that no byte behind the text stays uninitialized. This comes
/// before everything else is written: the word can also contain the end of the
/// header.
///
/// # Safety
/// `object` must have `text_object_bytes(offset, len)` bytes, and nothing else may
/// use them.
#[inline(always)]
unsafe fn zero_padding(object: NonNull<u8>, offset: usize, len: usize) {
    let end = (offset + len).next_multiple_of(ALIGNMENT).max(16);
    // SAFETY: the last word of the object, whose size is a multiple of 8.
    unsafe { object.add(end - ALIGNMENT).cast::<u64>().write(0) };
}

fn checked_length(len: usize) -> Result<u32> {
    if len > MAX_LENGTH {
        return Err(Error::AllocationTooLarge);
    }
    Ok(len as u32)
}

impl RawPlace {
    /// `owner` must be the start of an object of the heap.
    pub fn new(owner: NonNull<u8>, offset: u32) -> Self {
        Self {
            owner: Some(Compressed::new(owner)),
            offset,
        }
    }
}

impl RawStr {
    /// A string with a text of `len` bytes that is in another object.
    pub fn outside(context: Option<ContextRef>, place: RawPlace, len: u32) -> Self {
        debug_assert!(len & OUTSIDE == 0 && place.owner.is_some());
        Self {
            head: OUTSIDE | len,
            context,
            place,
        }
    }

    /// The size of a string that has a text of `len` bytes inside.
    pub fn bytes_with_text_inside(len: usize) -> Result<usize> {
        text_object_bytes(TEXT_OFFSET, len)
    }

    /// # Safety
    /// `string` must be a new object of `bytes_with_text_inside(len)` bytes, and
    /// `fill` must initialize `len` bytes from the pointer it is given.
    #[inline(always)]
    pub unsafe fn write_inside(
        string: NonNull<Self>,
        context: Option<ContextRef>,
        len: usize,
        fill: impl FnOnce(NonNull<u8>),
    ) {
        debug_assert!(len <= MAX_LENGTH);
        // SAFETY: the caller's object is at least as large as Self. The fields
        // are written one by one, as the last one is part of the text.
        unsafe {
            zero_padding(string.cast(), TEXT_OFFSET, len);
            addr_of_mut!((*string.as_ptr()).head).write(len as u32);
            addr_of_mut!((*string.as_ptr()).context).write(context);
            fill(string.cast::<u8>().add(TEXT_OFFSET));
        }
    }

    /// The string's text. Which form it has is decided without a branch, and
    /// without reading anything but the string.
    ///
    /// # Safety
    /// `string` must be an initialized string, and the text must not be used
    /// after a collection.
    #[inline(always)]
    pub unsafe fn text(string: NonNull<Self>) -> RawSlice<u8> {
        // SAFETY: every string has these 16 bytes. RawPlace has no invalid values.
        let Self { head, place, .. } = unsafe { string.read() };
        // SAFETY: every string is longer than this offset.
        let inside = unsafe { string.cast::<u8>().add(TEXT_OFFSET) }.as_ptr();
        let owner = place.owner.map_or(null_mut(), |owner| owner.get().as_ptr());
        // Meaningless, but harmless, if the text is inside.
        let outside = owner.wrapping_add(place.offset as usize);
        // Both are there already, so this compiles to a conditional move.
        let pointer = if head & OUTSIDE == 0 { inside } else { outside };
        RawSlice {
            // SAFETY: an outside text has an owner, and is within it.
            ptr: unsafe { NonNull::new_unchecked(pointer) },
            len: (head & !OUTSIDE) as usize,
        }
    }

    /// Where another string would find the text from `start` on.
    ///
    /// # Safety
    /// `string` must be an initialized string with more than `start` bytes.
    unsafe fn place(string: NonNull<Self>, start: usize) -> RawPlace {
        // SAFETY: as in `text`.
        let Self { head, place, .. } = unsafe { string.read() };
        if head & OUTSIDE == 0 {
            RawPlace::new(string.cast(), (TEXT_OFFSET + start) as u32)
        } else {
            RawPlace {
                owner: place.owner,
                // No overflow: the end of every text in a block is at most at
                // MAX_LENGTH.
                offset: place.offset + start as u32,
            }
        }
    }
}

impl RawContext {
    pub fn bytes(len: usize) -> Result<usize> {
        text_object_bytes(size_of::<Self>(), array_bytes::<ContextItem>(len)?)
    }

    /// # Safety
    /// A context must be initialized, and must not be used after a collection.
    #[inline(always)]
    pub unsafe fn items<'v>(context: Option<ContextRef>) -> &'v [ContextItem] {
        let Some(context) = context else {
            return &[];
        };
        let context = context.get();
        // SAFETY: `len` initialized items follow the header.
        unsafe {
            std::slice::from_raw_parts(context.add(1).cast().as_ptr(), context.read().len as usize)
        }
    }

    /// # Safety
    /// `context` must be a new object of `bytes(items.len())` bytes.
    pub unsafe fn write(context: NonNull<Self>, items: &[ContextItem]) -> ContextRef {
        debug_assert!(!items.is_empty());
        // SAFETY: the object has room for the header and these items, and a new
        // one cannot overlap them.
        unsafe {
            context.write(Self {
                len: items.len() as u32,
            });
            std::ptr::copy_nonoverlapping(
                items.as_ptr(),
                context.add(1).cast().as_ptr(),
                items.len(),
            );
        }
        Compressed::new(context)
    }
}

impl RawPath {
    pub fn bytes(len: usize) -> Result<usize> {
        text_object_bytes(PATH_TEXT_OFFSET, len)
    }

    /// # Safety
    /// `path` must be a new object of `bytes(text.len())` bytes.
    pub unsafe fn write(path: NonNull<Self>, accessor: AccessorId, text: &[u8]) {
        // SAFETY: the object has room for both, and a new one cannot overlap the
        // text. The text comes last, as its first bytes are a field of the header.
        unsafe {
            zero_padding(path.cast(), PATH_TEXT_OFFSET, text.len());
            path.write(Self {
                accessor,
                len: text.len() as u32,
                literal: DEAD_SLOT_NODE,
                text: [0; 4],
            });
            let copy = path.cast::<u8>().add(PATH_TEXT_OFFSET);
            std::ptr::copy_nonoverlapping(text.as_ptr(), copy.as_ptr(), text.len());
        }
    }

    /// # Safety
    /// As for [`RawStr::text`].
    #[inline(always)]
    pub unsafe fn text<'v>(path: NonNull<Self>) -> &'v [u8] {
        // SAFETY: `len` bytes follow, from this offset on.
        unsafe {
            std::slice::from_raw_parts(
                path.cast::<u8>().add(PATH_TEXT_OFFSET).as_ptr(),
                path.as_ref().len as usize,
            )
        }
    }
}

macro_rules! trace_optional_reference {
    ($($ty:ty),+) => {$(
        impl TraceField for Option<$ty> {
            #[inline(always)]
            unsafe fn trace_field(slot: *mut Self, tracer: &mut Tracer<'_>) {
                // SAFETY: an initialized optional edge to the start of an object.
                // The kind is looked up, as both have a variable size.
                unsafe {
                    if let Some(target) = slot.read() {
                        slot.write(Some(tracer.relocate_compressed_any(target)));
                    }
                }
            }
        }
    )+};
}
trace_optional_reference!(ContextRef, Compressed<u8>);

/// Writes nothing to a string that refers to no other object, as most do.
pub(super) unsafe fn trace_string(object: NonNull<u8>, _: usize, tracer: &mut Tracer<'_>) {
    let string = object.cast::<RawStr>().as_ptr();
    // SAFETY: an initialized string, each field of which is visited at most once.
    // The patterns have no `..`, so that a new field has to be traced here.
    unsafe {
        let RawStr {
            head,
            context: _,
            place: RawPlace {
                owner: _,
                offset: _,
            },
        } = string.read();
        TraceField::trace_field(addr_of_mut!((*string).context), tracer);
        // The eight bytes of text that are here otherwise are not an edge, even
        // if they look like one.
        if head & OUTSIDE != 0 {
            TraceField::trace_field(addr_of_mut!((*string).place.owner), tracer);
        }
    }
}

/// A context holds the numbers of paths (see `context_table`), and a path holds
/// numbers and text.
pub(super) fn trace_nothing(_: NonNull<u8>, _: usize, _: &mut Tracer<'_>) {
    #[allow(unused)]
    fn exhaustive(RawContext { len: _ }: RawContext, path: RawPath) {
        let RawPath {
            accessor: _,
            len: _,
            literal: _,
            text: _,
        } = path;
    }
}

impl<'h> Heap<'h> {
    /// Allocate after the collection, if any, of an operation that builds several
    /// objects. Never collects.
    ///
    /// # Safety
    /// The object must be initialized before the next allocation. If more follow,
    /// it stays unreachable until the operation is done, and no collection may
    /// run until then.
    unsafe fn allocate_uncollected(&mut self, kind: usize, bytes: usize) -> Result<NonNull<u8>> {
        #[cfg(test)]
        concat_allocation_checkpoint()?;
        // SAFETY: forwarded caller contract.
        unsafe {
            match self.raw.try_allocate(kind, bytes) {
                Some(pointer) => Ok(pointer),
                None => self.raw.allocate_slow(kind, bytes),
            }
        }
    }

    pub fn string<'r>(&mut self, roots: &Roots<'r, 'h>, bytes: &[u8]) -> Result<ValueRoot<'r, 'h>> {
        self.string_with_context(roots, bytes, roots.empty_context())
    }

    pub fn string_with_context<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        bytes: &[u8],
        context: ContextRoot<'_, 'h>,
    ) -> Result<ValueRoot<'r, 'h>> {
        if bytes.len() >= MIN_SHARED_BYTES {
            let block = self.large_bytes(roots, bytes)?;
            return self.string_from_bytes(roots, block, context);
        }
        let empty = bytes.is_empty() && context.raw.read().is_none();
        if empty {
            if let Some(value) = &self.empty_string {
                return Ok(roots.copy(value.root()));
            }
        }
        let size = RawStr::bytes_with_text_inside(bytes.len())?;
        let pointer = self.reserve(STRING, size)?.cast::<RawStr>();
        // SAFETY: a new object of this size, which cannot overlap `bytes`. The
        // context is read after the reservation, which may have moved it.
        unsafe {
            RawStr::write_inside(pointer, context.raw.read(), bytes.len(), |text| {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), text.as_ptr(), bytes.len());
            });
        }
        let value = roots.push::<ValueKind>(RawValue::String(pointer));
        if empty {
            self.empty_string = Some(self.persist(value));
        }
        Ok(value)
    }

    /// A string that refers to an existing byte block.
    pub fn string_from_bytes<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        bytes: BytesRoot<'_, 'h>,
        context: ContextRoot<'_, 'h>,
    ) -> Result<ValueRoot<'r, 'h>> {
        let len = bytes.raw.read().len;
        if len == 0 {
            return self.string_with_context(roots, b"", context);
        }
        let len = checked_length(len)?;
        let pointer = self.reserve(STRING, size_of::<RawStr>())?.cast::<RawStr>();
        // SAFETY: a new object of this size. Both roots are read after the
        // reservation, which may have moved what they refer to.
        unsafe {
            let place = RawPlace::new(bytes.raw.read().ptr, 0);
            pointer.write(RawStr::outside(context.raw.read(), place, len));
        }
        Ok(roots.push::<ValueKind>(RawValue::String(pointer)))
    }

    /// A block with these contents, which are long enough to share an equal one.
    #[inline(never)]
    fn large_bytes<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        bytes: &[u8],
    ) -> Result<BytesRoot<'r, 'h>> {
        // No string could have them. Say so before copying them.
        checked_length(bytes.len())?;
        let hash = shared_bytes::hash([bytes]);
        if let Some(block) = self.with_shared_bytes(|table| table.candidate(hash)) {
            // SAFETY: nothing has collected since the table gave this block.
            if unsafe { shared_bytes::same_bytes(block, [bytes]) } {
                return Ok(roots.push::<BytesKind>(block));
            }
        }
        let pointer = self.reserve(BYTES, bytes.len())?;
        // SAFETY: the reservation has room for exactly these bytes, and a fresh
        // block cannot overlap the caller's.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.as_ptr(), bytes.len()) };
        let block = RawSlice::new(pointer, bytes.len());
        self.with_shared_bytes(|table| table.insert(hash, block));
        Ok(roots.push::<BytesKind>(block))
    }

    /// Use the table of large byte blocks. `use_table` must only look up or
    /// insert: the parallel build holds the lock for as long as it runs, and a
    /// worker that reached a safepoint with the lock would block the collector.
    /// The lock also orders a block's bytes, which are written before its entry
    /// is inserted, before any read by a worker that finds the entry.
    pub(super) fn with_shared_bytes<R>(
        &mut self,
        use_table: impl FnOnce(&mut SharedBytes) -> R,
    ) -> R {
        #[cfg(not(brix_parallel))]
        let table = &mut self.shared_bytes;
        #[cfg(brix_parallel)]
        let mut guard = self
            .shared
            .shared_bytes
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        #[cfg(brix_parallel)]
        let table = &mut *guard;
        use_table(table)
    }

    /// Copy rooted string parts directly into one final byte allocation. Every
    /// source is reread after reserve, which may relocate the entire input graph.
    pub fn concat_string_bytes<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        parts: &[ValueRoot<'_, 'h>],
    ) -> Result<BytesRoot<'r, 'h>> {
        let total = self.concat_byte_length(parts)?;
        if total == 0 {
            return Ok(roots.push::<BytesKind>(RawSlice::empty()));
        }
        let pointer = self.reserve(BYTES, total)?;
        unsafe { self.fill_concat_bytes(parts, pointer) };
        Ok(roots.push::<BytesKind>(RawSlice::new(pointer, total)))
    }

    fn concat_byte_length(&self, parts: &[ValueRoot<'_, 'h>]) -> Result<usize> {
        let mut total = 0usize;
        for &part in parts {
            let ValueView::String(string) = self.view(part) else {
                return Err(Error::InvalidRange);
            };
            total = total
                .checked_add(string.bytes().len())
                .ok_or(Error::AllocationTooLarge)?;
        }
        Ok(total)
    }

    /// The bytes of a part `concat_byte_length` has validated.
    fn concat_part<'v>(&'v self, part: ValueRoot<'_, 'h>) -> &'v [u8] {
        let ValueView::String(string) = self.view(part) else {
            unreachable!("validated string part")
        };
        string.bytes()
    }

    fn concat_hash(&self, parts: &[ValueRoot<'_, 'h>]) -> u64 {
        shared_bytes::hash(parts.iter().map(|&part| self.concat_part(part)))
    }

    /// An existing block that holds exactly the concatenation of the parts.
    /// The caller must root or publish it before anything that can collect.
    fn find_concatenated(
        &mut self,
        hash: u64,
        parts: &[ValueRoot<'_, 'h>],
    ) -> Option<RawSlice<u8>> {
        let block = self.with_shared_bytes(|table| table.candidate(hash))?;
        let parts = parts.iter().map(|&part| self.concat_part(part));
        // SAFETY: nothing has collected since the table gave this block.
        unsafe { shared_bytes::same_bytes(block, parts) }.then_some(block)
    }

    /// The block of a concatenation that is long enough to share an equal one.
    ///
    /// # Safety
    /// `total` must be the length of the validated parts. As for
    /// `allocate_uncollected`, no collection may occur before the block is rooted
    /// or published: one found in the table may have no other reference left.
    unsafe fn concatenated_block(
        &mut self,
        parts: &[ValueRoot<'_, 'h>],
        total: usize,
    ) -> Result<RawSlice<u8>> {
        let hash = self.concat_hash(parts);
        if let Some(block) = self.find_concatenated(hash, parts) {
            return Ok(block);
        }
        // SAFETY: forwarded caller contract; filled before anything else happens.
        let pointer = unsafe {
            let pointer = self.allocate_uncollected(BYTES, total)?;
            self.fill_concat_bytes(parts, pointer);
            pointer
        };
        let block = RawSlice::new(pointer, total);
        // If a later allocation fails, the entry names a filled block without an
        // owner, which the next collection removes.
        self.with_shared_bytes(|table| table.insert(hash, block));
        Ok(block)
    }

    // SAFETY: pointer must have room for the validated total byte length and
    // must not overlap any source. No collection occurs inside this helper.
    unsafe fn fill_concat_bytes(&self, parts: &[ValueRoot<'_, 'h>], pointer: NonNull<u8>) {
        let mut offset = 0;
        // No allocation or callback occurs until the bytes are initialized and
        // registered. Fresh output storage cannot overlap any source allocation.
        for &part in parts {
            let bytes = self.concat_part(part);
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    pointer.as_ptr().add(offset),
                    bytes.len(),
                );
            }
            offset += bytes.len();
        }
    }

    /// Build a concatenation with one collection boundary and one result root.
    /// All inputs remain rooted; each intermediate payload is fully initialized
    /// before the next allocation, and raw refill never invokes collection.
    pub fn concat_strings<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        parts: &[ValueRoot<'_, 'h>],
        segments: &[(ValueRoot<'_, 'h>, usize)],
    ) -> Result<ValueRoot<'r, 'h>> {
        let total = self.concat_byte_length(parts)?;
        let length = checked_length(total)?;
        let count = self.validate_context_segments(segments)?;
        let copies_context = count != 0 && self.common_context(segments).is_none();
        let empty = total == 0 && count == 0;
        if empty {
            if let Some(value) = &self.empty_string {
                return Ok(roots.copy(value.root()));
            }
        }
        let outside = total >= MIN_SHARED_BYTES;
        let string_bytes = if outside {
            size_of::<RawStr>()
        } else {
            RawStr::bytes_with_text_inside(total)?
        };
        let mut pending = self.raw.allocation_extent(STRING, string_bytes)?;
        let mut account = |kind, bytes| -> Result<()> {
            pending = pending
                .checked_add(self.raw.allocation_extent(kind, bytes)?)
                .ok_or(Error::AllocationTooLarge)?;
            Ok(())
        };
        if outside {
            account(BYTES, total)?;
        }
        if copies_context {
            account(CONTEXTS, RawContext::bytes(count)?)?;
        }
        self.make_room(pending)?;
        // From here until publication no call can collect. Everything is read from
        // the roots after the collection above, and each object is complete before
        // the next allocation, which may fail.
        // SAFETY: as just said. The fill writes the validated total.
        let pointer = unsafe {
            let block = if outside {
                Some(self.concatenated_block(parts, total)?)
            } else {
                None
            };
            let context = self.combine_contexts_uncollected(segments, count)?;
            let pointer = self
                .allocate_uncollected(STRING, string_bytes)?
                .cast::<RawStr>();
            match block {
                Some(block) => {
                    let place = RawPlace::new(block.ptr, 0);
                    pointer.write(RawStr::outside(context, place, length));
                }
                None => RawStr::write_inside(pointer, context, total, |text| {
                    self.fill_concat_bytes(parts, text)
                }),
            }
            pointer
        };
        let value = roots.push::<ValueKind>(RawValue::String(pointer));
        if empty {
            self.empty_string = Some(self.persist(value));
        }
        Ok(value)
    }

    pub fn bytes_view<'v>(&'v self, bytes: BytesRoot<'_, 'h>) -> &'v [u8] {
        unsafe { slice(bytes.raw.read()) }
    }

    pub fn context_view<'v>(&'v self, context: ContextRoot<'_, 'h>) -> &'v [ContextItem] {
        // SAFETY: the root is current, and the borrow of the heap excludes
        // collections.
        unsafe { RawContext::items(context.raw.read()) }
    }

    /// The context of a concatenation. Segments supply the output byte offset
    /// of each rooted string; context-only inputs (such as a separator retained
    /// for an empty list) can use offset zero. Callers that evaluate segments
    /// incrementally must also validate offsets before evaluating later
    /// segments, to preserve language error ordering.
    pub fn concat_string_contexts<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        segments: &[(ValueRoot<'_, 'h>, usize)],
    ) -> Result<ContextRoot<'r, 'h>> {
        let count = self.validate_context_segments(segments)?;
        if count != 0 && self.common_context(segments).is_none() {
            let pending = self
                .raw
                .allocation_extent(CONTEXTS, RawContext::bytes(count)?)?;
            self.make_room(pending)?;
        }
        let context = unsafe { self.combine_contexts_uncollected(segments, count)? };
        Ok(roots.push::<ContextKind>(context))
    }

    /// The context of every segment that has one, if they all refer to the same
    /// one. This is the usual case, `"${drv}/bin:${drv}/sbin"`, and the result
    /// can then refer to it as well. Not with lazy hashes, whose offsets differ
    /// from string to string.
    fn common_context(&self, segments: &[(ValueRoot<'_, 'h>, usize)]) -> Option<ContextRef> {
        let mut contexts = segments
            .iter()
            .filter_map(|&(value, _)| self.segment_context(value));
        let first = contexts.next()?;
        if !contexts.all(|context| context == first) {
            return None;
        }
        // SAFETY: a string that `self` keeps alive refers to it.
        let items = unsafe { RawContext::items(Some(first)) };
        // `contexts` accepts any order, but a concatenation's is always Nix's.
        // Lazy hashes come first in it.
        let shared = !items[0].is_lazy_hash() && self.context_table().is_canonical(items);
        shared.then_some(first)
    }

    fn segment_context(&self, segment: ValueRoot<'_, 'h>) -> Option<ContextRef> {
        let ValueView::String(string) = self.view(segment) else {
            unreachable!("validated string segment")
        };
        // SAFETY: the view borrows the heap, so the string is current.
        unsafe { string.pointer.as_ref().context }
    }

    // SAFETY: `count` must be the number of elements of the validated segments.
    // As for `allocate_contexts_uncollected`, no collection may occur before the
    // result is rooted or published.
    unsafe fn combine_contexts_uncollected(
        &mut self,
        segments: &[(ValueRoot<'_, 'h>, usize)],
        count: usize,
    ) -> Result<Option<ContextRef>> {
        if count == 0 {
            return Ok(None);
        }
        if let Some(context) = self.common_context(segments) {
            return Ok(Some(context));
        }
        let mut context = SmallVec::<[ContextItem; 4]>::new();
        context.try_reserve(count).map_err(|_| Error::OutOfMemory)?;
        self.fill_context_segments(segments, &mut context);
        unsafe { self.allocate_contexts_uncollected(&context) }
    }

    fn validate_context_segments(&self, segments: &[(ValueRoot<'_, 'h>, usize)]) -> Result<usize> {
        let mut count = 0usize;
        for &(value, prefix) in segments {
            let ValueView::String(string) = self.view(value) else {
                return Err(Error::InvalidRange);
            };
            let context = string.contexts();
            count = count
                .checked_add(context.len())
                .ok_or(Error::AllocationTooLarge)?;
            for entry in context {
                if let ContextItem::LazyHash { offset, .. } = entry {
                    u32::try_from(prefix)
                        .ok()
                        .and_then(|prefix| offset.checked_add(prefix))
                        .ok_or(Error::AllocationTooLarge)?;
                }
            }
        }
        Ok(count)
    }

    fn fill_context_segments(
        &self,
        segments: &[(ValueRoot<'_, 'h>, usize)],
        context: &mut SmallVec<[ContextItem; 4]>,
    ) {
        // All managed pointers are loaded after the only collection point, and
        // ordering the elements reads only the table of their numbers.
        for &(value, prefix) in segments {
            for &entry in unsafe { RawContext::items(self.segment_context(value)) } {
                context.push(match entry {
                    ContextItem::LazyHash { offset, tree } => ContextItem::LazyHash {
                        offset: offset + prefix as u32,
                        tree,
                    },
                    entry => entry,
                });
            }
        }
        self.context_table().sort(context);
        context.dedup();
    }

    // SAFETY: no collection may occur before the returned context is rooted or
    // published.
    unsafe fn allocate_contexts_uncollected(
        &mut self,
        context: &[ContextItem],
    ) -> Result<Option<ContextRef>> {
        if context.is_empty() {
            return Ok(None);
        }
        let bytes = RawContext::bytes(context.len())?;
        #[cfg(test)]
        if FAIL_SLOW_RESERVATION.get() {
            return Err(Error::OutOfMemory);
        }
        // SAFETY: initialized completely right away.
        let context_ref = unsafe {
            let pointer = self.allocate_uncollected(CONTEXTS, bytes)?;
            RawContext::write(pointer.cast(), context)
        };
        self.context_table.count_created(context.len());
        Ok(Some(context_ref))
    }

    /// Keeps the elements as they are given; `managed_builtins_strings::string`
    /// puts them in Nix's order first.
    pub fn contexts<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        context: &[ContextItem],
    ) -> Result<ContextRoot<'r, 'h>> {
        if context.is_empty() {
            return Ok(roots.empty_context());
        }
        let pointer = self.reserve(CONTEXTS, RawContext::bytes(context.len())?)?;
        // SAFETY: the reservation has room for exactly these elements.
        let context_ref = unsafe { RawContext::write(pointer.cast(), context) };
        self.context_table.count_created(context.len());
        Ok(roots.push::<ContextKind>(Some(context_ref)))
    }

    /// Shares the source's context, and its text unless the result is short.
    /// Lazy-hash offset adjustment remains the evaluator's string operation.
    pub fn substring<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        source: ValueRoot<'_, 'h>,
        range: Range<usize>,
    ) -> Result<ValueRoot<'r, 'h>> {
        let context = match self.view(source) {
            ValueView::String(string) => string.context_root(roots),
            _ => return Err(Error::InvalidRange),
        };
        self.substring_with_context(roots, source, range, context)
    }

    /// A part of `source` with a replacement context. Both are exact roots and
    /// are read again after the reservation, which can collect.
    pub fn substring_with_context<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        source: ValueRoot<'_, 'h>,
        range: Range<usize>,
        context: ContextRoot<'_, 'h>,
    ) -> Result<ValueRoot<'r, 'h>> {
        let len = match self.view(source) {
            ValueView::String(s) => s.bytes().len(),
            _ => return Err(Error::InvalidRange),
        };
        if range.start > range.end || range.end > len {
            return Err(Error::InvalidRange);
        }
        if range.is_empty() {
            return self.string_with_context(roots, b"", context);
        }
        let copied = range.len() <= MAX_COPIED_SUBSTRING;
        let size = if copied {
            RawStr::bytes_with_text_inside(range.len())?
        } else {
            size_of::<RawStr>()
        };
        let pointer = self.reserve(STRING, size)?.cast::<RawStr>();
        let RawValue::String(source) = source.raw.read() else {
            unreachable!("a collection does not change what a value is")
        };
        // SAFETY: a new object of the size that either form needs, and a source
        // that contains the checked range.
        unsafe {
            if copied {
                let text = &slice(RawStr::text(source))[range];
                RawStr::write_inside(pointer, context.raw.read(), text.len(), |copy| {
                    std::ptr::copy_nonoverlapping(text.as_ptr(), copy.as_ptr(), text.len());
                });
            } else {
                let place = RawStr::place(source, range.start);
                let len = range.len() as u32;
                pointer.write(RawStr::outside(context.raw.read(), place, len));
            }
        }
        Ok(roots.push::<ValueKind>(RawValue::String(pointer)))
    }

    pub fn path<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        accessor: AccessorId,
        path: &[u8],
    ) -> Result<ValueRoot<'r, 'h>> {
        checked_length(path.len())?;
        let pointer = self
            .reserve(PATH, RawPath::bytes(path.len())?)?
            .cast::<RawPath>();
        // SAFETY: a new object of this size.
        unsafe { RawPath::write(pointer, accessor, path) };
        Ok(roots.push::<ValueKind>(RawValue::Path(pointer)))
    }

    /// Associate a freshly imported path literal with permanent code metadata.
    pub fn set_path_literal(&mut self, value: ValueRoot<'_, 'h>, node: GlobalNode) {
        assert!(node != DEAD_SLOT_NODE, "the node of no literal");
        let RawValue::Path(pointer) = value.raw.read() else {
            panic!("path literal required")
        };
        // SAFETY: the root is current, and nobody else has the new path yet.
        unsafe { (*pointer.as_ptr()).literal = node };
    }
}

impl<'v, 'h> StringView<'v, 'h> {
    /// Inspect only context tags; ordinary path/derivation contexts do not
    /// affect string comparison and need no borrowed payload decoding.
    #[inline]
    pub(crate) fn has_lazy_hash(self) -> bool {
        self.contexts().iter().any(|context| context.is_lazy_hash())
    }
    #[inline]
    pub fn bytes(self) -> &'v [u8] {
        // SAFETY: the view borrows the heap, which excludes collections.
        unsafe { slice(RawStr::text(self.pointer)) }
    }
    pub fn context_root<'r>(self, roots: &Roots<'r, 'h>) -> ContextRoot<'r, 'h> {
        // SAFETY: as in `bytes`.
        roots.push::<ContextKind>(unsafe { self.pointer.as_ref().context })
    }
    pub fn root<'r>(self, roots: &Roots<'r, 'h>) -> ValueRoot<'r, 'h> {
        roots.push::<ValueKind>(RawValue::String(self.pointer))
    }
    /// In Nix's order, without duplicates.
    #[inline]
    pub fn contexts(self) -> &'v [ContextItem] {
        // SAFETY: as in `bytes`.
        unsafe { RawContext::items(self.pointer.as_ref().context) }
    }
}

impl<'v, 'h> PathView<'v, 'h> {
    pub fn literal(self) -> Option<GlobalNode> {
        // SAFETY: the view borrows the heap, which excludes collections.
        let node = unsafe { self.pointer.as_ref().literal };
        (node != DEAD_SLOT_NODE).then_some(node)
    }
    pub fn accessor(self) -> AccessorId {
        // SAFETY: as in `literal`.
        unsafe { self.pointer.as_ref().accessor }
    }
    pub fn bytes(self) -> &'v [u8] {
        // SAFETY: as in `literal`.
        unsafe { RawPath::text(self.pointer) }
    }
    pub fn root<'r>(self, roots: &Roots<'r, 'h>) -> ValueRoot<'r, 'h> {
        roots.push::<ValueKind>(RawValue::Path(self.pointer))
    }
}
