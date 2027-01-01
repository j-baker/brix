//! Attributes have four-byte pointers to their values and share their sources: that
//! sets of every size keep their names, positions and values through every kind of
//! collection.

use super::*;
use crate::bindings::FLAT_MAX;
use crate::evaluator::PruneEnvironments;
use crate::{Arena, Evaluator, NullHost};

/// Sizes that end on and between multiples of 8 bytes, the limits of flat sets
/// and leaves, and trees of two and three levels.
const LENGTHS: &[usize] = &[
    0,
    1,
    2,
    3,
    4,
    5,
    7,
    8,
    9,
    16,
    33,
    FLAT_MAX - 1,
    FLAT_MAX,
    FLAT_MAX + 1,
    129,
    1000,
    5000,
];

fn name(index: usize) -> Symbol {
    Symbol(10 + 2 * index as u32)
}

fn pos(index: usize) -> SrcPos {
    SrcPos::at(100 + index as u32)
}

/// The integers from `first`, every `step`th name of them, in one set.
fn set<'r, 'h>(
    heap: &mut Heap<'h>,
    roots: &Roots<'r, 'h>,
    first: usize,
    indices: impl Iterator<Item = usize>,
) -> BindingsRoot<'r, 'h> {
    heap.with_roots(|heap, temp| {
        let attrs: Vec<_> = indices
            .map(|index| RootedAttr {
                name: name(index),
                pos: pos(index),
                value: heap.cell(temp, temp.int((first + index) as i64)).unwrap(),
            })
            .collect();
        let set = managed_bindings::from_sorted(heap, temp, &attrs, SrcPos::at(7)).unwrap();
        roots.copy(set)
    })
}

/// Reads the set by iteration and by name. `value` is what to expect at an index.
fn check<'h>(
    heap: &Heap<'h>,
    set: BindingsRoot<'_, 'h>,
    indices: impl ExactSizeIterator<Item = usize>,
    value: impl Fn(usize) -> i64,
) {
    let view = heap.bindings_view(set);
    assert_eq!(view.len(), indices.len());
    assert_eq!(view.iter().count(), indices.len());
    for (attr, index) in view.iter().zip(indices) {
        let found = view.get(name(index)).expect("a name of the set");
        for attr in [attr, found] {
            assert_eq!((attr.name, attr.pos), (name(index), pos(index)));
            let ValueView::Int(actual) = heap.read_view(attr.value) else {
                panic!("integer")
            };
            assert_eq!(actual, value(index));
        }
        assert!(view.get(Symbol(name(index).0 + 1)).is_none());
    }
}

fn config(workers: usize) -> Config {
    Config {
        workers,
        chunk_bytes: 4096,
        ..Config::default()
    }
}

