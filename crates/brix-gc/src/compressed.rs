//! Heap pointers in four bytes.
//!
//! A [`Compressed`] pointer is `address >> 3`. Every heap object lies below
//! 32 GiB (see [`range`](crate::range)) and starts on a multiple of 8, so no bit
//! is lost and reading one back is a single shift, without a base to load or a
//! case to tell apart. Objects that contain many pointers store them like this;
//! roots and local variables keep ordinary ones.
//!
//! Only storing a pointer checks it. That check stays in release builds: a
//! pointer from somewhere else, such as a `Box`, would otherwise turn into the
//! address of an unrelated object.

use std::fmt;
use std::marker::PhantomData;
use std::mem::{align_of, size_of};
use std::num::NonZeroU32;
use std::ptr::{self, NonNull};

use crate::raw::{Descriptor, Tracer};

const SHIFT: u32 = 3;

/// What the address of a compressed pointer's target is a multiple of.
pub const ALIGNMENT: usize = 1 << SHIFT;

/// The first address that does not fit 32 bits once shifted.
const LIMIT: u64 = 1 << (u32::BITS + SHIFT);

#[cfg(target_pointer_width = "64")]
const _: () = assert!(crate::range::END as u64 == LIMIT);

/// Whether all heap memory is below [`LIMIT`]. The global allocator's is not,
/// except on wasm32.
const HEAP_FITS: bool = cfg!(any(target_arch = "wasm32", not(feature = "global-alloc")));

/// A `NonNull<T>` in four bytes, for a target in heap memory.
///
/// An `Option` of it is four bytes too: address zero is not a pointer.
#[repr(transparent)]
pub struct Compressed<T> {
    shifted: NonZeroU32,
    target: PhantomData<NonNull<T>>,
}

const _: () = assert!(size_of::<Compressed<u64>>() == 4 && align_of::<Compressed<u64>>() == 4);
const _: () = assert!(size_of::<Option<Compressed<u64>>>() == 4);

impl<T> Compressed<T> {
    /// # Panics
    /// If the address is not below 32 GiB and a multiple of 8.
    #[inline(always)]
    pub fn new(pointer: NonNull<T>) -> Self {
        match Self::try_new(pointer) {
            Some(compressed) => compressed,
            None => not_compressible(pointer.as_ptr().addr()),
        }
    }

    /// `None` if the address is not below 32 GiB and a multiple of 8.
    #[inline(always)]
    pub fn try_new(pointer: NonNull<T>) -> Option<Self> {
        const {
            assert!(
                HEAP_FITS,
                "compressed pointers need the heap's own address range: \
                 build without the brix-gc feature `global-alloc`"
            );
        }
        // `get` makes a pointer from a number, which may then use the
        // provenance exposed here.
        let address = pointer.as_ptr().expose_provenance() as u64;
        // Rotating moves the low bits, which have to be zero, above the rest: one
        // comparison covers them and the size of the address.
        let shifted = u32::try_from(address.rotate_right(SHIFT)).ok()?;
        Some(Self {
            shifted: NonZeroU32::new(shifted)?,
            target: PhantomData,
        })
    }

    #[inline(always)]
    pub fn get(self) -> NonNull<T> {
        let address = (self.shifted.get() as usize) << SHIFT;
        // SAFETY: shifting back gives the address that `try_new` was given, which
        // was not zero.
        unsafe { NonNull::new_unchecked(ptr::with_exposed_provenance_mut(address)) }
    }

    /// The same object by another type, like `NonNull::cast`.
    #[inline(always)]
    pub fn cast<U>(self) -> Compressed<U> {
        Compressed::from_bits(self.shifted)
    }

    /// The four bytes, for a field that is updated atomically.
    #[inline(always)]
    pub fn bits(self) -> NonZeroU32 {
        self.shifted
    }

    /// The pointer with these [`bits`](Self::bits). Like any pointer, it is only
    /// as good as the place it came from.
    #[inline(always)]
    pub fn from_bits(shifted: NonZeroU32) -> Self {
        Self {
            shifted,
            target: PhantomData,
        }
    }
}

#[cold]
#[inline(never)]
fn not_compressible(address: usize) -> ! {
    panic!(
        "internal error: {address:#x} cannot be stored as a compressed pointer: \
         it is not a multiple of {ALIGNMENT} below the heap's limit of {LIMIT:#x}"
    )
}

impl<T> Copy for Compressed<T> {}
impl<T> Clone for Compressed<T> {
    #[inline(always)]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> PartialEq for Compressed<T> {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        self.shifted == other.shifted
    }
}
impl<T> Eq for Compressed<T> {}

/// Shows the address, like `NonNull`.
impl<T> fmt::Debug for Compressed<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.get().fmt(f)
    }
}

impl Descriptor {
    /// Whether a compressed pointer can name every object of this kind. The
    /// collector lays fixed-size objects out back to back, so their size has to
    /// be a multiple of 8 as well: after one of 12 bytes, the next starts at an
    /// address that cannot be stored.
    pub const fn is_compressible(&self) -> bool {
        self.alignment % ALIGNMENT == 0
            && match self.fixed_size {
                Some(bytes) => bytes % ALIGNMENT == 0,
                // Rounded up to the alignment where it is allocated.
                None => true,
            }
    }
}

