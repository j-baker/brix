//! Arrays of 12-byte entries, each with a four-byte pointer, through every kind
//! of collection.
#![cfg(not(feature = "global-alloc"))]

use std::alloc::Layout;
use std::mem::{align_of, size_of};
use std::ptr::NonNull;

use brix_gc::compressed::Compressed;
use brix_gc::range::{BlockBudget, Region, Run};
use brix_gc::raw::{Descriptor, Pruning, RawHeap, Relink, Tracer};
use brix_gc::Config;

type Pointer = NonNull<u8>;

const CELL: usize = 0;
const ENTRIES: usize = 1;

#[repr(C)]
#[derive(Clone, Copy)]
struct Cell {
    id: u64,
    /// An `Entries` object, or none.
    entries: Option<NonNull<Entry>>,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Entry {
    name: u32,
    pos: u32,
    value: Compressed<Cell>,
}
const _: () = assert!(size_of::<Entry>() == 12 && align_of::<Entry>() == 4);

static DESCRIPTORS: [Descriptor; 2] = [
    Descriptor {
        name: "cell",
        fixed_size: Some(size_of::<Cell>()),
        alignment: align_of::<Cell>(),
        trace: trace_cell,
        drop: None,
    },
    Descriptor {
        name: "entries",
        fixed_size: None,
        alignment: align_of::<Entry>(),
        trace: trace_entries,
        drop: None,
    },
];
const _: () = assert!(DESCRIPTORS[CELL].is_compressible());

unsafe fn trace_cell(object: Pointer, _: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: an initialized cell, whose edge starts an `Entries` object.
    unsafe {
        let cell = object.cast::<Cell>().as_ptr();
        if let Some(entries) = (*cell).entries {
            (*cell).entries = Some(tracer.relocate(entries.cast()).cast());
        }
    }
}

unsafe fn trace_entries(object: Pointer, bytes: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: initialized entries, whose values start cells.
    unsafe {
        for index in 0..bytes / size_of::<Entry>() {
            let entry = object.cast::<Entry>().add(index).as_ptr();
            (*entry).value = tracer.relocate_compressed::<Cell, CELL>((*entry).value);
        }
    }
}

fn heap(workers: usize, threshold_bytes: usize) -> RawHeap {
    let config = Config {
        workers,
        threshold_bytes,
        chunk_bytes: 4096,
        cell_kind: Some(CELL),
        ..Config::default()
    };
    let mut heap = RawHeap::new(config, &DESCRIPTORS).unwrap();
    // SAFETY: the callbacks touch nothing but the object they are given.
    unsafe { heap.enable_parallel_tracing() };
    heap
}

fn cell(heap: &mut RawHeap, id: u64, entries: Option<NonNull<Entry>>) -> NonNull<Cell> {
    // SAFETY: initialized before anything else uses the heap.
    unsafe {
        let cell = heap.allocate_slow(CELL, size_of::<Cell>()).unwrap().cast();
        cell.write(Cell { id, entries });
        cell
    }
}

/// A cell with `len` entries, whose values are cells numbered from `first`.
/// Every third value is the one before it again, so that they share targets.
fn set(heap: &mut RawHeap, first: u64, len: usize) -> NonNull<Cell> {
    let mut values = Vec::with_capacity(len);
    for index in 0..len {
        let value = match values.last() {
            Some(&previous) if index % 3 == 2 => previous,
            _ => cell(heap, first + index as u64, None),
        };
        values.push(value);
    }
    // SAFETY: as in `cell`; nothing collects in between.
    let entries = unsafe {
        let entries = heap
            .allocate_slow(ENTRIES, len * size_of::<Entry>())
            .unwrap()
            .cast::<Entry>();
        for (index, value) in values.into_iter().enumerate() {
            entries.add(index).write(Entry {
                name: index as u32,
                pos: index as u32 + 1000,
                value: Compressed::new(value),
            });
        }
        entries
    };
    cell(heap, len as u64, Some(entries))
}

fn check(set: NonNull<Cell>, first: u64, len: usize) {
    // SAFETY: a live set, and nothing collects meanwhile.
    unsafe {
        let Cell { id, entries } = set.read();
        assert_eq!(id, len as u64);
        for index in 0..len {
            let Entry { name, pos, value } = entries.unwrap().add(index).read();
            assert_eq!((name, pos), (index as u32, index as u32 + 1000));
            let shared = usize::from(index % 3 == 2);
            assert_eq!(value.get().read().id, first + (index - shared) as u64);
        }
    }
}

#[test]
#[should_panic(expected = "\"odd cells\" need a size and alignment that are multiples of 8")]
fn cells_that_a_compressed_pointer_cannot_name_are_refused() {
    static ODD: [Descriptor; 1] = [Descriptor {
        name: "odd cells",
        fixed_size: Some(12),
        alignment: 4,
        trace: trace_entries,
        drop: None,
    }];
    let config = Config {
        cell_kind: Some(0),
        ..Config::default()
    };
    let _ = RawHeap::new(config, &ODD);
}

#[derive(Clone, Copy, Debug)]
enum Collection {
    Minor,
    Major,
    /// A major collection that prunes some other kind: entries are traced while
    /// marking and again when pointers are repaired.
    Pruned,
}

fn collect(heap: &mut RawHeap, how: Collection, roots: &mut [NonNull<Cell>]) {
    unsafe fn relink(_: Pointer, _: usize, _: &mut Relink<'_>) {
        unreachable!("no kind is pruned");
    }
    let mut trace = |tracer: &mut Tracer<'_>| {
        for root in &mut *roots {
            // SAFETY: a root is the start of a cell.
            *root = unsafe { tracer.relocate_fixed::<Cell, CELL>(*root) };
        }
    };
    // SAFETY: `roots` are all the pointers that are used afterwards.
    unsafe {
        match how {
            Collection::Minor => heap.collect_minor(&mut trace, |_| {}),
            Collection::Major => heap.collect(&mut trace, |_| {}),
            Collection::Pruned => {
                let pruning = Pruning {
                    minors: false,
                    kinds: &[],
                    context: &(),
                    relink,
                };
                heap.collect_pruned(
                    brix_gc::raw::Collection::Compacting,
                    Some(&pruning),
                    &mut trace,
                    |_| {},
                )
            }
        }
        .unwrap();
    }
}

