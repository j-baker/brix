//! The reserved address range. Tests that need the whole range to themselves,
//! or that change limits of the process, run in a child process each.
#![cfg(not(feature = "global-alloc"))]

use std::alloc::Layout;
use std::collections::BTreeMap;
use std::process::Command;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use brix_gc::range::{
    free_space, install_prefault, may_be_old, purge, BlockBudget, RangeError, Region, Run, BLOCK,
    END, START,
};
use brix_gc::raw::{Batch, Descriptor, RawHeap, SpareChunkPool, Tracer};
use brix_gc::{Config, Error};
use rustix::mm::{mmap_anonymous, MapFlags, ProtFlags};
use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};

const GIB: usize = 1 << 30;
const MIB: usize = 1 << 20;

/// Runs `body` in a process where nothing else uses the range: this test
/// binary again, with only the named test.
fn alone(test: &str, body: impl FnOnce()) {
    const CHILD: &str = "BRIX_GC_RANGE_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return body();
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn allocate(budget: &Arc<BlockBudget>, blocks: usize) -> Result<Run, RangeError> {
    let layout = Layout::from_size_align(blocks * BLOCK, 8).unwrap();
    Run::allocate(budget, Region::Other, layout)
}

fn address(run: &Run) -> usize {
    run.pointer().as_ptr() as usize
}

fn fill(run: &Run, blocks: usize, value: u8) {
    // SAFETY: the run owns this many blocks.
    unsafe { run.pointer().as_ptr().write_bytes(value, blocks * BLOCK) };
}

fn assert_filled(run: &Run, blocks: usize, value: u8) {
    // SAFETY: the run owns this many blocks and the caller has filled them.
    let bytes = unsafe { std::slice::from_raw_parts(run.pointer().as_ptr(), blocks * BLOCK) };
    // Memory is lost by the page; looking at every byte is slow.
    assert!(bytes.iter().step_by(1024).all(|&byte| byte == value));
}

/// Private memory of this process that is in RAM, in bytes.
fn resident() -> usize {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
    let pages: usize = statm.split(' ').nth(1).unwrap().parse().unwrap();
    pages * rustix::param::page_size()
}

/// Maps a page that the range would otherwise cover.
fn occupy(address: usize) {
    // SAFETY: NOREPLACE cannot touch an existing mapping.
    let page = unsafe {
        mmap_anonymous(
            ptr::without_provenance_mut(address),
            rustix::param::page_size(),
            ProtFlags::READ,
            MapFlags::PRIVATE | MapFlags::FIXED_NOREPLACE,
        )
    };
    assert_eq!(page.unwrap().addr(), address);
}

#[test]
fn threads_get_separate_aligned_memory_in_the_range_while_others_purge() {
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                purge();
                // The workers need the lock as well.
                std::thread::sleep(Duration::from_micros(50));
            }
        });
        let workers: Vec<_> = (1..=8u8)
            .map(|worker| {
                scope.spawn(move || {
                    let budget = BlockBudget::new(None);
                    let mut runs = BTreeMap::new();
                    let mut random = usize::from(worker);
                    for step in 0..2000 {
                        random = random.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
                        let blocks = [1, 1, 1, 2, 5, 32][(random >> 33) % 6];
                        let run = allocate(&budget, blocks).unwrap();
                        let start = address(&run);
                        assert_eq!(start % BLOCK, 0);
                        assert!(START <= start && start + blocks * BLOCK <= END);
                        fill(&run, blocks, worker);
                        runs.insert(step, (run, blocks));
                        if runs.len() > 20 {
                            let oldest = step - (random >> 40) % 20;
                            if let Some((run, blocks)) = runs.remove(&oldest) {
                                assert_filled(&run, blocks, worker);
                            }
                        }
                    }
                    for (run, blocks) in runs.values() {
                        assert_filled(run, *blocks, worker);
                    }
                    runs.clear();
                    assert_eq!(budget.used(), 0);
                })
            })
            .collect();
        let results: Vec<_> = workers.into_iter().map(|worker| worker.join()).collect();
        // Before a failure is passed on, or the scope would wait forever.
        done.store(true, Ordering::Relaxed);
        for result in results {
            result.unwrap();
        }
    });
}

