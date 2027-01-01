//! How much memory a collection needs beside the heap, with brix's allocator.
//! The only test of its binary, because it measures the whole process.
#![cfg(target_os = "linux")]

use std::ptr::NonNull;

use brix_gc::raw::{Descriptor, RawHeap, Tracer};
use brix_gc::Config;

brix_alloc::install!();

unsafe fn trace(_: NonNull<u8>, _: usize, _: &mut Tracer<'_>) {}

static DESCRIPTORS: [Descriptor; 1] = [Descriptor {
    name: "bytes",
    fixed_size: None,
    alignment: 8,
    trace,
    drop: None,
}];

/// From the page tables: the numbers in `statm` can be several MiB off.
fn resident_bytes() -> usize {
    let smaps = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap();
    let line = smaps.lines().find(|line| line.starts_with("Rss:")).unwrap();
    let kibibytes = line.split_whitespace().nth(1).unwrap();
    kibibytes.parse::<usize>().unwrap() * 1024
}

/// A collection is prepared as if everything survived, when the nursery is at
/// its fullest: what it allocates per object adds to the peak of the process.
#[test]
fn preparing_a_collection_takes_less_than_three_bytes_per_small_object() {
    // Large allocations are populated whole, as in brix, but not later on.
    brix_alloc::set_policy(brix_alloc::Policy::Sync).unwrap();
    const OBJECTS: usize = 3_000_000;
    let config = Config {
        workers: 4,
        chunk_bytes: 2 << 20,
        threshold_bytes: usize::MAX,
        ..Config::default()
    };
    let mut heap = RawHeap::new(config, &DESCRIPTORS).unwrap();
    // SAFETY: the objects have no edges, and there are no roots.
    unsafe { heap.enable_parallel_tracing() };
    for _ in 0..OBJECTS {
        // SAFETY: the object is initialized at once.
        unsafe {
            let object = heap.allocate_slow(0, 32).unwrap();
            object.cast::<[u8; 32]>().write([1; 32]);
        }
    }
    let before = resident_bytes();
    let mut prepared = 0;
    // SAFETY: there are no roots.
    unsafe { heap.collect_minor(|_| prepared = resident_bytes(), |_| {}) }.unwrap();
    let per_object = (prepared as f64 - before as f64) / OBJECTS as f64;
    println!("{per_object:.2} bytes per object");
    // Much less means that this no longer measures the tables.
    assert!((1.0..3.0).contains(&per_object), "{per_object:.2} bytes");
}
