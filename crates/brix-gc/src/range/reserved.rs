//! Runs from the reserved range of addresses.
//!
//! The range is mapped without access, which costs no memory. Blocks become
//! usable in steps of 32 MiB and stay so; freeing them returns their pages, not
//! the permission. Single blocks are taken from the bottom of the range and
//! longer runs from the top, so that slabs, which come and go one by one, leave
//! no holes where a large object could have gone.
//!
//! # Why the pointers are valid
//!
//! `mmap` returns a pointer to memory that no Rust object occupies, and `map`
//! exposes its provenance. `allocate` turns a block number back into a pointer
//! with `with_exposed_provenance_mut`, which may use any exposed provenance that
//! makes the accesses valid. Nothing is unmapped again, so the mapping's stays
//! valid for the life of the process. Handing out a run makes it an allocation
//! of its own, as `malloc` does with memory from the kernel: no two runs that
//! exist at once share a block.

use std::alloc::Layout;
use std::ops::Range;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

use rustix::io::Errno;
use rustix::mm::{
    madvise, mmap_anonymous, mprotect, munmap, Advice, MapFlags, MprotectFlags, ProtFlags,
};
use rustix::process::{getrlimit, Resource};

use super::bits::Bits;
use super::{Capacity, FreeSpace, RangeError, Region, BLOCK, END, START};

const BLOCKS: usize = (END - START) / BLOCK;

/// Memory is made usable in pieces of this many blocks (32 MiB): few enough
/// system calls and mappings, and little to be charged for where the system does
/// not overcommit memory.
const STEP: usize = 512;
/// Where something else is mapped in the range, whole pieces of this size
/// (1 GiB) are given up.
const PIECE: usize = 1 << 30;
/// At most this many blocks (64 MiB) are purged in one go. They cannot be
/// allocated meanwhile, and other threads can take the next ones.
const PURGE: usize = 1024;
/// Less than this many blocks (16 MiB) are not purged. Small heaps collect often
/// and would soon fault the same pages in again.
const WORTH_PURGING: usize = 256;

const _: () = assert!(START % PIECE == 0 && END % PIECE == 0 && PIECE % (STEP * BLOCK) == 0);

struct Reserved {
    capacity: Capacity,
    /// Blocks that no run has, for a look without the lock.
    unused: AtomicUsize,
    state: Mutex<State>,
    /// Signalled when a purge puts blocks back.
    purged: Condvar,
}

/// Sets of blocks, numbered from the start of the range.
struct State {
    free: Bits,
    /// No free block is below `lowest`, or at or above `highest`.
    lowest: usize,
    highest: usize,
    /// Blocks that may have pages in memory. Says nothing about blocks in use.
    resident: Bits,
    /// How many blocks are both free and resident.
    held: usize,
    /// Blocks that a purge has taken out of `free` for the moment.
    purging: usize,
    /// Steps, not blocks, that can be read and written.
    usable: Bits,
}

/// The range, reserved at the first call. A failure is final.
fn reserved() -> Result<&'static Reserved, RangeError> {
    static RESERVED: OnceLock<Result<Reserved, RangeError>> = OnceLock::new();
    RESERVED
        .get_or_init(Reserved::new)
        .as_ref()
        .map_err(|error| *error)
}

fn system(action: &'static str) -> impl Fn(Errno) -> RangeError {
    move |error| RangeError::System {
        action,
        errno: error.raw_os_error(),
    }
}

fn span(region: Region) -> Range<usize> {
    match region {
        Region::Cells | Region::Other => 0..BLOCKS,
    }
}

fn address(block: usize) -> usize {
    START + block * BLOCK
}

fn block(pointer: NonNull<u8>) -> usize {
    (pointer.as_ptr().addr() - START) / BLOCK
}

