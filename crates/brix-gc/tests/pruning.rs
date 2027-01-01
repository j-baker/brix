//! Pruned collections: frames shared by owners that each name the slots
//! they read, as an evaluator's closures do. A frame's slots are weak, its
//! parent edge is strong, and an owner may also ask for its whole chain.

use brix_gc::raw::{Context, Descriptor, Pruning, RawHeap, Relink, Tracer};
use brix_gc::Config;
use std::mem::{align_of, size_of};
use std::ptr::NonNull;

type Pointer = NonNull<u8>;

const LEAF: usize = 0;
const FRAME: usize = 1;
const OWNER: usize = 2;
const SLOTS: usize = 4;

/// Asks for every slot of every frame in the owner's chain.
const WHOLE_CHAIN: usize = usize::MAX;

#[repr(C)]
#[derive(Clone, Copy)]
struct Leaf {
    value: usize,
}
#[repr(C)]
struct Frame {
    up: Option<Pointer>,
    slots: [Pointer; SLOTS],
}
/// Reads slot `slot` of the frame `up` levels above `frame`.
#[repr(C)]
struct Owner {
    frame: Pointer,
    up: usize,
    slot: usize,
    next: Option<Pointer>,
}

/// What a dead slot is replaced with: an object outside the heap.
struct Dead(Box<Leaf>);
impl Dead {
    const VALUE: usize = 0xdead;
    fn pointer(&self) -> Pointer {
        NonNull::from(&*self.0).cast()
    }
}