fn with_evaluator(prune: PruneEnvironments, test: impl FnOnce(&Evaluator<'_>)) {
    let config = crate::Config {
        prune_environments: prune,
        ..crate::Config::default()
    };
    test(&Evaluator::new(&Arena::new(), config, &NullHost));
}

#[test]
fn sets_of_every_size_survive_every_collection() {
    // Pruned collections trace and repair entries in passes of their own.
    for (prune, workers) in [
        (PruneEnvironments::Never, 1),
        (PruneEnvironments::Never, 4),
        (PruneEnvironments::InMajors, 1),
        (PruneEnvironments::InMajors, 4),
        (PruneEnvironments::Always, 1),
        (PruneEnvironments::Always, 4),
    ] {
        with_evaluator(prune, |evaluator| {
            with_owned_heap(config(workers), |mut heap| {
                heap.follow_code(evaluator);
                heap.with_roots(|heap, roots| {
                    let mut sets = Vec::new();
                    for &len in LENGTHS {
                        // The first of each pair dies, which leaves holes.
                        heap.with_roots(|heap, temp| {
                            set(heap, temp, 0, 0..len);
                        });
                        sets.push((set(heap, roots, len, 0..len), len));
                    }
                    for major in [false, true, false, true] {
                        if major {
                            heap.collect().unwrap();
                        } else {
                            heap.collect_minor().unwrap();
                        }
                        for &(set, len) in &sets {
                            check(heap, set, 0..len, |index| (len + index) as i64);
                        }
                    }
                    assert_eq!(heap.stats().minor_collections, 2);
                    assert_eq!(heap.stats().major_collections, 2);
                });
            })
            .unwrap();
        });
    }
}

/// An automatic major collection that finds little garbage moves nothing.
#[test]
fn sets_survive_a_sweep() {
    for workers in [1, 4] {
        let config = Config {
            threshold_bytes: 1 << 20,
            ..config(workers)
        };
        with_owned_heap(config, |mut heap| {
            heap.with_roots(|heap, roots| {
                let mut sets = Vec::new();
                let mut first = 0;
                while heap.stats().major_collections == 0 {
                    // One set in eight dies.
                    for len in [1, 2, 9, 40, FLAT_MAX, 65, 200] {
                        sets.push((set(heap, roots, first, 0..len), len, first));
                        first += len;
                    }
                    heap.with_roots(|heap, temp| {
                        set(heap, temp, 0, 0..9);
                    });
                }
                assert_eq!(heap.stats().compacted_bytes, 0);
                heap.collect_minor().unwrap();
                for (set, len, first) in sets {
                    check(heap, set, 0..len, |index| (first + index) as i64);
                }
            });
        })
        .unwrap();
    }
}

/// Collecting at every allocation, `//` copies attributes between sets of every
/// shape without reading their values.
#[test]
fn updates_keep_the_values_and_positions_of_both_sides() {
    const LEN: usize = 300;
    for (left, right) in [
        (0..5, 3..9),
        (0..40, 30..64),
        (0..40, 30..65),
        (0..LEN, 150..153),
        (150..153, 0..LEN),
        (0..200, 100..LEN),
        (0..100, 200..LEN),
    ] {
        for stress in [false, true] {
            let config = Config {
                stress,
                ..config(1)
            };
            with_owned_heap(config, |mut heap| {
                heap.with_roots(|heap, roots| {
                    let a = set(heap, roots, 1000, left.clone());
                    let b = set(heap, roots, 2000, right.clone());
                    let union = managed_bindings::update(heap, roots, a, b).unwrap();
                    let indices: Vec<_> = (0..LEN)
                        .filter(|index| left.contains(index) || right.contains(index))
                        .collect();
                    let value = |index: usize| {
                        let first = if right.contains(&index) { 2000 } else { 1000 };
                        (first + index) as i64
                    };
                    check(heap, union, indices.iter().copied(), value);
                    heap.collect_minor().unwrap();
                    check(heap, union, indices.iter().copied(), value);
                    heap.collect().unwrap();
                    check(heap, union, indices.iter().copied(), value);
                });
            })
            .unwrap();
        }
    }
}

/// A set's cells change when they are evaluated, long after the set was built.
#[test]
fn old_sets_see_values_that_are_written_later() {
    for workers in [1, 4] {
        for len in [1, 2, FLAT_MAX, 1000] {
            with_owned_heap(config(workers), |mut heap| {
                heap.with_roots(|heap, roots| {
                    let outer = set(heap, roots, 0, 0..len);
                    heap.collect_minor().unwrap();
                    let last = heap
                        .bindings_view(outer)
                        .get(name(len - 1))
                        .unwrap()
                        .value
                        .root(roots);
                    // The old cell's value is a young set, the only way to its
                    // own cells.
                    heap.with_roots(|heap, temp| {
                        let inner = set(heap, temp, 500, 0..3);
                        let value = heap.bindings_value(temp, inner);
                        heap.store(last, value).unwrap();
                    });
                    for major in [false, true] {
                        if major {
                            heap.collect().unwrap();
                        } else {
                            heap.collect_minor().unwrap();
                        }
                        let view = heap.bindings_view(outer);
                        let value = view.get(name(len - 1)).unwrap().value;
                        let ValueView::Attrs(inner) = heap.read_view(value) else {
                            panic!("set")
                        };
                        check(heap, inner.root(roots), 0..3, |index| 500 + index as i64);
                    }
                });
            })
            .unwrap();
        }
    }
}

/// A cleared variable is never read, but if one were, storing it must give the
/// error that explains it, not one about its address. It is not in any heap.
#[test]
fn the_placeholder_of_cleared_variables_can_be_an_attribute() {
    with_owned_heap(config(1), |mut heap| {
        heap.with_roots(|heap, roots| {
            #[cfg(not(brix_parallel))]
            let dead = heap.environments.dead_cell();
            #[cfg(brix_parallel)]
            let dead = heap.shared.environments.lock().unwrap().dead_cell();
            let attr = RootedAttr {
                name: name(0),
                pos: pos(0),
                value: roots.push::<CellKind>(dead),
            };
            let set = heap
                .alloc_flat_bindings(roots, SrcPos::at(7), &[attr])
                .unwrap();
            for major in [false, true] {
                if major {
                    heap.collect().unwrap();
                } else {
                    heap.collect_minor().unwrap();
                }
                let attr = heap.bindings_view(set).get(name(0)).unwrap();
                assert_eq!(attr.value.pointer, dead);
                assert_eq!(attr.pos, pos(0));
            }
        });
    })
    .unwrap();
}

/// Every other attribute of a block has one of `sources`, in turn.
fn attrs_from<'r, 'h>(
    value: CellRoot<'r, 'h>,
    names: std::ops::Range<usize>,
    sources: &[SrcPos],
) -> Vec<RootedAttr<'r, 'h>> {
    names
        .map(|index| {
            let source = sources[index % sources.len()].source();
            RootedAttr {
                name: name(index),
                pos: SrcPos::new(source, name(index)),
                value,
            }
        })
        .collect()
}

fn literal(node: u32) -> (SrcPos, SrcPos) {
    let node = GlobalNode(node);
    let itself = Source::itself(node).unwrap();
    let attribute = Source::defined_by(node).unwrap();
    (
        SrcPos::new(itself, Symbol(0)),
        SrcPos::new(attribute, Symbol(0)),
    )
}

fn sources_after<'h>(heap: &Heap<'h>, set: BindingsRoot<'_, 'h>) -> usize {
    let view = heap.bindings_view(set);
    // SAFETY: the header of a set, in a borrowed heap.
    unsafe { view.pointer.as_ref() }.pos.entries_after()
}

