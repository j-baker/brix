//! What slabs record for each of their slots, outside of the slots.
//!
//! A collection reserves slabs as if the whole nursery survived, and most of
//! them stay empty. Their records take about 3 KiB a slab, so neighbouring
//! slabs share new mappings, which are all zero: pages of these that only empty
//! slabs have a part of are never written to, and cost no memory. An allocator
//! could return used memory instead, and would have to write zeros to all of it.
use super::*;
use std::ops::{Deref, DerefMut};

/// Most bytes of one shared mapping, unless one slab needs more. Small enough
/// that a few long-lived slabs do not keep much alive.
const SHARED_LIMIT: usize = 512 * 1024;

struct Shared {
    data: Pointer,
    bytes: usize,
}

#[cfg(not(target_family = "wasm"))]
impl Shared {
    fn new(bytes: usize) -> Result<Self> {
        use rustix::mm::{mmap_anonymous, MapFlags, ProtFlags};
        let access = ProtFlags::READ | ProtFlags::WRITE;
        // SAFETY: a new private mapping affects no other memory.
        let data =
            unsafe { mmap_anonymous(std::ptr::null_mut(), bytes, access, MapFlags::PRIVATE) };
        let data = Pointer::new(data.map_err(|_| Error::OutOfMemory)?.cast());
        let data = data.expect("the system maps nothing at address zero");
        Ok(Self { data, bytes })
    }
}
#[cfg(target_family = "wasm")]
impl Shared {
    fn layout(bytes: usize) -> Result<Layout> {
        Layout::from_size_align(bytes, align_of::<u16>()).map_err(|_| Error::AllocationTooLarge)
    }
    fn new(bytes: usize) -> Result<Self> {
        assert_ne!(bytes, 0, "a slab has slots");
        // SAFETY: the size is not zero.
        let data = Pointer::new(unsafe { std::alloc::alloc_zeroed(Self::layout(bytes)?) });
        let data = data.ok_or(Error::OutOfMemory)?;
        Ok(Self { data, bytes })
    }
}

// SAFETY: this only owns the memory. Each part of it is accessed through the one
// `Slots` that it was given to.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

impl Drop for Shared {
    fn drop(&mut self) {
        // SAFETY: from `new` with this size, and every `Slots` in it holds a
        // reference, so none is left.
        unsafe {
            #[cfg(not(target_family = "wasm"))]
            rustix::mm::munmap(self.data.as_ptr().cast(), self.bytes)
                .expect("a whole mapping can be unmapped");
            #[cfg(target_family = "wasm")]
            std::alloc::dealloc(
                self.data.as_ptr(),
                Self::layout(self.bytes).expect("checked by new"),
            );
        }
    }
}

/// An owned slice with an entry per slot, in a mapping shared with others.
pub(super) struct Slots<T> {
    data: NonNull<T>,
    len: usize,
    _memory: Arc<Shared>,
}

// SAFETY: this owns its entries just as a `Box<[T]>` would.
unsafe impl<T: Send> Send for Slots<T> {}
// SAFETY: as above.
unsafe impl<T: Sync> Sync for Slots<T> {}

impl<T> Deref for Slots<T> {
    type Target = [T];
    #[inline(always)]
    fn deref(&self) -> &[T] {
        // SAFETY: the entries are in bounds, aligned, initialized with zeros and
        // nobody else's.
        unsafe { std::slice::from_raw_parts(self.data.as_ptr(), self.len) }
    }
}

impl<T> DerefMut for Slots<T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: as in `deref`.
        unsafe { std::slice::from_raw_parts_mut(self.data.as_ptr(), self.len) }
    }
}

/// Makes the records for slabs of one size class.
pub(super) struct SlotRecords {
    flags: usize,
    lengths: usize,
    memory: Option<Arc<Shared>>,
    used: usize,
}

impl SlotRecords {
    pub fn new(flags: usize, lengths: usize) -> Self {
        Self {
            flags,
            lengths,
            memory: None,
            used: 0,
        }
    }

    /// Flags and lengths for the next slab, all zero. `slabs` is how many are
    /// still to come, including this one.
    pub fn take(&mut self, slabs: usize) -> Result<(Slots<u8>, Slots<u16>)> {
        let lengths_bytes = self.lengths * size_of::<u16>();
        let bytes = (lengths_bytes + self.flags).next_multiple_of(align_of::<u16>());
        let memory = match &self.memory {
            Some(memory) if memory.bytes - self.used >= bytes => memory.clone(),
            _ => {
                let slabs = slabs.clamp(1, (SHARED_LIMIT / bytes).max(1));
                self.used = 0;
                let memory = Shared::new(slabs * bytes)?;
                self.memory.insert(Arc::new(memory)).clone()
            }
        };
        // SAFETY: `bytes` more are in bounds and have not been given out.
        let lengths = unsafe { memory.data.add(self.used) };
        // SAFETY: as above, they begin with the lengths.
        let flags = unsafe { lengths.add(lengths_bytes) };
        self.used += bytes;
        Ok((
            Slots {
                data: flags,
                len: self.flags,
                _memory: memory.clone(),
            },
            Slots {
                data: lengths.cast(),
                len: self.lengths,
                _memory: memory,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slabs_share_zeroed_memory_without_overlapping() {
        for (slots, lengths) in [(1, 0), (7, 7), (4096, 4096), (8192, 0)] {
            let mut records = SlotRecords::new(slots, lengths);
            let mut slabs: Vec<_> = (0..300)
                .map(|taken| records.take(300 - taken).unwrap())
                .collect();
            for (index, (flags, all_lengths)) in slabs.iter_mut().enumerate() {
                assert_eq!((flags.len(), all_lengths.len()), (slots, lengths));
                assert!(flags.iter().all(|&flag| flag == 0));
                assert!(all_lengths.iter().all(|&length| length == 0));
                flags.fill(index as u8);
                all_lengths.fill(index as u16);
            }
            drop(records);
            // Freed in any order, the rest stays valid.
            let kept = slabs.into_iter().enumerate().skip(1).step_by(2);
            for (index, (flags, all_lengths)) in kept {
                assert!(flags.iter().all(|&flag| flag == index as u8));
                assert!(all_lengths.iter().all(|&length| length == index as u16));
            }
        }
    }

    #[test]
    fn mappings_are_as_large_as_needed_and_bounded() {
        let mapped = |slabs| {
            let (flags, _) = SlotRecords::new(4096, 4096).take(slabs).unwrap();
            flags._memory.bytes
        };
        assert_eq!(mapped(1), 3 * 4096);
        assert_eq!(mapped(5), 5 * 3 * 4096);
        assert!((SHARED_LIMIT / 2..=SHARED_LIMIT).contains(&mapped(100_000)));
    }
}
