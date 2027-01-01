//! Where the collector's memory comes from.
//!
//! Every nursery chunk and old-generation slab is a [`Run`]: whole 64 KiB
//! blocks from one fixed range of addresses, 4 GiB to 32 GiB, which the process
//! reserves once and all its heaps share. Anything below 32 GiB that is a
//! multiple of 8 can be named by `address >> 3` in 32 bits. That is what the
//! range is for: see [`compressed`](crate::compressed).
//!
//! This module is also the switch. wasm32, whose addresses are all below 4 GiB,
//! and builds with the `global-alloc` feature take each run from the global
//! allocator instead, with the exact layout asked for.

use std::alloc::Layout;
use std::fmt;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

#[cfg(not(any(
    all(target_os = "linux", target_pointer_width = "64"),
    target_arch = "wasm32"
)))]
compile_error!(
    "brix-gc supports 64-bit Linux and wasm32: on any other target its heap \
     needs a way to reserve a fixed range of addresses (see range.rs)"
);

#[cfg(not(any(target_arch = "wasm32", feature = "global-alloc")))]
mod bits;
#[cfg(any(target_arch = "wasm32", feature = "global-alloc"))]
mod global;
#[cfg(not(any(target_arch = "wasm32", feature = "global-alloc")))]
mod reserved;

#[cfg(any(target_arch = "wasm32", feature = "global-alloc"))]
use global as source;
#[cfg(not(any(target_arch = "wasm32", feature = "global-alloc")))]
use reserved as source;

/// The unit of address space. Every run starts on a multiple of it.
pub const BLOCK: usize = 64 * 1024;

/// The first address of the range. The low 4 GiB stay free for programs that
/// are linked to run there.
pub const START: usize = 4 << 30;
/// The end of the range: the first address that does not fit 32 bits once
/// shifted right by 3.
pub const END: usize = 32 << 30;

/// What a run will hold.
///
/// Both regions cover the whole range today. Callers name one all the same, so
/// that a later change can keep cells below 16 GiB and use the spare bit in
/// references to them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Region {
    Cells,
    Other,
}

impl Region {
    /// Whether this run could have been handed out for this region.
    pub(crate) fn contains(self, run: &Run) -> bool {
        source::contains(self, run.pointer)
    }
}

/// Why there is no run. All amounts are in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeError {
    /// The heap's own limit, see [`BlockBudget`].
    HeapLimit {
        requested: usize,
        used: usize,
        limit: usize,
    },
    /// The range that all heaps share has no free piece of this size.
    Full { requested: usize, free: FreeSpace },
    /// The addresses are there, but the system refused the memory.
    OutOfMemory { requested: usize },
    /// A system call failed in a way that says nothing about memory use.
    System { action: &'static str, errno: i32 },
}

/// What is left of the range for one region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FreeSpace {
    pub bytes: usize,
    /// The largest single piece.
    pub largest_run: usize,
    pub capacity: Capacity,
}

/// How much of the range this process got, and why it is not all of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capacity {
    pub bytes: usize,
    /// Left out because something else was mapped there.
    pub occupied: usize,
    /// `RLIMIT_AS`, if it is what kept the reservation small.
    pub address_limit: Option<usize>,
}

/// An amount of memory for people to read.
struct Size(usize);

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (unit, name) = match self.0 {
            0x4000_0000.. => (1 << 30, "GiB"),
            0x10_0000.. => (1 << 20, "MiB"),
            _ => (1 << 10, "KiB"),
        };
        let amount = self.0 as f64 / f64::from(unit);
        // Whole amounts, such as most limits, without a ".0".
        let digits = usize::from(amount.fract() != 0.0);
        write!(f, "{amount:.digits$} {name}")
    }
}

impl fmt::Display for Capacity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", Size(self.bytes))?;
        if let Some(limit) = self.address_limit {
            write!(
                f,
                " (half of what the address-space limit of {}, `ulimit -v`, left at start-up)",
                Size(limit)
            )?;
        }
        if self.occupied != 0 {
            write!(
                f,
                " ({} of the heap's address range was already in use by something else)",
                Size(self.occupied)
            )?;
        }
        Ok(())
    }
}