#[test]
fn a_budget_limits_one_heap_and_no_other() {
    let budget = BlockBudget::new(Some(4 * BLOCK + 100));
    let three = allocate(&budget, 3).unwrap();
    // Less than a block counts as a whole one.
    let byte = Run::allocate(&budget, Region::Cells, Layout::new::<u8>()).unwrap();
    assert_eq!(budget.used(), 4 * BLOCK);
    let error = allocate(&budget, 2).unwrap_err();
    assert_eq!(
        error,
        RangeError::HeapLimit {
            requested: 2 * BLOCK,
            used: 4 * BLOCK,
            limit: 4 * BLOCK,
        }
    );
    assert_eq!(
        error.to_string(),
        "the heap is limited to 256 KiB: 256 KiB is in use and 128 KiB more is needed"
    );
    allocate(&BlockBudget::new(None), 2).unwrap();
    drop(three);
    allocate(&budget, 3).unwrap();
    drop(byte);
    assert_eq!(budget.used(), 0);
}

#[test]
fn single_blocks_leave_room_for_large_runs_and_errors_say_what_ran_short() {
    alone(
        "single_blocks_leave_room_for_large_runs_and_errors_say_what_ran_short",
        || {
            let budget = BlockBudget::new(None);
            let all = (END - START) / BLOCK;
            let free = free_space(Region::Other).unwrap();
            assert_eq!((free.bytes, free.largest_run), (END - START, END - START));
            assert_eq!(free.capacity.to_string(), "28 GiB");

            let mut singles: Vec<_> = (0..1000).map(|_| allocate(&budget, 1).unwrap()).collect();
            let chunk = allocate(&budget, 32).unwrap();
            assert_eq!(address(&singles[0]), START);
            assert_eq!(address(&singles[999]), START + 999 * BLOCK);
            assert_eq!(address(&chunk), END - 32 * BLOCK);

            // Every other single block is freed: the rest stays in one piece.
            let mut index = 0;
            singles.retain(|_| {
                index += 1;
                index % 2 == 0
            });
            let free = free_space(Region::Cells).unwrap();
            assert_eq!(free.largest_run, (all - 1000 - 32) * BLOCK);
            assert_eq!(free.bytes, free.largest_run + 500 * BLOCK);

            let large = allocate(&budget, all - 1032).unwrap();
            let error = allocate(&budget, 2).unwrap_err();
            assert_eq!(
                error.to_string(),
                "out of address space: 128 KiB is needed in one piece and the largest free piece \
                 is 64 KiB; 31.2 MiB is free in total, of 28 GiB"
            );
            // The holes are reused, lowest first.
            singles.extend((0..500).map(|_| allocate(&budget, 1).unwrap()));
            assert_eq!(address(&singles[500]), START);
            let error = allocate(&budget, 1).unwrap_err();
            assert_eq!(
                error.to_string(),
                "out of address space: 64 KiB more is needed and 0 KiB is free, of 28 GiB"
            );
            assert_eq!(budget.used(), END - START);

            // All of it is usable, in a handful of mappings.
            fill(&singles[999], 1, 1);
            let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
            let ours = maps.lines().filter(|line| {
                let start = line.split('-').next().unwrap();
                (START..END).contains(&usize::from_str_radix(start, 16).unwrap())
            });
            assert!(ours.count() < 10, "{maps}");

            drop((singles, chunk, large));
            let free = free_space(Region::Other).unwrap();
            assert_eq!((free.bytes, free.largest_run), (END - START, END - START));
        },
    );
}