impl Tracer<'_> {
    /// [`relocate_fixed`](Self::relocate_fixed) for a compressed field.
    ///
    /// # Safety
    /// As for `relocate_fixed`.
    #[inline(always)]
    pub unsafe fn relocate_compressed<T, const KIND: usize>(
        &mut self,
        pointer: Compressed<T>,
    ) -> Compressed<T> {
        const {
            assert!(
                align_of::<T>() % ALIGNMENT == 0 && size_of::<T>() % ALIGNMENT == 0,
                "not every object of this type can have a compressed pointer"
            );
        }
        // SAFETY: forwarded caller contract.
        relocated(unsafe { self.relocate_fixed::<T, KIND>(pointer.get()) })
    }

    /// [`relocate`](Self::relocate) for a compressed field: the target's kind is
    /// looked up, and it may be in the middle of an object. Its distance from the
    /// start is then a multiple of 8, and stays the same.
    ///
    /// # Safety
    /// As for `relocate`.
    #[inline(always)]
    pub unsafe fn relocate_compressed_any<T>(&mut self, pointer: Compressed<T>) -> Compressed<T> {
        // SAFETY: forwarded caller contract.
        relocated(unsafe { self.relocate(pointer.get().cast()) }.cast())
    }
}

/// A relocated pointer, to be stored in the field it came from.
#[inline(always)]
fn relocated<T>(target: NonNull<T>) -> Compressed<T> {
    // Unwinding would leave the graph half rewritten.
    Compressed::try_new(target).unwrap_or_else(|| abort_collection(target.as_ptr().addr()))
}

/// Collected objects are in heap memory and fit, so this needs a bug in the
/// collector.
#[cold]
#[inline(never)]
fn abort_collection(address: usize) -> ! {
    eprintln!("internal error: the collector moved an object to {address:#x}, which cannot be stored as a compressed pointer");
    std::process::abort()
}

// With `global-alloc` nothing below may be built, see `try_new`.
#[cfg(all(test, not(feature = "global-alloc")))]
mod tests {
    use super::*;
    use crate::range::{BlockBudget, Region, Run, BLOCK, END, START};
    use std::alloc::Layout;

    /// A pointer that is stored and compared, never dereferenced.
    fn fake(address: usize) -> NonNull<u64> {
        NonNull::new(ptr::without_provenance_mut(address)).unwrap()
    }

    #[test]
    fn addresses_survive_at_both_ends_of_the_range() {
        for address in [
            ALIGNMENT,
            START - ALIGNMENT,
            START,
            START + ALIGNMENT,
            START + BLOCK - ALIGNMENT,
            // The first address whose own bits need more than 32.
            1 << 32,
            END / 2,
            END - BLOCK,
            END - ALIGNMENT,
        ] {
            let compressed = Compressed::new(fake(address));
            assert_eq!(compressed.get(), fake(address));
            assert_eq!(compressed, Compressed::new(fake(address)));
            assert_ne!(
                compressed,
                Compressed::new(fake(address ^ (ALIGNMENT << 1)))
            );
            assert_eq!(format!("{compressed:?}"), format!("{:?}", fake(address)));
        }
    }

    #[test]
    fn other_addresses_are_rejected() {
        let misaligned = (1..ALIGNMENT).flat_map(|low| [low, START + low, END - ALIGNMENT + low]);
        let beyond = [
            END,
            END + ALIGNMENT,
            // These name valid addresses once cut to 35 bits.
            END + START,
            (1 << 47) - ALIGNMENT,
            usize::MAX - (ALIGNMENT - 1),
            usize::MAX,
        ];
        for address in misaligned.chain(beyond) {
            assert!(Compressed::try_new(fake(address)).is_none(), "{address:#x}");
        }
    }

    #[test]
    #[should_panic(expected = "cannot be stored as a compressed pointer")]
    fn storing_a_pointer_from_outside_the_heap_panics() {
        let outside = Box::new(0u64);
        Compressed::new(NonNull::from(&*outside));
    }

    #[test]
    fn a_decoded_pointer_reads_and_writes_its_target() {
        let budget = BlockBudget::new(None);
        let layout = Layout::new::<[u64; 4]>();
        let run = Run::allocate(&budget, Region::Cells, layout).unwrap();
        let base = run.pointer().cast::<u64>();
        // SAFETY: the run owns this memory, and nothing else uses it.
        unsafe {
            let compressed: [_; 4] = std::array::from_fn(|i| Compressed::new(base.add(i)));
            for (value, pointer) in (10u64..).zip(compressed) {
                pointer.get().write(value);
            }
            assert_eq!(base.cast::<[u64; 4]>().read(), [10, 11, 12, 13]);
            base.add(2).write(7);
            assert_eq!(compressed[2].get().read(), 7);
        }
    }

    #[test]
    fn only_kinds_on_multiples_of_eight_are_compressible() {
        unsafe fn trace(_: NonNull<u8>, _: usize, _: &mut Tracer<'_>) {}
        for (fixed_size, alignment, expected) in [
            (Some(8), 8, true),
            (Some(24), 8, true),
            (Some(64), 64, true),
            (Some(12), 4, false),
            (Some(16), 4, false),
            (Some(12), 8, false),
            (None, 8, true),
            (None, 4, false),
        ] {
            let descriptor = Descriptor {
                name: "test",
                fixed_size,
                alignment,
                trace,
                drop: None,
            };
            assert_eq!(
                descriptor.is_compressible(),
                expected,
                "{fixed_size:?} {alignment}"
            );
        }
    }
}