#[test]
fn a_block_lists_sources_only_if_it_has_to() {
    let (itself, attribute) = literal(5);
    let (_, other) = literal(6);
    let offset = SrcPos::at(9);
    // The set's position, its attributes' sources, and what that takes.
    let cases: &[(SrcPos, &[SrcPos], usize)] = &[
        (itself, &[attribute], 0),
        (SrcPos::NONE, &[attribute], 0),
        (SrcPos::NONE, &[offset], 0),
        (SrcPos::NONE, &[SrcPos::NONE], 0),
        (itself, &[other], 2),
        (itself, &[SrcPos::NONE], 2),
        (itself, &[attribute, offset], 3),
        (offset, &[attribute], 2),
        (offset, &[offset], 2),
        (SrcPos::NONE, &[attribute, other], 2),
        (SrcPos::NONE, &[attribute, SrcPos::NONE, offset], 3),
    ];
    with_owned_heap(config(1), |mut heap| {
        heap.with_roots(|heap, roots| {
            let value = heap.cell(roots, roots.int(1)).unwrap();
            for &(own, sources, after) in cases {
                for len in [sources.len(), 7, 8, FLAT_MAX] {
                    let attrs = attrs_from(value, 0..len, sources);
                    let set = heap.alloc_flat_bindings(roots, own, &attrs).unwrap();
                    heap.collect().unwrap();
                    assert_eq!(sources_after(heap, set), after, "{own:?} {sources:?}");
                    let view = heap.bindings_view(set);
                    assert_eq!(view.pos(), own);
                    for (found, attr) in view.iter().zip(&attrs) {
                        assert_eq!((found.name, found.pos), (attr.name, attr.pos));
                    }
                }
            }
            // An empty set can have a position too, and keep it.
            for own in [itself, offset, SrcPos::NONE] {
                let set = heap.alloc_flat_bindings(roots, own, &[]).unwrap();
                assert_eq!(heap.bindings_view(set).pos(), own);
            }
        });
    })
    .unwrap();
}