/// Every length around the size classes of the old generation, and some that
/// need slabs of their own.
fn lengths() -> impl Iterator<Item = usize> {
    (1..=70).chain([127, 128, 1000, 5461, 5462, 20_000])
}

#[test]
fn entries_follow_their_values_through_every_collection() {
    use Collection::*;
    for workers in [1, 4] {
        for first in [Minor, Major, Pruned] {
            let mut heap = heap(workers, 1 << 30);
            let mut roots = Vec::new();
            let mut lens = Vec::new();
            for len in lengths() {
                // The one before it dies, so that compaction has holes to fill.
                set(&mut heap, 0, len);
                roots.push(set(&mut heap, len as u64 * 100_000, len));
                lens.push(len);
            }
            for how in [first, Minor, Major, Minor, Pruned] {
                collect(&mut heap, how, &mut roots);
                for (&root, &len) in roots.iter().zip(&lens) {
                    check(root, len as u64 * 100_000, len);
                }
                // Every other set dies, old by now.
                let mut index = 0;
                roots.retain(|_| (index % 2 == 0, index += 1).0);
                index = 0;
                lens.retain(|_| (index % 2 == 0, index += 1).0);
            }
            if workers > 1 {
                assert_ne!(heap.stats().parallel_collections, 0);
            }
        }
    }
}

/// An automatic major collection of a heap with little garbage leaves its
/// survivors where they are, and frees the slots between them.
#[test]
fn entries_survive_a_sweep_and_reuse_its_holes() {
    for workers in [1, 4] {
        let mut heap = heap(workers, 1 << 19);
        let mut roots: Vec<_> = (0..4000).map(|i| set(&mut heap, i * 10, 9)).collect();
        collect(&mut heap, Collection::Minor, &mut roots);
        assert!(heap.minor_collects_old());
        // One in eight dies, which is too little to compact.
        let mut index = 0;
        roots.retain(|_| (index % 8 != 7, index += 1).0);
        let before = roots.clone();
        collect(&mut heap, Collection::Minor, &mut roots);
        assert_eq!(heap.stats().major_collections, 1);
        assert_eq!(heap.stats().compacted_bytes, 0);
        assert_eq!(roots, before);
        let survivors = roots.len();
        roots.extend((0..500).map(|i| set(&mut heap, 1_000_000 + i * 10, 9)));
        collect(&mut heap, Collection::Minor, &mut roots);
        for (index, &root) in roots.iter().enumerate() {
            let first = match index.checked_sub(survivors) {
                None => (index + index / 7) as u64 * 10,
                Some(new) => 1_000_000 + new as u64 * 10,
            };
            check(root, first, 9);
        }
    }
}

/// The barrier remembers the whole object, whichever of its entries changed.
#[test]
fn an_old_entry_keeps_a_young_value_that_was_written_later() {
    for workers in [1, 4] {
        for len in [1, 2, 9, 1000, 20_000] {
            let mut heap = heap(workers, 1 << 30);
            let mut roots = [set(&mut heap, 0, len)];
            collect(&mut heap, Collection::Minor, &mut roots);
            for index in [0, len / 2, len - 1] {
                let young = cell(&mut heap, 777, None);
                // SAFETY: an initialized entry of a live old object.
                unsafe {
                    let entry = roots[0].as_ref().entries.unwrap().add(index);
                    heap.write_barrier(entry.cast());
                    (*entry.as_ptr()).value = Compressed::new(young);
                }
                collect(&mut heap, Collection::Minor, &mut roots);
                // SAFETY: as above, at its present address.
                unsafe {
                    let entry = roots[0].as_ref().entries.unwrap().add(index).read();
                    assert_ne!(entry.value.get(), young);
                    assert_eq!(entry.value.get().read().id, 777);
                    assert_eq!(entry.pos, index as u32 + 1000);
                }
            }
        }
    }
}

/// An object in heap memory that no heap owns: what a permanent placeholder is.
#[test]
fn a_value_outside_every_heap_is_left_alone() {
    let budget = BlockBudget::new(None);
    let run = Run::allocate(&budget, Region::Cells, Layout::new::<Cell>()).unwrap();
    let permanent = run.pointer().cast::<Cell>();
    // SAFETY: the run outlives every use of the cell.
    unsafe {
        permanent.write(Cell {
            id: 42,
            entries: None,
        });
    }
    for workers in [1, 4] {
        let mut heap = heap(workers, 1 << 30);
        let mut roots = [set(&mut heap, 0, 3)];
        // SAFETY: an initialized entry.
        unsafe {
            let entry = roots[0].as_ref().entries.unwrap().add(1);
            (*entry.as_ptr()).value = Compressed::new(permanent);
        }
        for how in [Collection::Minor, Collection::Major, Collection::Pruned] {
            collect(&mut heap, how, &mut roots);
            // SAFETY: a live set.
            let entry = unsafe { roots[0].as_ref().entries.unwrap().add(1).read() };
            assert_eq!(entry.value.get(), permanent);
        }
    }
    // SAFETY: as above.
    assert_eq!(unsafe { permanent.read().id }, 42);
}