#[test]
fn purging_returns_free_memory_which_stays_usable() {
    alone("purging_returns_free_memory_which_stays_usable", || {
        const BLOCKS: usize = 1024; // 64 MiB
        let budget = BlockBudget::new(None);
        let used = allocate(&budget, BLOCKS).unwrap();
        fill(&used, BLOCKS, 1);
        let before = resident();
        let run = allocate(&budget, BLOCKS).unwrap();
        let place = address(&run);
        fill(&run, BLOCKS, 2);
        drop(run);
        assert!(resident() > before + 60 * MIB);
        purge();
        assert!(resident() < before + 10 * MIB);
        assert_filled(&used, BLOCKS, 1);

        let run = allocate(&budget, BLOCKS).unwrap();
        assert_eq!(address(&run), place);
        fill(&run, BLOCKS, 3);
        assert_filled(&run, BLOCKS, 3);
        // Too little to be worth it.
        drop(run);
        purge();
        let run = allocate(&budget, BLOCKS / 8).unwrap();
        fill(&run, BLOCKS / 8, 4);
        drop(run);
        purge();
        assert!(resident() > before + 6 * MIB);

        // The last block of a budget takes the memory with it.
        drop((used, budget));
        assert!(resident() < before - 50 * MIB);
    });
}

#[test]
fn prefaulting_is_asked_for_pages_that_are_not_there() {
    alone("prefaulting_is_asked_for_pages_that_are_not_there", || {
        const BLOCKS: usize = 256; // 16 MiB, the least that is ever returned
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        static LAST: AtomicUsize = AtomicUsize::new(0);
        install_prefault(|start, len| {
            assert_eq!(len, BLOCKS * BLOCK);
            LAST.store(start, Ordering::Relaxed);
            CALLS.fetch_add(1, Ordering::Relaxed);
        });
        let calls = || CALLS.load(Ordering::Relaxed);
        let budget = BlockBudget::new(None);

        // Never written: still fresh for the next owner.
        allocate(&budget, BLOCKS).unwrap().set_unwritten();
        let mut run = allocate(&budget, BLOCKS).unwrap();
        run.prefault();
        run.prefault();
        assert_eq!((calls(), LAST.load(Ordering::Relaxed)), (1, address(&run)));
        // Pre-faulting counts as writing, even if the owner never did.
        run.set_unwritten();
        drop(run);
        let mut run = allocate(&budget, BLOCKS).unwrap();
        run.prefault();
        assert_eq!(calls(), 1);
        // Once the pages are gone it is worth asking again.
        drop(run);
        purge();
        allocate(&budget, BLOCKS).unwrap().prefault();
        assert_eq!(calls(), 2);
    });
}

#[test]
fn an_occupied_part_is_left_out_and_reported() {
    alone("an_occupied_part_is_left_out_and_reported", || {
        occupy(10 * GIB + 12345 * 4096);
        let free = free_space(Region::Other).unwrap();
        assert_eq!(free.bytes, 27 * GIB);
        assert_eq!(free.largest_run, 21 * GIB);
        assert_eq!(
            free.capacity.to_string(),
            "27 GiB (1 GiB of the heap's address range was already in use by something else)"
        );
        let budget = BlockBudget::new(None);
        let error = allocate(&budget, 22 * GIB / BLOCK).unwrap_err();
        assert!(matches!(error, RangeError::Full { .. }));
        assert_eq!(budget.used(), 0);
        let high = allocate(&budget, 21 * GIB / BLOCK).unwrap();
        let low = allocate(&budget, 6 * GIB / BLOCK).unwrap();
        assert_eq!((address(&high), address(&low)), (11 * GIB, 4 * GIB));
        fill(&low, 1, 1);
        allocate(&budget, 1).unwrap_err();
    });
}

/// Lowers this process's own address-space limit to `left` bytes above its use.
fn limit_address_space(left: usize) -> usize {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
    let pages: usize = statm.split(' ').next().unwrap().parse().unwrap();
    let limit = pages * rustix::param::page_size() + left;
    let maximum = getrlimit(Resource::As).maximum;
    let current = Some(limit as u64);
    setrlimit(Resource::As, Rlimit { current, maximum }).unwrap();
    limit
}

