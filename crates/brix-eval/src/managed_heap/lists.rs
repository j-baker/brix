//! Lists: one object each, a length and that many cells.
//!
//! ```text
//!   0        4
//! +--------+--------+--------+- - -
//! | length | cell   | cell   |
//! +--------+--------+--------+- - -
//! ```
//!
//! No two lists share their elements. Nix has no operation for which that would
//! pay: `tail` copies too.

use std::mem::{align_of, size_of};
use std::ptr::NonNull;

use brix_gc::compressed::ALIGNMENT;
use brix_gc::raw::Tracer;
use brix_gc::{Error, Result};

use super::heap_layout::{CellRef, RawValue, TraceField, LIST};
use super::*;

/// The number of cells that follow.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawList {
    len: u32,
}

const _: () = {
    // The elements come right after the length.
    assert!(size_of::<RawList>() == 4);
    assert!(align_of::<CellRef>() == 4);
};

impl RawList {
    /// The size of a list, a multiple of 8. Every object is rounded up to that
    /// anyway, and the collector copies the small sizes without calling memcpy.
    pub fn bytes(len: usize) -> Result<usize> {
        u32::try_from(len).map_err(|_| Error::AllocationTooLarge)?;
        len.checked_mul(size_of::<CellRef>())
            .and_then(|bytes| bytes.checked_add(size_of::<Self>()))
            .and_then(|bytes| bytes.checked_next_multiple_of(ALIGNMENT))
            .ok_or(Error::AllocationTooLarge)
    }

    /// Write the length of a new list, and return where its elements go.
    ///
    /// # Safety
    /// `list` must be a new object of `bytes(len)` bytes. All elements have to be
    /// written before the next allocation.
    pub unsafe fn start(list: NonNull<Self>, len: usize) -> NonNull<CellRef> {
        // SAFETY: the object has room for both.
        unsafe {
            list.write(Self { len: len as u32 });
            list.add(1).cast()
        }
    }

    /// # Safety
    /// `list` must be an initialized list, and the slice must not be used after a
    /// collection.
    #[inline(always)]
    pub unsafe fn elements<'v>(list: NonNull<Self>) -> &'v [CellRef] {
        // SAFETY: `len` initialized cells follow the length.
        unsafe { std::slice::from_raw_parts(list.add(1).cast().as_ptr(), list.read().len as usize) }
    }
}

pub(super) unsafe fn trace_list(object: NonNull<u8>, _: usize, tracer: &mut Tracer<'_>) {
    let list = object.cast::<RawList>();
    // SAFETY: an initialized list, each element of which is visited once. The
    // pattern has no `..`, so that a new field has to be traced here.
    unsafe {
        let RawList { len } = list.read();
        let elements = list.add(1).cast::<CellRef>();
        for index in 0..len as usize {
            TraceField::trace_field(elements.add(index).as_ptr(), tracer);
        }
    }
}

impl<'h> Heap<'h> {
    pub fn list<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        elems: &[CellRoot<'_, 'h>],
    ) -> Result<ValueRoot<'r, 'h>> {
        if elems.is_empty() {
            if let Some(value) = &self.empty_list {
                return Ok(roots.copy(value.root()));
            }
        }
        let pointer = self
            .reserve(LIST, RawList::bytes(elems.len())?)?
            .cast::<RawList>();
        // SAFETY: a new object of this size. The roots are read after the
        // reservation, which may have moved the cells.
        unsafe {
            let elements = RawList::start(pointer, elems.len());
            for (index, cell) in elems.iter().enumerate() {
                elements.add(index).write(CellRef::new(cell.raw.read()));
            }
        }
        let value = roots.push::<ValueKind>(RawValue::List(pointer));
        if elems.is_empty() {
            self.empty_list = Some(self.persist(value));
        }
        Ok(value)
    }

    /// Concatenate rooted lists without separately rooting every element.
    pub fn concat_lists<'r>(
        &mut self,
        roots: &Roots<'r, 'h>,
        left: ValueRoot<'_, 'h>,
        right: ValueRoot<'_, 'h>,
    ) -> Result<ValueRoot<'r, 'h>> {
        let (left_len, right_len) = match (self.view(left), self.view(right)) {
            (ValueView::List(left), ValueView::List(right)) => (left.len(), right.len()),
            _ => return Err(Error::InvalidRange),
        };
        if left_len == 0 {
            return Ok(roots.copy(right));
        }
        if right_len == 0 {
            return Ok(roots.copy(left));
        }
        // No overflow: both lengths are in 32 bits, and on wasm32 each element
        // takes more than one byte of memory.
        let len = left_len + right_len;
        let pointer = self.reserve(LIST, RawList::bytes(len)?)?.cast::<RawList>();
        let (RawValue::List(left), RawValue::List(right)) = (left.raw.read(), right.raw.read())
        else {
            unreachable!("a collection does not change what a value is")
        };
        // SAFETY: a new object of this size. The operands are read after the
        // reservation, which may have moved them and their cells.
        unsafe {
            let (left, right) = (RawList::elements(left), RawList::elements(right));
            let elements = RawList::start(pointer, len);
            let end = elements.add(left.len());
            std::ptr::copy_nonoverlapping(left.as_ptr(), elements.as_ptr(), left.len());
            std::ptr::copy_nonoverlapping(right.as_ptr(), end.as_ptr(), right.len());
        }
        Ok(roots.push::<ValueKind>(RawValue::List(pointer)))
    }
}

impl<'v, 'h> ListView<'v, 'h> {
    #[inline]
    fn elements(self) -> &'v [CellRef] {
        // SAFETY: the view borrows the heap, which excludes collections.
        unsafe { RawList::elements(self.pointer) }
    }
    pub fn len(self) -> usize {
        self.elements().len()
    }
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
    pub fn get(self, index: usize) -> Option<CellView<'v, 'h>> {
        let cell = self.elements().get(index)?;
        Some(CellView::new(cell.get()))
    }
    pub fn root<'r>(self, roots: &Roots<'r, 'h>) -> ValueRoot<'r, 'h> {
        roots.push::<ValueKind>(RawValue::List(self.pointer))
    }
}