impl fmt::Display for RangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::HeapLimit {
                requested,
                used,
                limit,
            } => write!(
                f,
                "the heap is limited to {}: {} is in use and {} more is needed",
                Size(limit),
                Size(used),
                Size(requested)
            ),
            Self::Full { requested, free } if requested > free.bytes => write!(
                f,
                "out of address space: {} more is needed and {} is free, of {}",
                Size(requested),
                Size(free.bytes),
                free.capacity
            ),
            Self::Full { requested, free } => write!(
                f,
                "out of address space: {} is needed in one piece and the largest free piece is {}; {} is free in total, of {}",
                Size(requested),
                Size(free.largest_run),
                Size(free.bytes),
                free.capacity
            ),
            Self::OutOfMemory { requested } => {
                write!(f, "the system refused {} of memory", Size(requested))
            }
            Self::System { action, errno } => write!(
                f,
                "cannot {action}: {}",
                std::io::Error::from_raw_os_error(errno)
            ),
        }
    }
}
impl std::error::Error for RangeError {}

/// How many blocks the heaps that are collected together hold, and may hold.
///
/// Separate from the range, which every heap in the process shares: a test can
/// run one heap out of blocks without disturbing its neighbours.
#[derive(Debug)]
pub struct BlockBudget {
    used: AtomicUsize,
    limit: usize,
}

impl BlockBudget {
    /// A budget of `limit` bytes, rounded down to whole blocks.
    pub fn new(limit: Option<usize>) -> Arc<Self> {
        Arc::new(Self {
            used: AtomicUsize::new(0),
            limit: limit.unwrap_or(usize::MAX) / BLOCK,
        })
    }

    /// Bytes in the blocks that are handed out, used or not.
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed) * BLOCK
    }

    /// Bytes in the blocks that could still be handed out: by this budget, and by
    /// the range that it shares with others.
    pub(crate) fn available(&self) -> usize {
        let own = self.limit - self.used.load(Ordering::Relaxed);
        own.saturating_mul(BLOCK).min(source::unused())
    }

    /// What `available` would be if nothing were in use.
    pub(crate) fn capacity(&self) -> usize {
        let range = source::capacity().map_or(0, |capacity| capacity.bytes);
        self.limit.saturating_mul(BLOCK).min(range)
    }

    /// The error for `requested` bytes that are more than is available.
    #[cold]
    pub(crate) fn shortage(&self, requested: usize) -> RangeError {
        let used = self.used();
        let limit = self.limit.saturating_mul(BLOCK);
        if limit - used < source::unused() {
            return RangeError::HeapLimit {
                requested,
                used,
                limit,
            };
        }
        match source::free_space(Region::Other) {
            Ok(free) => RangeError::Full { requested, free },
            Err(error) => error,
        }
    }

    fn charge(&self, blocks: usize) -> Result<(), RangeError> {
        // Relaxed: the counter guards no other data.
        let mut used = self.used.load(Ordering::Relaxed);
        while blocks <= self.limit - used {
            match self.used.compare_exchange_weak(
                used,
                used + blocks,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(()),
                Err(changed) => used = changed,
            }
        }
        Err(RangeError::HeapLimit {
            requested: blocks.saturating_mul(BLOCK),
            used: used * BLOCK,
            limit: self.limit * BLOCK,
        })
    }
}

impl Drop for BlockBudget {
    /// Every run holds its budget, so these heaps have just freed their last
    /// block. No collection of theirs will return that memory any more.
    fn drop(&mut self) {
        source::purge();
    }
}

