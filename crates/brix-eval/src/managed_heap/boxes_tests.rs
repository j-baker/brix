//! Values that do not fit in a cell, through the heap's own operations: numbers and
//! closures whose cell refers to a second object of 8 bytes.

use super::*;
use crate::value::SrcPos;

/// Programs this large are not in any test, but nothing here looks a node up.
const LARGE: GlobalNode = GlobalNode(u32::MAX - 1);
/// The first node that does not fit.
const FIRST_BOXED: GlobalNode = GlobalNode((1 << 27) - 1);

fn config(stress: bool) -> Config {
    Config {
        workers: 1,
        chunk_bytes: 1024,
        stress,
        ..Config::default()
    }
}

/// Runs on a heap that collects when it is asked to, and on one that collects
/// before each allocation.
fn with_each_heap(mut test: impl for<'h> FnMut(&mut Heap<'h>)) {
    for stress in [false, true] {
        with_heap(config(stress), |heap| test(heap)).unwrap();
    }
}

fn collect(heap: &mut Heap<'_>, major: bool) {
    if major {
        heap.collect().unwrap();
    } else {
        heap.collect_minor().unwrap();
    }
}

#[derive(Clone, Copy, Debug)]
enum Number {
    Int(i64),
    Float(f64),
}
use Number::{Float, Int};

impl Number {
    fn value<'r, 'h>(self, roots: &Roots<'r, 'h>) -> ValueRoot<'r, 'h> {
        match self {
            Int(int) => roots.int(int),
            Float(float) => roots.float(float),
        }
    }

    #[track_caller]
    fn check(self, value: ValueView<'_, '_>) {
        let same = match (self, value) {
            (Int(a), ValueView::Int(b)) => a == b,
            (Float(a), ValueView::Float(b)) => a.to_bits() == b.to_bits(),
            _ => false,
        };
        assert!(same, "{self:?} has become something else");
    }
}

fn numbers() -> Vec<Number> {
    let mut numbers = Vec::new();
    for edge in [0, 1 << 32, 1 << 59, -(1 << 59), i64::MIN, i64::MAX] {
        numbers.extend([-1, 0, 1].map(|step| Int(edge.wrapping_add(step))));
    }
    numbers.extend(
        [
            0.0,
            -0.0,
            1.5,
            f64::MIN,
            f64::MIN_POSITIVE,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            -f64::NAN,
            f64::from_bits(0x7ff0_0000_0000_0001),
            f64::from_bits(1),
        ]
        .map(Float),
    );
    numbers
}

#[test]
fn numbers_keep_every_bit_in_cells_lists_and_sets() {
    let numbers = numbers();
    with_each_heap(|heap| {
        heap.with_roots(|heap, roots| {
            let (list, set) = heap.with_roots(|heap, temp| {
                let cells: Vec<_> = numbers
                    .iter()
                    .map(|number| heap.cell(temp, number.value(temp)).unwrap())
                    .collect();
                let list = heap.list(temp, &cells).unwrap();
                let attrs: Vec<_> = (0..)
                    .zip(&cells)
                    .map(|(name, &value)| RootedAttr {
                        name: Symbol(name),
                        pos: SrcPos::NONE,
                        value,
                    })
                    .collect();
                let set = heap
                    .alloc_flat_bindings(temp, SrcPos::NONE, &attrs)
                    .unwrap();
                (roots.copy(list), roots.copy(set))
            });
            for major in [false, false, true, false, true] {
                collect(heap, major);
                let ValueView::List(elements) = heap.view(list) else {
                    panic!("list")
                };
                let set = heap.bindings_view(set);
                assert_eq!(elements.len(), numbers.len());
                for (index, number) in numbers.iter().enumerate() {
                    let element = elements.get(index).unwrap();
                    let attr = set.get(Symbol(index as u32)).unwrap().value;
                    assert!(heap.same_cell_views(element, attr));
                    number.check(heap.read_view(element));
                    number.check(heap.read_whnf(attr.root(roots)).unwrap());
                    number.check(heap.view(heap.value_from_view(roots, element)));
                }
            }
        });
    });
}

/// The cell is old and its number young: only the write barrier tells a minor
/// collection about it.
#[test]
fn an_old_cell_keeps_the_number_it_is_given() {
    with_each_heap(|heap| {
        heap.with_roots(|heap, roots| {
            let cell = heap.cell(roots, roots.null()).unwrap();
            heap.collect().unwrap();
            for number in numbers() {
                for major in [false, true] {
                    heap.store(cell, number.value(roots)).unwrap();
                    number.check(heap.read(cell));
                    collect(heap, major);
                    // New objects take the place of what was wrongly freed.
                    for _ in 0..4 {
                        heap.with_roots(|heap, temp| {
                            heap.cell(temp, temp.float(-1.0)).unwrap();
                        });
                    }
                    number.check(heap.read(cell));
                }
            }
        });
    });
}

