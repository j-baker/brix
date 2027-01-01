//! Runs from the global allocator.

use std::alloc::{alloc, dealloc, Layout};
use std::ptr::NonNull;

use super::{Capacity, FreeSpace, RangeError, Region};

pub(super) fn allocate(_: Region, layout: Layout) -> Result<(NonNull<u8>, bool), RangeError> {
    // SAFETY: `Run::allocate` checked that the layout is not empty.
    let pointer = unsafe { alloc(layout) };
    let pointer = NonNull::new(pointer).ok_or(RangeError::OutOfMemory {
        requested: layout.size(),
    })?;
    // Never "fresh": the global allocator does its own pre-faulting.
    Ok((pointer, false))
}

/// # Safety
/// The caller gives up memory that `allocate` returned for this layout.
pub(super) unsafe fn release(pointer: NonNull<u8>, layout: Layout, _resident: bool) {
    // SAFETY: the caller's promise.
    unsafe { dealloc(pointer.as_ptr(), layout) };
}

// Nothing tells the global allocator's blocks apart.
pub(super) fn set_old(_: NonNull<u8>, _: Layout, _: bool) {}

#[inline(always)]
pub(super) fn may_be_old(_: NonNull<u8>) -> bool {
    true
}

pub(super) fn contains(_: Region, _: NonNull<u8>) -> bool {
    true
}

pub(super) fn free_space(_: Region) -> Result<FreeSpace, RangeError> {
    Ok(FreeSpace {
        bytes: usize::MAX,
        largest_run: usize::MAX,
        capacity: Capacity {
            bytes: usize::MAX,
            occupied: 0,
            address_limit: None,
        },
    })
}

// The global allocator decides when memory goes back to the system.
pub(super) fn purge() {}

pub(super) fn capacity() -> Result<Capacity, RangeError> {
    Ok(Capacity {
        bytes: usize::MAX,
        occupied: 0,
        address_limit: None,
    })
}

pub(super) fn unused() -> usize {
    usize::MAX
}

pub(super) fn find_runs<const N: usize>(_: Region, _: [usize; N]) -> Result<(), RangeError> {
    Ok(())
}