unsafe fn trace_nothing(_: Pointer, _: usize, _: &mut Tracer<'_>) {}

unsafe fn trace_frame(object: Pointer, _: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: an initialized frame. While pruning it is only read.
    unsafe {
        let frame = object.cast::<Frame>().as_ptr();
        if tracer.pruning().is_some() && !tracer.is_remembered() {
            if let Some(up) = (*frame).up {
                tracer.relocate(up);
            }
            return;
        }
        if let Some(up) = &mut (*frame).up {
            let edge = *up;
            tracer.visit(up);
            // Given to an old frame, whose owners are not seen.
            if tracer.pruning().is_some() {
                request_whole_chain(edge, *up, tracer);
            }
        }
        for slot in &mut (*frame).slots {
            tracer.visit(slot);
        }
    }
}

unsafe fn request_whole_chain(mut edge: Pointer, mut frame: Pointer, tracer: &mut Tracer<'_>) {
    // SAFETY: weakened survivors, which nothing writes.
    unsafe {
        while tracer.weakens(edge, frame) && tracer.claim_all_fields(frame) {
            let Frame { up, slots } = frame.cast::<Frame>().as_ref();
            for &slot in slots {
                tracer.relocate(slot);
            }
            tracer.count_requests(0, SLOTS);
            let Some(up) = *up else { break };
            edge = up;
            frame = tracer.relocate(up);
        }
    }
}

unsafe fn trace_owner(object: Pointer, _: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: an initialized owner; frames are read from surviving copies.
    unsafe {
        let owner = &mut *object.cast::<Owner>().as_ptr();
        let mut edge = owner.frame;
        tracer.visit(&mut owner.frame);
        if let Some(next) = &mut owner.next {
            tracer.visit(next);
        }
        if tracer.pruning().is_none() {
            return;
        }
        let mut frame = owner.frame;
        if owner.up == WHOLE_CHAIN {
            return request_whole_chain(edge, frame, tracer);
        }
        for _ in 0..owner.up {
            if !tracer.weakens(edge, frame) {
                return;
            }
            edge = frame.cast::<Frame>().as_ref().up.unwrap();
            frame = tracer.relocate(edge);
        }
        if !tracer.weakens(edge, frame) {
            return;
        }
        tracer.relocate(frame.cast::<Frame>().as_ref().slots[owner.slot]);
        tracer.count_requests(owner.up, 1);
    }
}

unsafe fn relink_frame(object: Pointer, bytes: usize, relink: &mut Relink<'_>) {
    assert_eq!(bytes, size_of::<Frame>());
    let dead = relink
        .context()
        .downcast_ref::<Dead>()
        .expect("the context given to this collection")
        .pointer();
    // SAFETY: an initialized frame that this callback has to itself.
    let frame = unsafe { &mut *object.cast::<Frame>().as_ptr() };
    if let Some(up) = &mut frame.up {
        *up = relink.lookup(*up).expect("a live frame keeps its parent");
    }
    for slot in &mut frame.slots {
        let previous = *slot;
        *slot = relink.lookup(previous).unwrap_or(dead);
        relink.count_cleared(usize::from(*slot == dead && previous != dead));
    }
}

const fn fixed<T>(
    name: &'static str,
    trace: unsafe fn(Pointer, usize, &mut Tracer<'_>),
) -> Descriptor {
    Descriptor {
        name,
        fixed_size: Some(size_of::<T>()),
        alignment: align_of::<T>(),
        trace,
        drop: None,
    }
}
static DESCRIPTORS: [Descriptor; 3] = [
    fixed::<Leaf>("leaf", trace_nothing),
    fixed::<Frame>("frame", trace_frame),
    fixed::<Owner>("owner", trace_owner),
];

struct Graph {
    heap: RawHeap,
    dead: Dead,
    /// Whether minor collections prune too.
    minors: bool,
}

impl Graph {
    fn new(config: Config) -> Self {
        let mut heap = RawHeap::new(config, &DESCRIPTORS).unwrap();
        // SAFETY: callbacks write only their own payload, and while pruning
        // read only frames, which nothing writes.
        unsafe { heap.enable_parallel_tracing() };
        Self {
            heap,
            dead: Dead(Box::new(Leaf { value: Dead::VALUE })),
            minors: false,
        }
    }
    fn put<T>(&mut self, kind: usize, value: T) -> Pointer {
        // SAFETY: initialized before anything can collect.
        unsafe {
            let pointer = self.heap.allocate_slow(kind, size_of::<T>()).unwrap();
            pointer.cast::<T>().as_ptr().write(value);
            pointer
        }
    }
    fn frame(&mut self, up: Option<Pointer>, first: usize) -> Pointer {
        let slots = std::array::from_fn(|slot| {
            self.put(
                LEAF,
                Leaf {
                    value: first + slot,
                },
            )
        });
        self.put(FRAME, Frame { up, slots })
    }
    fn owner(&mut self, frame: Pointer, up: usize, slot: usize, next: Option<Pointer>) -> Pointer {
        let owner = Owner {
            frame,
            up,
            slot,
            next,
        };
        self.put(OWNER, owner)
    }
    fn collect(&mut self, major: bool, roots: &mut [Pointer]) {
        let pruning = Pruning {
            minors: self.minors,
            kinds: &[FRAME],
            context: &self.dead as &Context,
            relink: relink_frame,
        };
        let trace = |tracer: &mut Tracer<'_>| {
            for root in roots.iter_mut() {
                // SAFETY: each root names an initialized object, once a pass.
                unsafe { tracer.visit(root) };
            }
        };
        // SAFETY: no payload reference is held across this call.
        unsafe {
            let collection = self.heap.next_collection(major);
            self.heap
                .collect_pruned(collection, Some(&pruning), trace, |_| {})
        }
        .unwrap();
    }
}

fn config(workers: usize) -> Config {
    Config {
        workers,
        chunk_bytes: 4096,
        ..Config::default()
    }
}

fn values(frame: Pointer) -> [usize; SLOTS] {
    // SAFETY: a live frame whose slots name live leaves or the dead one.
    unsafe {
        frame
            .cast::<Frame>()
            .as_ref()
            .slots
            .map(|slot| slot.cast::<Leaf>().as_ref().value)
    }
}
fn frame_of(owner: Pointer) -> Pointer {
    // SAFETY: a live owner.
    unsafe { owner.cast::<Owner>().as_ref().frame }
}
fn up(frame: Pointer) -> Option<Pointer> {
    // SAFETY: a live frame.
    unsafe { frame.cast::<Frame>().as_ref().up }
}

const DEAD: usize = Dead::VALUE;

#[test]
fn a_major_collection_keeps_only_requested_slots() {
    for workers in [1, 4] {
        // The objects are in the nursery the first time around and in the old
        // generation the second, which takes the other half of every lookup.
        for promote_first in [false, true] {
            let mut graph = Graph::new(config(workers));
            let outer = graph.frame(None, 10);
            let inner = graph.frame(Some(outer), 20);
            let mut roots = [
                graph.owner(inner, 0, 1, None),
                graph.owner(inner, 1, 3, None),
            ];
            if promote_first {
                graph.collect(false, &mut roots);
                assert_eq!(values(frame_of(roots[0])), [20, 21, 22, 23]);
                assert_eq!(graph.heap.stats().pruned_fields, 0);
            }
            graph.collect(true, &mut roots);
            let inner = frame_of(roots[0]);
            assert_eq!(frame_of(roots[1]), inner);
            assert_eq!(values(inner), [DEAD, 21, DEAD, DEAD]);
            assert_eq!(values(up(inner).unwrap()), [DEAD, DEAD, DEAD, 13]);
            let stats = graph.heap.stats().clone();
            assert_eq!(stats.pruned_fields, 6);
            assert_eq!(stats.pruning_steps, 1);
            assert_eq!(stats.pruning_requests, 2);
            assert_eq!(stats.last_major_live_bytes, graph.heap.used_bytes());

            // Replaced slots stay replaced and are not counted again.
            graph.collect(true, &mut roots);
            graph.collect(false, &mut roots);
            assert_eq!(values(frame_of(roots[0])), [DEAD, 21, DEAD, DEAD]);
            assert_eq!(graph.heap.stats().pruned_fields, 6);
        }
    }
}

#[test]
fn a_whole_chain_request_keeps_every_slot_above_it() {
    for workers in [1, 4] {
        let mut graph = Graph::new(config(workers));
        let outer = graph.frame(None, 10);
        let middle = graph.frame(Some(outer), 20);
        let inner = graph.frame(Some(middle), 30);
        // Two requests for the shared part: the second stops at the first.
        let mut roots = [
            graph.owner(inner, 0, 0, None),
            graph.owner(middle, WHOLE_CHAIN, 0, None),
            graph.owner(middle, WHOLE_CHAIN, 0, None),
        ];
        graph.collect(true, &mut roots);
        let inner = frame_of(roots[0]);
        let middle = up(inner).unwrap();
        assert_eq!(values(inner), [30, DEAD, DEAD, DEAD]);
        assert_eq!(values(middle), [20, 21, 22, 23]);
        assert_eq!(values(up(middle).unwrap()), [10, 11, 12, 13]);
        assert_eq!(graph.heap.stats().pruning_requests, 1 + 2 * SLOTS);

        // The claim belongs to one collection: without it the slots go.
        graph.collect(true, &mut roots[..1]);
        assert_eq!(
            values(up(frame_of(roots[0])).unwrap()),
            [DEAD, DEAD, DEAD, DEAD]
        );
    }
}

#[test]
fn collections_without_pruning_keep_every_slot() {
    let mut graph = Graph::new(config(1));
    let frame = graph.frame(None, 10);
    let mut root = graph.owner(frame, 0, 2, None);
    // SAFETY: the one root is visited once a pass.
    unsafe {
        graph
            .heap
            .collect(|tracer| tracer.visit(&mut root), |_| {})
            .unwrap();
    }
    assert_eq!(values(frame_of(root)), [10, 11, 12, 13]);
    assert_eq!(graph.heap.stats().pruning_requests, 0);
}

#[test]
fn a_minor_collection_upgraded_to_a_major_prunes() {
    for workers in [1, 4] {
        let mut graph = Graph::new(Config {
            threshold_bytes: 1,
            ..config(workers)
        });
        let frame = graph.frame(None, 10);
        let mut roots = [graph.owner(frame, 0, 2, None)];
        graph.collect(false, &mut roots);
        assert_eq!(values(frame_of(roots[0])), [10, 11, 12, 13]);
        // The old generation is over its budget of one byte now. An automatic
        // major may sweep instead of compacting.
        graph.collect(false, &mut roots);
        assert_eq!(graph.heap.stats().major_collections, 1);
        assert_eq!(values(frame_of(roots[0])), [DEAD, DEAD, 12, DEAD]);
    }
}

#[test]
fn a_minor_collection_prunes_what_it_promotes() {
    for workers in [1, 4] {
        let mut graph = Graph::new(config(workers));
        graph.minors = true;
        let outer = graph.frame(None, 10);
        let mut roots = [graph.owner(outer, 0, 0, None), outer];
        graph.collect(false, &mut roots);
        let outer = roots[1];
        assert_eq!(values(outer), [10, DEAD, DEAD, DEAD]);

        // Young frames under the old one, which keeps what it has: the request
        // that reaches it needs nothing, and none of it is visited.
        let middle = graph.frame(Some(outer), 20);
        let inner = graph.frame(Some(middle), 30);
        let mut roots = [
            graph.owner(inner, 0, 1, None),
            graph.owner(inner, 1, 2, None),
            graph.owner(inner, 2, 0, None),
            graph.owner(outer, WHOLE_CHAIN, 0, None),
        ];
        let before = graph.heap.stats().clone();
        graph.collect(false, &mut roots);
        let inner = frame_of(roots[0]);
        let middle = up(inner).unwrap();
        assert_eq!(values(inner), [DEAD, 31, DEAD, DEAD]);
        assert_eq!(values(middle), [DEAD, DEAD, 22, DEAD]);
        assert_eq!(up(middle), Some(outer));
        assert_eq!(values(outer), [10, DEAD, DEAD, DEAD]);
        let stats = graph.heap.stats();
        assert_eq!(stats.minor_collections, 2);
        assert_eq!(stats.pruned_fields - before.pruned_fields, 6);
        // What nobody asked for was not promoted.
        assert_eq!(
            stats.promoted_bytes - before.promoted_bytes,
            2 * size_of::<Frame>() + 4 * size_of::<Owner>() + 2 * size_of::<Leaf>()
        );
        graph.collect(true, &mut roots[..2]);
        assert_eq!(values(frame_of(roots[0])), [DEAD, 31, DEAD, DEAD]);
    }
}

/// An old owner is only seen by a minor collection if it has changed.
#[test]
fn a_remembered_owner_requests_fields_of_young_frames() {
    for workers in [1, 4] {
        let mut graph = Graph::new(config(workers));
        graph.minors = true;
        let first = graph.frame(None, 10);
        let mut roots = [graph.owner(first, 0, 0, None)];
        graph.collect(false, &mut roots);
        let outer = graph.frame(None, 20);
        let inner = graph.frame(Some(outer), 30);
        graph.heap.write_barrier(roots[0]);
        // SAFETY: a live owner, with its barrier above.
        unsafe {
            let owner = roots[0].cast::<Owner>().as_mut();
            (owner.frame, owner.up, owner.slot) = (inner, 1, 3);
        }
        graph.collect(false, &mut roots);
        let inner = frame_of(roots[0]);
        assert_eq!(values(inner), [DEAD; SLOTS]);
        assert_eq!(values(up(inner).unwrap()), [DEAD, DEAD, DEAD, 23]);
    }
}

#[test]
fn a_remembered_frame_keeps_its_new_values_and_all_of_its_new_parent() {
    for workers in [1, 4] {
        let mut graph = Graph::new(config(workers));
        graph.minors = true;
        let frame = graph.frame(None, 10);
        // Two owners of the old frame. Neither changes, so neither is seen.
        let mut roots = [
            graph.owner(frame, 0, 0, None),
            graph.owner(frame, WHOLE_CHAIN, 0, None),
        ];
        graph.collect(false, &mut roots);
        let frame = frame_of(roots[0]);
        let grandparent = graph.frame(None, 30);
        let parent = graph.frame(Some(grandparent), 20);
        let leaf = graph.put(LEAF, Leaf { value: 99 });
        graph.heap.write_barrier(frame);
        // SAFETY: a live frame, with its barrier above.
        unsafe {
            let frame = frame.cast::<Frame>().as_mut();
            frame.slots[2] = leaf;
            frame.up = Some(parent);
        }
        graph.collect(false, &mut roots);
        assert_eq!(values(frame), [10, 11, 99, 13]);
        let parent = up(frame).unwrap();
        assert_eq!(values(parent), [20, 21, 22, 23]);
        assert_eq!(values(up(parent).unwrap()), [30, 31, 32, 33]);
    }
}

/// A claim made by a minor collection must not pass for one of a later major.
#[test]
fn whole_chain_requests_are_made_again_after_a_minor_collection() {
    for workers in [1, 4] {
        let mut graph = Graph::new(config(workers));
        graph.minors = true;
        let outer = graph.frame(None, 10);
        let inner = graph.frame(Some(outer), 20);
        let mut roots = [graph.owner(inner, WHOLE_CHAIN, 0, None)];
        for major in [false, false, true, true] {
            graph.collect(major, &mut roots);
            let inner = frame_of(roots[0]);
            assert_eq!(values(inner), [20, 21, 22, 23]);
            assert_eq!(values(up(inner).unwrap()), [10, 11, 12, 13]);
        }
    }
}

/// Frames and owners are made between collections of both kinds, and old owners
/// are turned to new frames. Every owner must always find the value it names.
#[test]
fn a_growing_graph_keeps_every_requested_field() {
    for workers in [1, 2, 8] {
        for seed in 1..=8u64 {
            let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut random = |bound: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % bound as u64) as usize
            };
            let mut graph = Graph::new(config(workers));
            graph.minors = true;
            // The roots are owners. What each must read: the values from its
            // frame upwards.
            let mut roots: Vec<Pointer> = Vec::new();
            let mut chains: Vec<Vec<usize>> = Vec::new();
            let mut next = 0;
            for round in 0..40 {
                for _ in 0..60 {
                    // Nest in the frame of an owner that keeps its whole chain,
                    // as running code does, or start afresh.
                    let parent = (!roots.is_empty() && random(8) != 0)
                        .then(|| random(roots.len()))
                        .filter(|&owner| {
                            // SAFETY: a live owner.
                            unsafe { roots[owner].cast::<Owner>().as_ref() }.up == WHOLE_CHAIN
                        });
                    let (mut frame, mut chain) = match parent {
                        Some(owner) => (Some(frame_of(roots[owner])), chains[owner].clone()),
                        None => (None, Vec::new()),
                    };
                    for _ in 0..1 + random(4) {
                        next += SLOTS;
                        frame = Some(graph.frame(frame, next));
                        chain.push(next);
                    }
                    let (frame, slot) = (frame.unwrap(), random(SLOTS));
                    let up = if random(4) == 0 {
                        WHOLE_CHAIN
                    } else {
                        random(chain.len())
                    };
                    if !roots.is_empty() && random(3) == 0 {
                        let index = random(roots.len());
                        graph.heap.write_barrier(roots[index]);
                        // SAFETY: a live owner, with its barrier above.
                        unsafe {
                            let owner = roots[index].cast::<Owner>().as_mut();
                            (owner.frame, owner.up, owner.slot) = (frame, up, slot);
                        }
                        chains[index] = chain;
                    } else {
                        roots.push(graph.owner(frame, up, slot, None));
                        chains.push(chain);
                    }
                }
                graph.collect(round % 7 == 6, &mut roots);
                for (&root, chain) in roots.iter().zip(&chains) {
                    // SAFETY: a live owner.
                    let Owner {
                        up: levels, slot, ..
                    } = *unsafe { root.cast::<Owner>().as_ref() };
                    let mut frame = Some(frame_of(root));
                    for (level, first) in chain.iter().rev().enumerate() {
                        let values = values(frame.expect("a frame for each level"));
                        if levels == WHOLE_CHAIN {
                            assert_eq!(values, std::array::from_fn(|slot| first + slot));
                        } else if level == levels {
                            assert_eq!(values[slot], first + slot);
                        }
                        frame = up(frame.unwrap());
                    }
                    assert_eq!(frame, None);
                }
            }
            let stats = graph.heap.stats();
            assert!(stats.minor_collections > 20 && stats.major_collections >= 5);
            assert!(stats.pruned_fields > 1000, "{}", stats.pruned_fields);
        }
    }
}