#[test]
fn a_dead_number_frees_its_object() {
    with_each_heap(|heap| {
        heap.with_roots(|heap, roots| {
            let cell = heap.cell(roots, roots.float(2.5)).unwrap();
            heap.collect().unwrap();
            assert_eq!(heap.used_bytes(), 16);
            heap.store(cell, roots.int(2)).unwrap();
            heap.collect().unwrap();
            assert_eq!(heap.used_bytes(), 8);
        });
    });
}

fn captured<'r, 'h>(heap: &mut Heap<'h>, roots: &Roots<'r, 'h>, number: i64) -> EnvRoot<'r, 'h> {
    let cell = heap.cell(roots, roots.int(number)).unwrap();
    heap.env(roots, None, &[cell]).unwrap()
}

#[track_caller]
fn check_closure<'h>(heap: &Heap<'h>, value: ValueView<'_, 'h>, node: GlobalNode, number: i64) {
    let (ValueView::Thunk { env, node: found } | ValueView::Lambda { env, node: found }) = value
    else {
        panic!("not a closure")
    };
    assert_eq!(found, node);
    assert!(matches!(heap.read_view(env.get(0).unwrap()), ValueView::Int(n) if n == number));
}

#[test]
fn closures_of_large_programs_survive_in_young_and_old_cells() {
    with_each_heap(|heap| {
        for node in [GlobalNode(FIRST_BOXED.0 - 1), FIRST_BOXED, LARGE] {
            heap.with_roots(|heap, roots| {
                let old = heap.cell(roots, roots.null()).unwrap();
                heap.collect().unwrap();
                let (thunk, function) = heap.with_roots(|heap, temp| {
                    let env = captured(heap, temp, 7);
                    let thunk = heap.thunk_cell(temp, env, node).unwrap();
                    let function = heap.lambda(temp, env, node);
                    let function = heap.cell(temp, function).unwrap();
                    let env = captured(heap, temp, 8);
                    let value = heap.lambda(temp, env, node);
                    heap.store(old, value).unwrap();
                    (roots.copy(thunk), roots.copy(function))
                });
                for major in [false, false, true, true] {
                    collect(heap, major);
                    check_closure(heap, heap.read(thunk), node, 7);
                    check_closure(heap, heap.read(function), node, 7);
                    check_closure(heap, heap.read(old), node, 8);
                    check_closure(heap, heap.view(heap.value(roots, thunk)), node, 7);
                    assert!(heap.read_whnf(thunk).is_none());
                    assert!(heap.read_whnf(function).is_some());
                }
            });
        }
    });
}

/// Restoring a cell follows a failure that may be a lack of memory, so it has to
/// find the object that the cell had.
#[test]
fn restoring_a_closure_of_a_large_program_needs_no_memory() {
    with_each_heap(|heap| {
        heap.with_roots(|heap, roots| {
            let cell = heap.with_roots(|heap, temp| {
                let env = captured(heap, temp, 9);
                roots.copy(heap.thunk_cell(temp, env, LARGE).unwrap())
            });
            // Cell, closure, and what the environment and its variable take.
            heap.collect_minor().unwrap();
            let used = heap.used_bytes();
            for major in [false, true, false, true] {
                heap.with_roots(|heap, temp| {
                    let suspension = claim(heap, temp, cell);
                    assert!(matches!(heap.read(cell), ValueView::Blackhole));
                    collect(heap, major);
                    assert!(matches!(
                        suspension,
                        Suspension::Thunk {
                            node: LARGE,
                            boxed: Some(_),
                            ..
                        }
                    ));
                    let before = heap.allocated_bytes();
                    heap.restore(cell, suspension);
                    assert_eq!(heap.allocated_bytes(), before);
                });
                check_closure(heap, heap.read(cell), LARGE, 9);
                collect(heap, major);
                check_closure(heap, heap.read(cell), LARGE, 9);
                assert_eq!(heap.used_bytes(), used);
            }
        });
    });
}

fn claim<'r, 'h>(
    heap: &mut Heap<'h>,
    roots: &Roots<'r, 'h>,
    cell: CellRoot<'_, 'h>,
) -> Suspension<'r, 'h> {
    #[cfg(not(brix_parallel))]
    return heap.claim(roots, cell).unwrap();
    #[cfg(brix_parallel)]
    match heap.claim(roots, cell) {
        crate::parallel::Claim::Acquired(suspension) => suspension,
        _ => panic!("nobody evaluates it"),
    }
}