/// Maps `len` bytes at `start` without access. False if something is there.
fn map(start: usize, len: usize) -> Result<bool, Errno> {
    let flags = MapFlags::PRIVATE | MapFlags::NORESERVE | MapFlags::FIXED_NOREPLACE;
    // SAFETY: FIXED_NOREPLACE never changes an existing mapping.
    let mapped = unsafe {
        mmap_anonymous(
            ptr::without_provenance_mut(start),
            len,
            ProtFlags::empty(),
            flags,
        )
    };
    match mapped {
        Ok(pointer) if pointer.addr() == start => {
            pointer.expose_provenance();
            Ok(true)
        }
        // Kernels before 4.17 do not know the flag and map somewhere else.
        Ok(elsewhere) => {
            // SAFETY: this mapping was made above and nothing uses it.
            unsafe { munmap(elsewhere, len)? };
            Ok(false)
        }
        Err(Errno::EXIST) => Ok(false),
        Err(error) => Err(error),
    }
}

/// How many bytes to reserve, and the address-space limit if that is why it is
/// not the whole range. The compiled code, thread stacks and the global
/// allocator need addresses too, so under a limit they keep half of what is left.
fn affordable() -> Result<(usize, Option<usize>), RangeError> {
    let Some(limit) = getrlimit(Resource::As).current else {
        return Ok((END - START, None));
    };
    let limit = limit as usize;
    let statm = std::fs::read_to_string("/proc/self/statm").map_err(|error| {
        // Without this number there is no telling what the limit leaves.
        RangeError::System {
            action: "read /proc/self/statm, needed because the address space is limited",
            errno: error.raw_os_error().unwrap_or(0),
        }
    })?;
    let pages: usize = statm
        .split(' ')
        .next()
        .and_then(|pages| pages.parse().ok())
        .expect("statm starts with the size of the address space in pages");
    let left = limit.saturating_sub(pages * rustix::param::page_size());
    let share = left / 2 / (STEP * BLOCK) * (STEP * BLOCK);
    if share >= END - START {
        Ok((END - START, None))
    } else {
        Ok((share, Some(limit)))
    }
}

