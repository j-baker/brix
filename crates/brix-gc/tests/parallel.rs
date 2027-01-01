#![cfg(not(target_family = "wasm"))]
use brix_gc::raw::{Descriptor, RawHeap, Tracer};
use brix_gc::Config;
use std::cell::Cell;
use std::mem::{align_of, size_of};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread::{self, ThreadId};

type Pointer = NonNull<u8>;
#[repr(C)]
struct Node {
    left: Option<Pointer>,
    right: Option<Pointer>,
    value: usize,
}
struct Owned {
    drops: Rc<Cell<usize>>,
    thread: ThreadId,
}
impl Drop for Owned {
    fn drop(&mut self) {
        assert_eq!(thread::current().id(), self.thread);
        self.drops.set(self.drops.get() + 1);
    }
}
static THREADS: Mutex<Vec<ThreadId>> = Mutex::new(Vec::new());
unsafe fn trace_node(p: Pointer, _: usize, t: &mut Tracer<'_>) {
    // SAFETY: exact initialized Node payload; each callback owns its fields.
    unsafe {
        let node = &mut *p.cast::<Node>().as_ptr();
        if let Some(left) = &mut node.left {
            *left = t.relocate_fixed::<Node, 0>(left.cast()).cast();
        }
        if let Some(right) = &mut node.right {
            t.visit(right);
        }
        if node.value % 128 == 0 {
            let id = thread::current().id();
            let mut threads = THREADS.lock().unwrap();
            if !threads.contains(&id) {
                threads.push(id);
            }
        }
    }
}
unsafe fn trace_none(_: Pointer, _: usize, _: &mut Tracer<'_>) {}
unsafe fn drop_owned(p: Pointer, _: usize) {
    // SAFETY: this dead payload still owns exactly one Rc reference.
    unsafe { p.cast::<Owned>().as_ptr().drop_in_place() };
}
static DESCRIPTORS: [Descriptor; 4] = [
    Descriptor {
        name: "node",
        fixed_size: Some(size_of::<Node>()),
        alignment: align_of::<Node>(),
        trace: trace_node,
        drop: None,
    },
    Descriptor {
        name: "owned",
        fixed_size: Some(size_of::<Owned>()),
        alignment: align_of::<Owned>(),
        trace: trace_none,
        drop: Some(drop_owned),
    },
    Descriptor {
        name: "variable bytes",
        fixed_size: None,
        alignment: 64,
        trace: trace_none,
        drop: None,
    },
    Descriptor {
        name: "tiny",
        fixed_size: Some(1),
        alignment: 1,
        trace: trace_none,
        drop: None,
    },
];
fn heap(workers: usize) -> RawHeap {
    let mut heap = RawHeap::new(
        Config {
            workers,
            threshold_bytes: 1024 * 1024,
            chunk_bytes: 4096,
            ..Config::default()
        },
        &DESCRIPTORS,
    )
    .unwrap();
    // SAFETY: callbacks touch only their payload and a synchronized test log.
    unsafe { heap.enable_parallel_tracing() };
    heap
}
unsafe fn node(
    heap: &mut RawHeap,
    value: usize,
    left: Option<Pointer>,
    right: Option<Pointer>,
) -> Pointer {
    // SAFETY: initialize every field before collection can happen.
    unsafe {
        let p = heap.allocate_slow(0, size_of::<Node>()).unwrap();
        p.cast::<Node>().as_ptr().write(Node { left, right, value });
        p
    }
}

#[test]
fn sharing_cycles_remembered_edges_and_compaction_use_workers() {
    THREADS.lock().unwrap().clear();
    let mut heap = heap(4);
    let mut roots = Vec::new();
    unsafe {
        let common = node(&mut heap, 999_999, None, None);
        for i in 0..16_384 {
            let p = node(&mut heap, i, Some(common), Some(common));
            roots.push(p);
        }
        (*common.cast::<Node>().as_ptr()).left = Some(common);
        let original_common = common;
        let mut weak = Some(common);
        heap.collect_minor(
            |t| {
                for p in &mut roots {
                    t.visit(p);
                }
            },
            |r| weak = weak.and_then(|p| r.lookup(p)),
        )
        .unwrap();
        assert_eq!(heap.stats().last_collection_workers, 4);
        assert!(
            THREADS.lock().unwrap().len() > 1,
            "large graph must execute callbacks on multiple threads"
        );
        let common = (*roots[0].cast::<Node>().as_ptr()).left.unwrap();
        assert_ne!(common, original_common);
        assert_eq!(weak, Some(common));
        for (i, &p) in roots.iter().enumerate() {
            let n = p.cast::<Node>().as_ref();
            assert_eq!(n.value, i);
            assert_eq!(n.left, Some(common));
            assert_eq!(n.right, Some(common));
        }
        assert_eq!(common.cast::<Node>().as_ref().left, Some(common));
        // Every old root points back into a new batch, with shared young nodes.
        for (i, &root) in roots.iter().take(2048).enumerate() {
            let young = node(&mut heap, 50_000 + i, Some(root), Some(common));
            (*root.cast::<Node>().as_ptr()).right = Some(young);
            heap.write_barrier(root);
        }
        heap.collect_minor(
            |t| {
                for p in &mut roots {
                    t.visit(p);
                }
            },
            |_| {},
        )
        .unwrap();
        for (i, &root) in roots.iter().take(2048).enumerate() {
            let young = root.cast::<Node>().as_ref().right.unwrap();
            assert_eq!(young.cast::<Node>().as_ref().value, 50_000 + i);
            assert_eq!(young.cast::<Node>().as_ref().left, Some(root));
        }
        roots.truncate(512);
        heap.collect(
            |t| {
                for p in &mut roots {
                    t.visit(p);
                }
            },
            |_| {},
        )
        .unwrap();
        for (i, &p) in roots.iter().enumerate() {
            assert_eq!(p.cast::<Node>().as_ref().value, i);
            let young = p.cast::<Node>().as_ref().right.unwrap();
            assert_eq!(young.cast::<Node>().as_ref().left, Some(p));
        }
    }
}

#[test]
fn interiors_tiny_forwarding_and_thread_affine_drops() {
    for workers in [1, 2, 4, 8] {
        let drops = Rc::new(Cell::new(0));
        let mut heap = heap(workers);
        let mut owned = Vec::new();
        let mut bytes = Vec::new();
        let mut tiny = Vec::new();
        unsafe {
            for i in 0..513 {
                let p = heap.allocate_slow(1, size_of::<Owned>()).unwrap();
                p.cast::<Owned>().as_ptr().write(Owned {
                    drops: drops.clone(),
                    thread: thread::current().id(),
                });
                if i % 3 != 0 {
                    owned.push(p);
                }
                let len = i * 17 + 1;
                let p = heap.allocate_slow(2, len).unwrap();
                p.as_ptr().write_bytes((i % 251) as u8, len);
                bytes.push((NonNull::new_unchecked(p.as_ptr().add(len - 1)), i, len));
                let p = heap.allocate_slow(3, 1).unwrap();
                p.as_ptr().write((i % 251) as u8);
                tiny.push((p, p));
            }
            let caller = thread::current().id();
            heap.collect_minor(
                |t| {
                    assert_eq!(thread::current().id(), caller);
                    for p in &mut owned {
                        t.visit(p);
                    }
                    for (p, _, _) in &mut bytes {
                        t.visit(p);
                    }
                    for (a, b) in &mut tiny {
                        t.visit(a);
                        t.visit(b);
                    }
                },
                |_| assert_eq!(thread::current().id(), caller),
            )
            .unwrap();
            assert_eq!(drops.get(), 171);
            heap.collect(
                |t| {
                    for p in &mut owned {
                        t.visit(p);
                    }
                    for (p, _, _) in &mut bytes {
                        t.visit(p);
                    }
                    for (a, b) in &mut tiny {
                        t.visit(a);
                        t.visit(b);
                    }
                },
                |_| {},
            )
            .unwrap();
            for (p, i, len) in bytes {
                assert_eq!(p.as_ptr().read(), (i % 251) as u8);
                let start = p.as_ptr().sub(len - 1);
                assert_eq!(start as usize % 64, 0);
                assert_eq!(start.read(), (i % 251) as u8);
            }
            for (i, (a, b)) in tiny.into_iter().enumerate() {
                assert_eq!(a, b);
                assert_eq!(a.as_ptr().read(), (i % 251) as u8);
            }
        }
        drop(heap);
        assert_eq!(drops.get(), 513);
        assert_eq!(Rc::strong_count(&drops), 1);
    }
}

/// Starts a variable object and repeats its length, so that the callbacks can
/// check the length the collector recorded for it.
#[repr(C)]
struct Header {
    bytes: usize,
    next: Option<Pointer>,
}
struct Measured {
    owner: Pointer,
    last: Pointer,
    bytes: usize,
    fill: u8,
}
// Both sides of the largest object that shares a slab and of the 16-bit limit,
// and one object too large for an ordinary slab.
const SIZES: [usize; 6] = [32_760, 32_768, 32_776, 65_535, 65_536, (1 << 20) + 13];
// Used by one test only. Callbacks must not unwind, so they count instead.
static WRONG_LENGTHS: AtomicUsize = AtomicUsize::new(0);
static MEASURED_DROPS: AtomicUsize = AtomicUsize::new(0);
unsafe fn trace_measured(p: Pointer, bytes: usize, t: &mut Tracer<'_>) {
    // SAFETY: every payload starts with an initialized Header, which this
    // callback owns.
    unsafe {
        let header = &mut *p.cast::<Header>().as_ptr();
        if header.bytes != bytes {
            WRONG_LENGTHS.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(next) = &mut header.next {
            t.visit(next);
        }
    }
}
unsafe fn drop_measured(p: Pointer, bytes: usize) {
    // SAFETY: a dead payload still starts with its Header.
    if unsafe { p.cast::<Header>().as_ref() }.bytes != bytes {
        WRONG_LENGTHS.fetch_add(1, Ordering::Relaxed);
    }
    MEASURED_DROPS.fetch_add(1, Ordering::Relaxed);
}
static MEASURED: [Descriptor; 1] = [Descriptor {
    name: "measured",
    fixed_size: None,
    alignment: align_of::<Header>(),
    trace: trace_measured,
    drop: Some(drop_measured),
}];

/// One object of each size, in a cycle of edges to each other's last byte.
unsafe fn measured_round(heap: &mut RawHeap, round: usize) -> Vec<Measured> {
    let mut objects = Vec::new();
    // SAFETY: each payload is initialized before the next allocation, and no
    // collection happens here.
    unsafe {
        for (i, &bytes) in SIZES.iter().enumerate() {
            let owner = heap.allocate_slow(0, bytes).unwrap();
            let fill = u8::try_from(round * SIZES.len() + i).unwrap();
            owner.as_ptr().write_bytes(fill, bytes);
            owner
                .cast::<Header>()
                .as_ptr()
                .write(Header { bytes, next: None });
            objects.push(Measured {
                owner,
                last: owner.add(bytes - 1),
                bytes,
                fill,
            });
        }
        for (i, object) in objects.iter().enumerate() {
            let next = objects[(i + 1) % objects.len()].last;
            (*object.owner.cast::<Header>().as_ptr()).next = Some(next);
        }
    }
    objects
}
unsafe fn visit_rounds(rounds: &mut [Vec<Measured>], t: &mut Tracer<'_>) {
    for object in rounds.iter_mut().flatten() {
        // The interior pointer comes first, so it is what finds the object.
        // SAFETY: both slots point into a live object of the traced heap.
        unsafe {
            t.visit(&mut object.last);
            t.visit(&mut object.owner);
        }
    }
}
fn owners(rounds: &[Vec<Measured>]) -> Vec<Pointer> {
    rounds.iter().flatten().map(|object| object.owner).collect()
}
unsafe fn check_contents(object: &Measured) {
    // SAFETY: the caller passes a live object.
    unsafe {
        assert_eq!(object.last, object.owner.add(object.bytes - 1));
        assert_eq!(object.owner.cast::<Header>().as_ref().bytes, object.bytes);
        let body = std::slice::from_raw_parts(
            object.owner.add(size_of::<Header>()).as_ptr(),
            object.bytes - size_of::<Header>(),
        );
        assert!(
            body == vec![object.fill; body.len()],
            "contents of an object of {} bytes",
            object.bytes
        );
    }
}
unsafe fn check_rounds(rounds: &[Vec<Measured>]) {
    for round in rounds {
        for (i, object) in round.iter().enumerate() {
            // SAFETY: the caller roots every object of these rounds.
            unsafe {
                check_contents(object);
                assert_eq!(
                    object.owner.cast::<Header>().as_ref().next,
                    Some(round[(i + 1) % round.len()].last)
                );
            }
        }
    }
    assert_eq!(WRONG_LENGTHS.load(Ordering::Relaxed), 0);
}

#[test]
fn lengths_around_the_shared_slab_limit_survive_every_kind_of_collection() {
    for workers in [1, 4] {
        MEASURED_DROPS.store(0, Ordering::Relaxed);
        let mut heap = RawHeap::new(
            Config {
                workers,
                threshold_bytes: 1 << 20,
                ..Config::default()
            },
            &MEASURED,
        )
        .unwrap();
        // SAFETY: callbacks touch only their payload and atomic counters. All
        // live objects are rooted, or reached from a root with a barrier.
        unsafe {
            heap.enable_parallel_tracing();
            let mut rounds: Vec<_> = (0..8).map(|i| measured_round(&mut heap, i)).collect();
            heap.collect_minor(|t| visit_rounds(&mut rounds, t), |_| {})
                .unwrap();
            assert_eq!(heap.stats().last_collection_workers, workers);
            assert_eq!(heap.stats().major_collections, 0);
            check_rounds(&rounds);

            // The old generation is over its budget and stays dense, so this
            // is a major collection that sweeps in place.
            rounds.remove(3);
            let before = owners(&rounds);
            heap.collect_minor(|t| visit_rounds(&mut rounds, t), |_| {})
                .unwrap();
            assert_eq!(heap.stats().major_collections, 1);
            assert_eq!(heap.stats().compacted_bytes, 0);
            assert_eq!(MEASURED_DROPS.load(Ordering::Relaxed), SIZES.len());
            assert_eq!(owners(&rounds), before);
            check_rounds(&rounds);

            // Promote into the swept slots.
            rounds.extend((8..10).map(|i| measured_round(&mut heap, i)));
            heap.collect_minor(|t| visit_rounds(&mut rounds, t), |_| {})
                .unwrap();
            assert_eq!(heap.stats().major_collections, 1);
            check_rounds(&rounds);

            // Leave gaps, which compaction closes.
            rounds = rounds.into_iter().step_by(3).collect();
            heap.collect(|t| visit_rounds(&mut rounds, t), |_| {})
                .unwrap();
            assert_eq!(heap.stats().major_collections, 2);
            assert_eq!(heap.stats().last_collection_workers, workers);
            assert!(heap.stats().compacted_bytes > 0);
            check_rounds(&rounds);

            // The barrier is given an object's last byte, which it ignores if
            // the recorded length is too short. Nothing else retains these.
            let young = measured_round(&mut heap, 10);
            for (old, young) in rounds[0].iter().zip(&young) {
                heap.write_barrier(old.last);
                (*old.owner.cast::<Header>().as_ptr()).next = Some(young.last);
            }
            heap.collect_minor(|t| visit_rounds(&mut rounds, t), |_| {})
                .unwrap();
            assert_eq!(heap.stats().major_collections, 2);
            for (old, young) in rounds[0].iter().zip(&young) {
                check_contents(old);
                let last = old.owner.cast::<Header>().as_ref().next.unwrap();
                assert_ne!(last, young.last, "the young object was promoted");
                check_contents(&Measured {
                    owner: last.sub(young.bytes - 1),
                    last,
                    ..*young
                });
            }
            check_rounds(&rounds[1..]);

            heap.collect(|_| {}, |_| {}).unwrap();
            assert_eq!(heap.used_bytes(), 0);
            assert_eq!(heap.capacity_bytes(), 0);
        }
        assert_eq!(WRONG_LENGTHS.load(Ordering::Relaxed), 0);
        assert_eq!(MEASURED_DROPS.load(Ordering::Relaxed), 11 * SIZES.len());
    }
}