/// Many owners over a tree of deep shared chains, checked against a model. With
/// several workers, whole-chain requests race for the same frames.
#[test]
fn random_owners_keep_exactly_the_slots_they_request() {
    const FRAMES: usize = 4000;
    const OWNERS: usize = 6000;
    for workers in [1, 2, 8] {
        for seed in 1..=6u64 {
            let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut random = |bound: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % bound as u64) as usize
            };
            let mut graph = Graph::new(config(workers));
            let mut frames: Vec<Pointer> = Vec::new();
            let mut parents: Vec<Option<usize>> = Vec::new();
            for index in 0..FRAMES {
                // Mostly the previous frame, so that chains get deep.
                let parent = match random(20) {
                    _ if index == 0 => None,
                    0 => Some(random(index)),
                    _ => Some(index - 1),
                };
                let up = parent.map(|parent| frames[parent]);
                frames.push(graph.frame(up, index * SLOTS));
                parents.push(parent);
            }
            let mut wanted = vec![[false; SLOTS]; FRAMES];
            let mut reached = vec![false; FRAMES];
            let mut roots = Vec::new();
            let mut targets = Vec::new();
            for _ in 0..OWNERS {
                let index = random(FRAMES);
                let whole = random(300) == 0;
                let slot = random(SLOTS);
                let mut at = index;
                let mut steps = 0;
                if !whole {
                    for _ in 0..random(6) {
                        let Some(parent) = parents[at] else { break };
                        at = parent;
                        steps += 1;
                    }
                    wanted[at][slot] = true;
                }
                let mut above = Some(index);
                while let Some(frame) = above {
                    if whole {
                        wanted[frame] = [true; SLOTS];
                    } else if reached[frame] {
                        break;
                    }
                    reached[frame] = true;
                    above = parents[frame];
                }
                let up = if whole { WHOLE_CHAIN } else { steps };
                roots.push(graph.owner(frames[index], up, slot, None));
                targets.push(index);
            }
            // Half of the seeds start with everything already promoted, and
            // the others with a graph that spans both generations.
            if seed % 2 == 0 {
                graph.collect(false, &mut roots);
            }
            for _ in 0..2 {
                graph.collect(true, &mut roots);
                for (&root, &target) in roots.iter().zip(&targets) {
                    let mut at = Some((frame_of(root), target));
                    while let Some((frame, index)) = at {
                        let expected: [usize; SLOTS] = std::array::from_fn(|slot| {
                            if wanted[index][slot] {
                                index * SLOTS + slot
                            } else {
                                DEAD
                            }
                        });
                        assert_eq!(values(frame), expected);
                        // Checking a few levels per owner covers every frame.
                        at = (target - index < 8)
                            .then(|| up(frame).zip(parents[index]))
                            .flatten();
                    }
                }
            }
            let leaves: usize = wanted.iter().flatten().filter(|&&slot| slot).count();
            let expected = leaves * size_of::<Leaf>()
                + reached.iter().filter(|&&frame| frame).count() * size_of::<Frame>()
                + OWNERS * size_of::<Owner>();
            assert_eq!(graph.heap.used_bytes(), expected);
        }
    }
}