impl Reserved {
    fn new() -> Result<Self, RangeError> {
        let failed = system("reserve the heap's address range");
        let (wanted, address_limit) = affordable()?;
        let mut state = State {
            free: Bits::new(BLOCKS),
            lowest: BLOCKS,
            highest: 0,
            resident: Bits::new(BLOCKS),
            held: 0,
            purging: 0,
            usable: Bits::new(BLOCKS / STEP),
        };
        let mut bytes = 0;
        let mut occupied = 0;
        if wanted != 0 && map(START, wanted).map_err(&failed)? {
            state.put_back(0..wanted / BLOCK);
            bytes = wanted;
        } else {
            for start in (START..END).step_by(PIECE) {
                let len = PIECE.min(wanted - bytes);
                if len == 0 {
                    break;
                }
                if map(start, len).map_err(&failed)? {
                    let first = (start - START) / BLOCK;
                    state.put_back(first..first + len / BLOCK);
                    bytes += len;
                } else {
                    occupied += PIECE;
                }
            }
        }
        Ok(Self {
            unused: AtomicUsize::new(bytes / BLOCK),
            capacity: Capacity {
                bytes,
                occupied,
                address_limit,
            },
            state: Mutex::new(state),
            purged: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Only a broken invariant can panic under the lock, and it does so
        // before it changes a set.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.purged
            .wait(state)
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl State {
    /// Takes the lowest free block, or the highest free run of several.
    fn take(&mut self, span: Range<usize>, blocks: usize) -> Option<Range<usize>> {
        let first = if blocks == 1 {
            let from = span.start.max(self.lowest);
            let first = self.free.first(from..span.end, true)?;
            if from == self.lowest {
                self.lowest = first + 1;
            }
            first
        } else {
            self.highest_run(span, blocks)?
        };
        let run = first..first + blocks;
        self.withdraw(run.clone());
        Some(run)
    }

    /// Takes blocks out of `free`.
    fn withdraw(&mut self, run: Range<usize>) {
        self.held -= self.resident.count(run.clone());
        self.free.set(run, false);
    }

    fn highest_run(&mut self, span: Range<usize>, blocks: usize) -> Option<usize> {
        let mut end = span.end.min(self.highest);
        loop {
            let last = self.free.last(span.start..end, true)?;
            if end == self.highest {
                self.highest = last + 1;
            }
            let used = self.free.last(span.start..last, false);
            let start = used.map_or(span.start, |used| used + 1);
            if last + 1 - start >= blocks {
                return Some(last + 1 - blocks);
            }
            end = start;
        }
    }

    fn put_back(&mut self, run: Range<usize>) {
        debug_assert_eq!(self.free.first(run.clone(), true), None, "freed twice");
        self.lowest = self.lowest.min(run.start);
        self.highest = self.highest.max(run.end);
        self.held += self.resident.count(run.clone());
        self.free.set(run, true);
    }

    /// The first run of free and resident blocks from `from` on.
    fn next_held(&self, mut from: usize) -> Option<Range<usize>> {
        loop {
            let free = self.free.first_run(from..BLOCKS)?;
            from = free.end;
            if let Some(held) = self.resident.first_run(free) {
                return Some(held);
            }
        }
    }

    fn make_usable(&mut self, run: &Range<usize>) -> Result<(), Errno> {
        for step in run.start / STEP..run.end.div_ceil(STEP) {
            if self.usable.first(step..step + 1, false).is_some() {
                // SAFETY: the run is reserved, and `affordable` and `PIECE` make
                // every reserved part a whole number of steps. Nothing uses an
                // address of a step that is not usable yet.
                unsafe {
                    mprotect(
                        ptr::with_exposed_provenance_mut(address(step * STEP)),
                        STEP * BLOCK,
                        MprotectFlags::READ | MprotectFlags::WRITE,
                    )?;
                }
                self.usable.set(step..step + 1, true);
            }
        }
        Ok(())
    }

    fn free_space(&self, region: Region, capacity: Capacity) -> FreeSpace {
        let span = span(region);
        let mut free = FreeSpace {
            bytes: 0,
            largest_run: 0,
            capacity,
        };
        let mut from = span.start;
        while let Some(run) = self.free.first_run(from..span.end) {
            free.bytes += run.len() * BLOCK;
            free.largest_run = free.largest_run.max(run.len() * BLOCK);
            from = run.end;
        }
        free
    }
}

pub(super) fn allocate(region: Region, layout: Layout) -> Result<(NonNull<u8>, bool), RangeError> {
    assert!(layout.align() <= BLOCK, "runs are aligned to 64 KiB only");
    let blocks = layout.size().div_ceil(BLOCK);
    let requested = blocks.saturating_mul(BLOCK);
    let range = reserved()?;
    let mut state = range.lock();
    let run = loop {
        if let Some(run) = state.take(span(region), blocks) {
            break run;
        }
        // Blocks being purged are as good as free: do not fail for them.
        if state.purging == 0 {
            return Err(RangeError::Full {
                requested,
                free: state.free_space(region, range.capacity),
            });
        }
        state = range.wait(state);
    };
    if let Err(error) = state.make_usable(&run) {
        state.put_back(run);
        return Err(match error {
            // No overcommit, RLIMIT_DATA, or too many mappings.
            Errno::NOMEM => RangeError::OutOfMemory { requested },
            error => system("make heap memory usable")(error),
        });
    }
    let fresh = state.resident.first(run.clone(), true).is_none();
    drop(state);
    range.unused.fetch_sub(blocks, Ordering::Relaxed);
    // A reference to a wrong address would corrupt memory far from here, so
    // this is checked in release builds as well.
    let (start, end) = (address(run.start), address(run.end));
    assert!(START <= start && end <= END);
    let pointer = ptr::with_exposed_provenance_mut(start);
    Ok((NonNull::new(pointer).expect("not address 0"), fresh))
}

/// # Safety
/// The caller gives up memory that `allocate` returned for this layout.
pub(super) unsafe fn release(pointer: NonNull<u8>, layout: Layout, resident: bool) {
    let first = block(pointer);
    let run = first..first + layout.size().div_ceil(BLOCK);
    let range = reserved().expect("the run came from it");
    let mut state = range.lock();
    if resident {
        state.resident.set(run.clone(), true);
    }
    range.unused.fetch_add(run.len(), Ordering::Relaxed);
    state.put_back(run);
}

/// A bit for each block that holds old objects. Relaxed suffices: a block
/// changes its role while the threads that use its heap are stopped, and what
/// stops and resumes them orders the accesses.
static OLD: [AtomicU64; BLOCKS.div_ceil(64)] = [const { AtomicU64::new(0) }; BLOCKS.div_ceil(64)];

pub(super) fn set_old(pointer: NonNull<u8>, layout: Layout, old: bool) {
    let first = block(pointer);
    for block in first..first + layout.size().div_ceil(BLOCK) {
        let (word, bit) = (&OLD[block / 64], 1 << (block % 64));
        // Most runs that end were never old: do not write for them.
        if (word.load(Ordering::Relaxed) & bit != 0) != old {
            // Other heaps change other bits of the word.
            word.fetch_xor(bit, Ordering::Relaxed);
        }
    }
}

#[inline(always)]
pub(super) fn may_be_old(pointer: NonNull<u8>) -> bool {
    // Addresses outside the range wrap around to a number that is too large.
    let block = pointer.as_ptr().addr().wrapping_sub(START) / BLOCK;
    OLD.get(block / 64)
        .is_some_and(|word| word.load(Ordering::Relaxed) >> (block % 64) & 1 != 0)
}

pub(super) fn contains(region: Region, pointer: NonNull<u8>) -> bool {
    span(region).contains(&block(pointer))
}

pub(super) fn capacity() -> Result<Capacity, RangeError> {
    reserved().map(|range| range.capacity)
}

pub(super) fn unused() -> usize {
    reserved().map_or(0, |range| range.unused.load(Ordering::Relaxed) * BLOCK)
}

/// Takes the runs and puts them back.
pub(super) fn find_runs<const N: usize>(
    region: Region,
    sizes: [usize; N],
) -> Result<(), RangeError> {
    let range = reserved()?;
    let mut state = range.lock();
    while state.purging != 0 {
        state = range.wait(state);
    }
    let runs = sizes.map(|bytes| state.take(span(region), bytes.div_ceil(BLOCK)));
    for run in runs.iter().flatten() {
        state.put_back(run.clone());
    }
    match runs.iter().position(Option::is_none) {
        None => Ok(()),
        Some(missing) => Err(RangeError::Full {
            requested: sizes[missing],
            free: state.free_space(region, range.capacity),
        }),
    }
}

pub(super) fn free_space(region: Region) -> Result<FreeSpace, RangeError> {
    let range = reserved()?;
    let mut state = range.lock();
    while state.purging != 0 {
        state = range.wait(state);
    }
    Ok(state.free_space(region, range.capacity))
}

pub(super) fn purge() {
    // Without a range there is nothing to return.
    let Ok(range) = reserved() else { return };
    let mut state = range.lock();
    if state.held < WORTH_PURGING {
        return;
    }
    let mut from = 0;
    while let Some(run) = state.next_held(from) {
        let run = run.start..run.end.min(run.start + PURGE);
        from = run.end;
        // Nobody can be handed these blocks while their pages are dropped,
        // and the lock is not held for the length of the system call.
        state.withdraw(run.clone());
        state.purging += run.len();
        drop(state);
        // SAFETY: the blocks are mapped and, being out of `free` without having
        // been handed out, belong to this call alone.
        let purged = unsafe {
            madvise(
                ptr::with_exposed_provenance_mut(address(run.start)),
                run.len() * BLOCK,
                Advice::LinuxDontNeed,
            )
        };
        state = range.lock();
        if purged.is_ok() {
            state.resident.set(run.clone(), false);
        }
        state.purging -= run.len();
        state.put_back(run);
        range.purged.notify_all();
        match purged {
            // EINVAL: the process locked its memory (`mlockall`), so it stays.
            Ok(()) | Err(Errno::INVAL) => {}
            Err(error) => panic!("cannot return free heap memory: {error}"),
        }
    }
}