/// Otherwise a set that is updated over and over, as overlays do, would collect the
/// sources of everything it ever contained.
#[test]
fn an_update_drops_the_sources_of_what_it_replaces() {
    for len in [8, 200] {
        with_owned_heap(config(1), |mut heap| {
            heap.with_roots(|heap, roots| {
                let value = heap.cell(roots, roots.int(1)).unwrap();
                let mut set = None;
                for round in 0..300 {
                    let attrs = attrs_from(value, 0..len, &[literal(round).1]);
                    let new =
                        managed_bindings::from_sorted(heap, roots, &attrs, SrcPos::NONE).unwrap();
                    set = Some(match set {
                        Some(old) => managed_bindings::update(heap, roots, old, new).unwrap(),
                        None => new,
                    });
                }
                let set = set.unwrap();
                let view = heap.bindings_view(set);
                for attr in view.iter() {
                    assert_eq!(attr.pos, SrcPos::new(literal(299).1.source(), attr.name));
                }
                if len <= FLAT_MAX {
                    assert_eq!(sources_after(heap, set), 0);
                }
            });
        })
        .unwrap();
    }
}

/// Leaves are filled by size, and a source costs as much as half an attribute.
#[test]
fn merged_leaves_keep_to_their_size() {
    for distinct in [1, 3, 20, 1000] {
        with_owned_heap(config(1), |mut heap| {
            heap.with_roots(|heap, roots| {
                let value = heap.cell(roots, roots.int(1)).unwrap();
                let sources: Vec<_> = (0..distinct).map(|node| literal(node).1).collect();
                let all = attrs_from(value, 0..1000, &sources);
                let half = |first| all.iter().copied().skip(first).step_by(2);
                let (even, odd): (Vec<_>, Vec<_>) = (half(0).collect(), half(1).collect());
                let left = managed_bindings::from_sorted(heap, roots, &even, SrcPos::NONE).unwrap();
                let right = managed_bindings::from_sorted(heap, roots, &odd, SrcPos::NONE).unwrap();
                let union = managed_bindings::update(heap, roots, left, right).unwrap();
                let mut cursor = BindingsLeafCursor::new(heap.bindings_view(union));
                let mut leaves = 0;
                while !cursor.leaf.is_empty() {
                    leaves += 1;
                    let listed = match cursor.sources.len() {
                        1 => 0,
                        sources => sources,
                    };
                    let bytes = block_bytes(cursor.leaf.len(), listed).unwrap();
                    assert!(bytes <= LEAF_BYTES, "{bytes}");
                    cursor.consume(cursor.leaf.len());
                }
                assert!(leaves <= 1000_usize.div_ceil(FULL_LEAF_MIN), "{leaves}");
                let view = heap.bindings_view(union);
                assert_eq!(view.len(), all.len());
                for (found, attr) in view.iter().zip(&all) {
                    assert_eq!((found.name, found.pos), (attr.name, attr.pos));
                    assert_eq!(view.get(attr.name).unwrap().pos, attr.pos);
                }
            });
        })
        .unwrap();
    }
}

#[test]
#[should_panic(expected = "given to an attribute called")]
fn a_definition_cannot_be_the_source_of_another_name() {
    with_owned_heap(config(1), |mut heap| {
        heap.with_roots(|heap, roots| {
            let value = heap.cell(roots, roots.int(1)).unwrap();
            let pos = SrcPos::new(literal(5).1.source(), name(0));
            let attr = RootedAttr {
                name: name(1),
                pos,
                value,
            };
            let _ = heap.alloc_flat_bindings(roots, SrcPos::NONE, &[attr]);
        });
    })
    .unwrap();
}

#[test]
fn a_block_takes_eight_bytes_for_each_attribute() {
    for len in 0..=FLAT_MAX {
        assert_eq!(block_bytes(len, 0).unwrap(), 8 + 8 * len);
        for listed in 1..=len {
            let bytes = (8 + 8 * len + 4 * listed).next_multiple_of(8);
            assert_eq!(block_bytes(len, listed).unwrap(), bytes);
        }
    }
    assert_eq!(block_bytes(LEAF_MAX, 0).unwrap(), LEAF_BYTES);
}