#[test]
fn a_low_address_space_limit_is_shared_and_reported() {
    alone("a_low_address_space_limit_is_shared_and_reported", || {
        let limit = limit_address_space(2 * GIB);
        let free = free_space(Region::Other).unwrap();
        assert_eq!(free.capacity.address_limit, Some(limit));
        assert_eq!(free.capacity.occupied, 0);
        assert!((GIB - 64 * MIB..=GIB).contains(&free.bytes), "{free:?}");

        let budget = BlockBudget::new(None);
        let run = allocate(&budget, free.bytes / BLOCK).unwrap();
        fill(&run, 1, 1);
        let message = allocate(&budget, 1).unwrap_err().to_string();
        assert!(message.contains("0 KiB is free, of "), "{message}");
        assert!(message.contains("`ulimit -v`"), "{message}");
        // The rest of the process still has its half.
        let mut other = Vec::<u8>::new();
        other.try_reserve_exact(800 * MIB).unwrap();
    });
}

#[test]
fn an_address_space_limit_that_leaves_nothing_is_an_error() {
    alone(
        "an_address_space_limit_that_leaves_nothing_is_an_error",
        || {
            limit_address_space(40 * MIB);
            let error = allocate(&BlockBudget::new(None), 1).unwrap_err();
            let message = error.to_string();
            assert!(
                message.starts_with("out of address space: 64 KiB more is needed and 0 KiB is free, of 0 KiB (half of"),
                "{message}"
            );
        },
    );
}

/// Byte arrays: the kind of object that can be of any size.
static BYTES: [Descriptor; 1] = [Descriptor {
    name: "bytes",
    fixed_size: None,
    alignment: 8,
    trace: no_edges,
    drop: None,
}];