/// Exclusively owned memory for one chunk or slab. Its contents are unspecified
/// at first. Dropping it frees it.
#[derive(Debug)]
pub struct Run {
    pub(crate) pointer: NonNull<u8>,
    pub(crate) layout: Layout,
    budget: Arc<BlockBudget>,
    /// None of its pages is in memory yet.
    fresh: bool,
    unwritten: bool,
}

// SAFETY: a run is the only owner of its memory, like a `Box<[u8]>`.
unsafe impl Send for Run {}

impl Run {
    /// Memory for `layout`, which must not be empty.
    pub fn allocate(
        budget: &Arc<BlockBudget>,
        region: Region,
        layout: Layout,
    ) -> Result<Self, RangeError> {
        assert!(layout.size() != 0, "a run holds at least one byte");
        let blocks = layout.size().div_ceil(BLOCK);
        budget.charge(blocks)?;
        match source::allocate(region, layout) {
            Ok((pointer, fresh)) => Ok(Self {
                pointer,
                layout,
                budget: budget.clone(),
                fresh,
                unwritten: false,
            }),
            Err(error) => {
                budget.used.fetch_sub(blocks, Ordering::Relaxed);
                Err(error)
            }
        }
    }

    pub fn pointer(&self) -> NonNull<u8> {
        self.pointer
    }

    /// Asks for the pages to be faulted in ahead of use, unless they already
    /// are or nothing was [installed](install_prefault) to do it.
    pub fn prefault(&mut self) {
        if self.fresh {
            if let Some(prefault) = PREFAULT.get() {
                prefault(self.pointer.as_ptr() as usize, self.layout.size());
                self.fresh = false;
            }
        }
    }

    /// Says that this run holds old objects, for [`may_be_old`].
    pub(crate) fn set_old(&self) {
        source::set_old(self.pointer, self.layout, true);
    }

    /// Says that the owner never wrote to this run, so that freeing it spends no
    /// time on returning pages it does not have.
    pub fn set_unwritten(&mut self) {
        self.unwritten = true;
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        source::set_old(self.pointer, self.layout, false);
        // Pages that were there before this owner, or that pre-faulting
        // brought in, have to be returned all the same.
        let resident = !(self.fresh && self.unwritten);
        // SAFETY: the run owns this memory, from `allocate` with this layout,
        // and ends here.
        unsafe { source::release(self.pointer, self.layout, resident) };
        let blocks = self.layout.size().div_ceil(BLOCK);
        self.budget.used.fetch_sub(blocks, Ordering::Relaxed);
    }
}

static PREFAULT: OnceLock<fn(usize, usize)> = OnceLock::new();

/// Installs what [`Run::prefault`] calls with an address and a length in bytes.
///
/// The global allocator of the brix binary pre-faults large allocations, but
/// does not see the memory of this module. The function must not change what the
/// memory contains. It may finish later, even after the run was freed. The first
/// one installed stays.
pub fn install_prefault(prefault: fn(usize, usize)) {
    PREFAULT.get_or_init(|| prefault);
}

/// Whether a collector's old generation may have this address, in any heap of the
/// process. Never false for an old object.
///
/// A mutator without access to the heap that owns the old objects can ask this,
/// to log only writes to those. The answer changes during collections only, so
/// it holds until the caller's next safepoint.
#[inline(always)]
pub fn may_be_old(pointer: NonNull<u8>) -> bool {
    source::may_be_old(pointer)
}

/// What is left for `region`. Without a range there is no limit to report:
/// every amount is `usize::MAX`.
pub fn free_space(region: Region) -> Result<FreeSpace, RangeError> {
    source::free_space(region)
}

/// Whether runs of these sizes could all be allocated now.
pub(crate) fn find_runs<const N: usize>(
    region: Region,
    sizes: [usize; N],
) -> Result<(), RangeError> {
    source::find_runs(region, sizes)
}

/// Returns the memory of free blocks to the system, unless it is too little to
/// matter. What is about to be used again should therefore not be freed but kept,
/// as the collector does with nursery chunks. Several threads can share the work
/// by all calling this.
pub fn purge() {
    source::purge();
}
