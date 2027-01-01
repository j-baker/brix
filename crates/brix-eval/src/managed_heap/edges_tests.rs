//! Lists and applications store their cells as four-byte pointers.

use super::*;

const LENGTHS: &[usize] = &[0, 1, 2, 3, 4, 5, 63, 64, 65, 1001, 20_001];

fn config(workers: usize, stress: bool) -> Config {
    Config {
        workers,
        stress,
        chunk_bytes: 4096,
        ..Config::default()
    }
}

fn collect(heap: &mut Heap<'_>, major: bool) {
    if major {
        heap.collect().unwrap();
    } else {
        heap.collect_minor().unwrap();
    }
}

fn list<'r, 'h>(
    heap: &mut Heap<'h>,
    roots: &Roots<'r, 'h>,
    values: Range<usize>,
) -> ValueRoot<'r, 'h> {
    heap.with_roots(|heap, temp| {
        let cells: Vec<_> = values
            .map(|value| heap.cell(temp, temp.int(value as i64)).unwrap())
            .collect();
        roots.copy(heap.list(temp, &cells).unwrap())
    })
}

fn check<'h>(
    heap: &Heap<'h>,
    list: ValueRoot<'_, 'h>,
    expected: impl ExactSizeIterator<Item = usize>,
) {
    let ValueView::List(list) = heap.view(list) else {
        panic!("not a list")
    };
    assert_eq!(list.len(), expected.len());
    assert!(list.get(expected.len()).is_none());
    for (index, expected) in expected.enumerate() {
        let ValueView::Int(value) = heap.read_view(list.get(index).unwrap()) else {
            panic!("not an integer")
        };
        assert_eq!(value, expected as i64);
    }
}

#[test]
fn lists_of_every_length_survive_every_collection() {
    for workers in [1, 4] {
        with_owned_heap(config(workers, false), |mut heap| {
            heap.with_roots(|heap, roots| {
                let mut lists = Vec::new();
                for &len in LENGTHS {
                    // The first of each pair dies, which leaves holes.
                    heap.with_roots(|heap, temp| {
                        list(heap, temp, 0..len);
                    });
                    lists.push((list(heap, roots, len..2 * len), len));
                }
                for major in [false, true, false, true] {
                    collect(heap, major);
                    for &(list, len) in &lists {
                        check(heap, list, len..2 * len);
                    }
                }
            });
        })
        .unwrap();
    }
}

/// The second half starts in the middle of the 8 bytes that end an odd first one.
#[test]
fn concatenated_lists_have_the_elements_of_both() {
    for stress in [false, true] {
        for (left, right) in [(1, 1), (1, 2), (2, 1), (3, 64), (65, 3), (0, 5), (5, 0)] {
            with_owned_heap(config(1, stress), |mut heap| {
                heap.with_roots(|heap, roots| {
                    let a = list(heap, roots, 0..left);
                    let b = list(heap, roots, left..left + right);
                    let both = heap.concat_lists(roots, a, b).unwrap();
                    check(heap, both, 0..left + right);
                    for major in [false, true] {
                        collect(heap, major);
                        check(heap, both, 0..left + right);
                    }
                });
            })
            .unwrap();
        }
    }
}

/// An application is as small as an object can be: the collector overwrites all of
/// it with a forwarding address. Here every one is shared, and nested in another.
#[test]
fn shared_applications_survive_every_collection() {
    const DEPTH: i64 = 1000;
    for (workers, stress) in [(1, false), (1, true), (4, false)] {
        with_owned_heap(config(workers, stress), |mut heap| {
            heap.with_roots(|heap, roots| {
                let (app, partial) = heap.with_roots(|heap, temp| {
                    let mut fun = heap.cell(temp, temp.int(0)).unwrap();
                    for depth in 1..=DEPTH {
                        let arg = heap.cell(temp, temp.int(depth)).unwrap();
                        fun = heap.app_cell(temp, fun, arg).unwrap();
                    }
                    let partial = heap.app(temp, fun, fun, true).unwrap();
                    (roots.copy(fun), roots.copy(partial))
                });
                for major in [false, true, false, true] {
                    collect(heap, major);
                    let ValueView::PrimOpApp(partial) = heap.view(partial) else {
                        panic!("not a partial application")
                    };
                    let root = heap.cell_view(app);
                    assert!(heap.same_cell_views(partial.fun(), root));
                    assert!(heap.same_cell_views(partial.arg(), root));
                    let mut cell = root;
                    for depth in (1..=DEPTH).rev() {
                        let ValueView::App(app) = heap.read_view(cell) else {
                            panic!("not an application")
                        };
                        assert!(
                            matches!(heap.read_view(app.arg()), ValueView::Int(n) if n == depth)
                        );
                        cell = app.fun();
                    }
                    assert!(matches!(heap.read_view(cell), ValueView::Int(0)));
                }
            });
        })
        .unwrap();
    }
}

#[test]
fn a_list_is_one_object_of_four_bytes_for_its_length_and_each_element() {
    for (len, bytes) in [(0, 8), (1, 8), (2, 16), (3, 16), (4, 24), (5, 24)] {
        with_owned_heap(config(1, false), |mut heap| {
            heap.with_roots(|heap, roots| {
                let elems = vec![heap.cell(roots, roots.null()).unwrap(); len];
                let list = heap.list(roots, &elems).unwrap();
                // And 8 for the size, which only the nursery stores.
                assert_eq!(heap.space_usage()[LIST].1, bytes + 8);
                assert!(matches!(heap.view(list), ValueView::List(list) if list.len() == len));
            });
        })
        .unwrap();
    }
}