unsafe fn no_edges(_: NonNull<u8>, _: usize, _: &mut Tracer<'_>) {}

fn heap(config: Config) -> RawHeap {
    let mut heap = RawHeap::new(config, &BYTES).unwrap();
    // SAFETY: the only trace callback does nothing.
    unsafe { heap.enable_parallel_tracing() };
    heap
}

/// A new object whose bytes all have this value.
fn object(heap: &mut RawHeap, len: usize, value: u8) -> Result<NonNull<u8>, Error> {
    // SAFETY: the object is filled before anything else can look at it.
    unsafe {
        let object = heap.allocate_slow(0, len)?;
        object.as_ptr().write_bytes(value, len);
        Ok(object)
    }
}

fn collect(heap: &mut RawHeap, roots: &mut [NonNull<u8>]) -> Result<(), Error> {
    // SAFETY: `roots` holds every object that the tests look at again.
    unsafe {
        heap.collect(
            |tracer| roots.iter_mut().for_each(|root| tracer.visit(root)),
            |_| {},
        )
    }
}

fn assert_object(object: NonNull<u8>, len: usize, value: u8) {
    let start = object.as_ptr() as usize;
    assert!(START <= start && start + len <= END);
    // SAFETY: callers pass live objects that `object` filled.
    let bytes = unsafe { std::slice::from_raw_parts(object.as_ptr(), len) };
    assert!(bytes.iter().all(|&byte| byte == value));
}

#[test]
fn a_heap_keeps_young_old_and_large_objects_in_the_range() {
    for workers in [1, 4] {
        let mut heap = heap(Config {
            workers,
            ..Config::default()
        });
        let lengths = [1, 100, 32_776, 65_544, 3 * MIB + 5];
        let mut roots: Vec<_> = (0u8..)
            .zip(lengths)
            .map(|(value, len)| object(&mut heap, len, value).unwrap())
            .collect();
        for _ in 0..3 {
            for (value, (&root, len)) in (0u8..).zip(roots.iter().zip(lengths)) {
                assert_object(root, len, value);
            }
            collect(&mut heap, &mut roots).unwrap();
        }
    }
}

#[test]
fn only_addresses_of_old_objects_may_be_old() {
    alone("only_addresses_of_old_objects_may_be_old", || {
        for outside in [1, START - 1, END, usize::MAX] {
            let pointer = NonNull::new(ptr::without_provenance_mut(outside)).unwrap();
            assert!(!may_be_old(pointer), "{outside:#x}");
        }
        for workers in [1, 4] {
            let mut heap = heap(Config {
                workers,
                ..Config::default()
            });
            let lengths = [1, 100, 32_776, 65_544, 3 * MIB + 5];
            let mut roots: Vec<_> = lengths
                .iter()
                .map(|&len| object(&mut heap, len, 1).unwrap())
                .collect();
            assert!(roots.iter().all(|&young| !may_be_old(young)));
            collect(&mut heap, &mut roots).unwrap();
            for (&old, len) in roots.iter().zip(lengths) {
                // SAFETY: the object's last byte.
                let last = unsafe { old.add(len - 1) };
                assert!(may_be_old(old) && may_be_old(last), "{len}");
            }
            // The nursery that follows may reuse blocks, but none that are old.
            assert!(!may_be_old(object(&mut heap, 100, 2).unwrap()));
            drop(heap);
            assert!(roots.iter().all(|&freed| !may_be_old(freed)));
        }
    });
}

#[test]
fn a_collection_without_room_for_survivors_fails_and_changes_nothing() {
    // Of these objects only one fits a block.
    const LEN: usize = 32_776;
    for workers in [1, 4] {
        let mut heap = heap(Config {
            workers,
            block_limit_bytes: Some(10 * BLOCK),
            ..Config::default()
        });
        let mut roots: Vec<_> = (0..6)
            .map(|value| object(&mut heap, LEN, value).unwrap())
            .collect();
        let before = roots.clone();
        for _ in 0..2 {
            let error = collect(&mut heap, &mut roots).unwrap_err();
            // The second attempt finds as much room as the first.
            let Error::AddressSpace(RangeError::HeapLimit { limit, .. }) = error else {
                panic!("{error:?}");
            };
            assert_eq!(*limit, 10 * BLOCK);
            assert!(error
                .to_string()
                .starts_with("the heap is limited to 640 KiB: "));
        }
        assert_eq!(roots, before);
        for (value, &root) in (0u8..).zip(&roots) {
            assert_object(root, LEN, value);
        }
    }
}

#[test]
fn a_heap_at_its_limit_works_again_once_garbage_is_collected() {
    let mut heap = heap(Config {
        workers: 1,
        threshold_bytes: BLOCK,
        block_limit_bytes: Some(10 * BLOCK),
        ..Config::default()
    });
    for _ in 0..4 {
        object(&mut heap, 32_776, 1).unwrap();
    }
    let error = object(&mut heap, 7 * BLOCK, 2).unwrap_err();
    assert!(matches!(error, Error::AddressSpace(_)), "{error:?}");
    collect(&mut heap, &mut []).unwrap();
    let large = object(&mut heap, 7 * BLOCK, 2).unwrap();
    assert_object(large, 7 * BLOCK, 2);
}

#[test]
fn nursery_chunks_are_prefaulted_once() {
    alone("nursery_chunks_are_prefaulted_once", || {
        static BYTES: AtomicUsize = AtomicUsize::new(0);
        install_prefault(|_, len| {
            BYTES.fetch_add(len, Ordering::Relaxed);
        });
        let mut heap = heap(Config {
            chunk_bytes: 2 * MIB,
            threshold_bytes: 2 * MIB,
            ..Config::default()
        });
        for _ in 0..3 {
            let root = object(&mut heap, 100, 1).unwrap();
            assert_eq!(BYTES.load(Ordering::Relaxed), 2 * MIB);
            collect(&mut heap, &mut [root]).unwrap();
        }
    });
}

/// [`object`], the way an evaluator allocates: making room first.
fn object_with_room(
    heap: &mut RawHeap,
    roots: &mut [NonNull<u8>],
    len: usize,
) -> Result<NonNull<u8>, Error> {
    let batch = Batch::one(heap.allocation_extent(0, len)?);
    if !heap.claim(batch) {
        collect(heap, roots)?;
        heap.claim_after_compaction(batch)?;
    }
    object(heap, len, len as u8)
}

/// Sizes that take two bytes of blocks for each byte of objects are the worst
/// for the collection that has to find room for all of them.
#[test]
fn a_heap_that_makes_room_fails_only_when_it_is_full_of_live_objects() {
    for workers in [1, 4] {
        for len in [1000, 32_776, 65_544, 300_000, 3_000_000] {
            let mut heap = heap(Config {
                block_limit_bytes: Some(64 * MIB),
                // Only the lack of room makes it collect.
                threshold_bytes: usize::MAX,
                workers,
                ..Config::default()
            });
            for _ in 0..2 {
                // Half a limit of live objects, or a quarter if each wastes half
                // of its blocks, and a lot of garbage.
                let mut live = Vec::new();
                for index in 0..400 * MIB / len {
                    let new = object_with_room(&mut heap, &mut live, len).unwrap();
                    if index % 20 == 0 && live.len() * len < 12 * MIB {
                        live.push(new);
                    }
                }
                assert!(live.len() * len >= 12 * MIB);
                for &object in &live {
                    assert_object(object, len, len as u8);
                }
                let collections = heap.stats().collections;
                let error = loop {
                    match object_with_room(&mut heap, &mut live, len) {
                        Ok(new) => live.push(new),
                        Err(error) => break error,
                    }
                };
                let message = error.to_string();
                assert!(
                    message.starts_with("the heap is limited to 64 MiB: "),
                    "{message}"
                );
                // At least a quarter was in use, and it did not take many tries.
                assert!(live.len() * len > 16 * MIB, "{len}: {}", live.len() * len);
                let collections = heap.stats().collections - collections;
                assert!(collections < 20, "{len}: {collections} collections");
                for &object in &live {
                    assert_object(object, len, len as u8);
                }
                // With the objects gone, the next round finds an empty heap.
            }
        }
    }
}

#[test]
fn a_large_object_gets_the_memory_of_garbage_or_an_error_about_pieces() {
    alone(
        "a_large_object_gets_the_memory_of_garbage_or_an_error_about_pieces",
        || {
            limit_address_space(512 * MIB);
            let total = free_space(Region::Other).unwrap().bytes;
            assert!((200 * MIB..=256 * MIB).contains(&total), "{total}");
            let mut heap = heap(Config {
                threshold_bytes: usize::MAX,
                ..Config::default()
            });
            const PIECE: usize = 8 * MIB - 100;
            let mut roots = Vec::new();
            for _ in 0..5 {
                for _ in 0..4 {
                    let new = object_with_room(&mut heap, &mut roots, PIECE).unwrap();
                    roots.push(new);
                }
                collect(&mut heap, &mut roots).unwrap();
            }
            // Every other object dies, unnoticed so far.
            let mut index = 0;
            roots.retain(|_| {
                index += 1;
                index % 2 == 0
            });
            const LARGE: usize = 36 * MIB;
            assert!(free_space(Region::Other).unwrap().bytes < 3 * LARGE);
            let large = object_with_room(&mut heap, &mut roots, LARGE).unwrap();
            assert_object(large, LARGE, LARGE as u8);

            collect(&mut heap, &mut roots).unwrap();
            // It died as well. There would be enough for a smaller one, but
            // another heap keeps the free blocks apart.
            let other = BlockBudget::new(None);
            let mut kept: Vec<_> = std::iter::from_fn(|| allocate(&other, 8 * MIB / BLOCK).ok())
                .enumerate()
                .collect();
            kept.retain(|(index, _)| index % 2 == 0);
            let error = object_with_room(&mut heap, &mut roots, 12 * MIB).unwrap_err();
            let message = error.to_string();
            assert!(message.contains("is needed in one piece"), "{message}");
            for &object in &roots {
                assert_object(object, PIECE, PIECE as u8);
            }
        },
    );
}

/// Only an object needs its memory in one piece, not all that are made together.
#[test]
fn many_small_objects_fit_into_scattered_blocks() {
    alone("many_small_objects_fit_into_scattered_blocks", || {
        limit_address_space(512 * MIB);
        // Leaves no free run of more than 1 MiB.
        let other = BlockBudget::new(None);
        let mut kept: Vec<_> = std::iter::from_fn(|| allocate(&other, MIB / BLOCK).ok())
            .enumerate()
            .collect();
        kept.retain(|(index, _)| index % 2 == 0);

        for chunk_bytes in [BLOCK, 2 * MIB] {
            let mut heap = heap(Config {
                chunk_bytes,
                threshold_bytes: usize::MAX,
                ..Config::default()
            });
            const SMALL: usize = 1000;
            let extent = heap.allocation_extent(0, SMALL).unwrap();
            let mut batch = Batch::default();
            batch.add(extent, 8 * MIB / extent).unwrap();
            assert!(!heap.claim(Batch::one(batch.bytes)));
            // Too large for the free runs, though not for the larger chunks.
            assert!(!heap.claim(Batch::one(3 * MIB / 2)));
            assert!(heap.claim(batch));
            heap.claim_after_compaction(batch).unwrap();
            // And all of them can survive.
            let mut roots: Vec<_> = (0..batch.bytes / extent)
                .map(|_| object(&mut heap, SMALL, 3).unwrap())
                .collect();
            collect(&mut heap, &mut roots).unwrap();
            for &object in &roots {
                assert_object(object, SMALL, 3);
            }
            // So can an object of several blocks.
            const MEDIUM: usize = 5 * BLOCK;
            let medium = Batch::one(heap.allocation_extent(0, MEDIUM).unwrap());
            assert!(heap.claim(medium));
            let mut roots = [object(&mut heap, MEDIUM, 4).unwrap()];
            collect(&mut heap, &mut roots).unwrap();
            assert_object(roots[0], MEDIUM, 4);
        }
    });
}

#[test]
fn heaps_that_share_their_chunks_cannot_count_on_the_same_blocks() {
    let config = Config {
        block_limit_bytes: Some(32 * MIB),
        threshold_bytes: usize::MAX,
        ..Config::default()
    };
    let pool = SpareChunkPool::new(&config);
    let mut heaps: Vec<_> = (0..4)
        .map(|_| RawHeap::with_spare_chunks(config, &BYTES, pool.clone()).unwrap())
        .collect();
    const LEN: usize = 3 * MIB;
    let granted = heaps
        .iter_mut()
        .filter_map(|heap| heap.claim(Batch::one(LEN)).then_some(()))
        .count();
    assert!((1..4).contains(&granted), "{granted}");
    // Whoever has a claim can use it, and then everything can survive.
    let mut roots: Vec<_> = heaps[..granted]
        .iter_mut()
        .map(|heap| object(heap, LEN, 5).unwrap())
        .collect();
    let (first, others) = heaps.split_first_mut().unwrap();
    for other in others {
        // SAFETY: the heaps are one graph without edges, used by one thread.
        unsafe { first.absorb_nursery(other).unwrap() };
    }
    collect(first, &mut roots).unwrap();
    roots
        .iter()
        .for_each(|&object| assert_object(object, LEN, 5));
    // The collection ended all claims.
    assert!(heaps[3].claim(Batch::one(LEN)));
}

/// The first nursery is much larger than the later ones, and the old generation
/// starts to grow right after it: its memory must be gone by then.
#[test]
fn a_collection_returns_what_the_next_nursery_does_not_need() {
    alone(
        "a_collection_returns_what_the_next_nursery_does_not_need",
        || {
            for workers in [1, 4] {
                let mut heap = heap(Config {
                    threshold_bytes: 256 * MIB,
                    steady_threshold_bytes: Some(32 * MIB),
                    chunk_bytes: 2 * MIB,
                    workers,
                    ..Config::default()
                });
                let fill = |heap: &mut RawHeap, bytes: usize, len: usize| -> Vec<_> {
                    (0..bytes / len)
                        .map(|_| object(heap, len, 7).unwrap())
                        .collect()
                };
                let before = resident();
                let mut roots = fill(&mut heap, 200 * MIB, 1000);
                assert!(resident() > before + 190 * MIB);
                roots.truncate(20 * MIB / 1000);
                collect(&mut heap, &mut roots).unwrap();
                // 32 MiB of spare chunks, 20 MiB of survivors and some slack.
                assert!(resident() < before + 80 * MIB, "{workers} workers");
                let start = resident();

                // Slabs that compaction empties, and objects with a run each.
                for len in [1000, 300_000, 40 * MIB] {
                    let mut dead = fill(&mut heap, 120 * MIB, len);
                    collect(&mut heap, &mut dead).unwrap();
                    assert!(resident() > start + 80 * MIB);
                    collect(&mut heap, &mut []).unwrap();
                    assert!(resident() < start + 30 * MIB, "{workers} workers, {len}");
                }
            }
        },
    );
}