/// These allocate a whole set after one check for room.
#[test]
fn sets_of_closures_of_large_programs_are_built_in_one_go() {
    const COUNT: u32 = 20;
    let node = |index: u32| GlobalNode(FIRST_BOXED.0 - COUNT / 2 + index);
    let thunks: Vec<_> = (0..COUNT)
        .map(|index| ThunkAttr {
            name: Symbol(index),
            node: node(index),
        })
        .collect();
    let lazy: Vec<_> = (0..COUNT)
        .map(|index| LazyAttr {
            name: Symbol(index),
            source: match index % 2 {
                0 => LazyAttrSource::Thunk(node(index)),
                // The variable is not initialized, so this one is used.
                _ => LazyAttrSource::Variable {
                    level: 0,
                    displ: 1,
                    fallback: node(index),
                },
            },
        })
        .collect();
    let thunks = FlatThunkPlan::new(SrcPos::NONE, &thunks).unwrap();
    let lazy = FlatLazyPlan::new(SrcPos::NONE, &lazy).unwrap();
    for threshold_bytes in (0..4096).step_by(64) {
        let config = Config {
            threshold_bytes,
            steady_threshold_bytes: Some(threshold_bytes),
            ..config(false)
        };
        with_heap(config, |heap| {
            heap.with_roots(|heap, roots| {
                let uninit = heap.cell(roots, roots.blackhole()).unwrap();
                let number = heap.cell(roots, roots.int(5)).unwrap();
                let env = heap.env(roots, None, &[number, uninit]).unwrap();
                let empty = heap.list(roots, &[]).unwrap();
                let empty = heap.cell(roots, empty).unwrap();
                let sets = [
                    heap.flat_thunk_attrs(roots, env, &thunks).unwrap(),
                    heap.flat_lazy_attrs(roots, env, &lazy, &[], empty, uninit)
                        .unwrap(),
                ];
                for major in [false, true] {
                    for set in sets {
                        let set = heap.bindings_view(set);
                        assert_eq!(set.len(), COUNT as usize);
                        for index in 0..COUNT {
                            let value = set.get(Symbol(index)).unwrap().value;
                            check_closure(heap, heap.read_view(value), node(index), 5);
                        }
                    }
                    collect(heap, major);
                }
            });
        })
        .unwrap();
    }
}

fn limited(bytes: usize) -> Config {
    Config {
        // Each chunk counts as a whole block.
        chunk_bytes: 64 << 10,
        block_limit_bytes: Some(bytes),
        ..config(false)
    }
}

/// Nothing else is allocated in between, so it is up to `store` to collect in time.
#[test]
fn dead_numbers_never_fill_the_heap() {
    const LIMIT: usize = 4 << 20;
    with_heap(limited(LIMIT), |heap| {
        heap.with_roots(|heap, roots| {
            let cell = heap.cell(roots, roots.null()).unwrap();
            for round in 0..3 * LIMIT / size_of::<RawNumber>() {
                heap.store(cell, roots.float(round as f64)).unwrap();
            }
            let last = (3 * LIMIT / size_of::<RawNumber>() - 1) as f64;
            Float(last).check(heap.read(cell));
            assert!(heap.stats().collections > 0);
            heap.collect().unwrap();
            Float(last).check(heap.read(cell));
            heap.store(cell, roots.float(0.5)).unwrap();
            heap.collect().unwrap();
            Float(0.5).check(heap.read(cell));
            assert_eq!(heap.used_bytes(), 16);
        });
    })
    .unwrap();
}

/// A result that has no room for its number leaves the cell as it was, and there is
/// room again once other values are gone.
#[test]
fn a_number_without_room_changes_nothing() {
    const CELLS: usize = 200_000;
    with_heap(limited(4 << 20), |heap| {
        heap.with_roots(|heap, roots| {
            let cell = heap.cell(roots, roots.null()).unwrap();
            heap.with_roots(|heap, temp| {
                // There is room for the cells, but not for a number for each.
                let filling = temp.vector::<CellKind>();
                for _ in 0..CELLS {
                    heap.with_roots(|heap, inner| {
                        filling.push(heap.cell(inner, inner.null()).unwrap());
                    });
                }
                let (error, last) = (0..CELLS)
                    .find_map(|index| {
                        heap.with_roots(|heap, inner| {
                            let cell = filling.get(inner, index).unwrap();
                            let error = heap.store(cell, inner.float(index as f64)).err()?;
                            assert!(matches!(heap.read(cell), ValueView::Null));
                            Some((error, index))
                        })
                    })
                    .unwrap();
                assert!(matches!(error, Error::AddressSpace(_)), "{error:?}");
                for index in 0..last {
                    heap.with_roots(|heap, inner| {
                        let cell = filling.get(inner, index).unwrap();
                        Float(index as f64).check(heap.read(cell));
                    });
                }
                heap.store(cell, temp.int(1)).unwrap();
                assert!(matches!(heap.read(cell), ValueView::Int(1)));
            });
            heap.store(cell, roots.float(0.5)).unwrap();
            heap.collect().unwrap();
            Float(0.5).check(heap.read(cell));
            assert_eq!(heap.used_bytes(), 16);
        });
    })
    .unwrap();
}
