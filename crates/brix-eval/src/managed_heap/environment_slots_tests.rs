//! Environments store their parent and slots as four-byte pointers: that frames
//! of every size keep them through every kind of collection, and that variable
//! lookup finds them several frames up.

use super::*;

/// Odd sizes end on padding. The large ones are objects with a slab of their own,
/// or nearly.
const LENGTHS: &[usize] = &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 63, 64, 65, 1001, 20_001];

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

fn int<'v, 'h>(heap: &'v Heap<'h>, cell: CellView<'v, 'h>) -> i64 {
    match heap.read_view(cell) {
        ValueView::Int(value) => value,
        _ => panic!("not an integer"),
    }
}

/// What [`frame`] stores in a slot.
fn value(frame: usize, slot: usize) -> i64 {
    (frame * 100_000 + slot) as i64
}

fn frame<'r, 'h>(
    heap: &mut Heap<'h>,
    roots: &Roots<'r, 'h>,
    up: Option<EnvRoot<'_, 'h>>,
    number: usize,
    len: usize,
) -> EnvRoot<'r, 'h> {
    let env = heap.with_roots(|heap, temp| {
        let cells: Vec<_> = (0..len)
            .map(|slot| heap.cell(temp, temp.int(value(number, slot))).unwrap())
            .collect();
        // Functions of one argument have a kind of their own.
        let env = match (up, &cells[..]) {
            (Some(up), &[cell]) => heap.env_one(temp, up, cell),
            _ => heap.env(temp, up, &cells),
        };
        roots.copy(env.unwrap())
    });
    env
}

/// Checks the frames from `LENGTHS.len() - 1` down to 0, walking up from `env`.
fn check<'h>(heap: &Heap<'h>, env: EnvRoot<'_, 'h>) {
    let mut view = Some(heap.env_view(env));
    for (number, &len) in LENGTHS.iter().enumerate().rev() {
        let frame = view.expect("a parent for each frame");
        assert_eq!(frame.len(), len);
        for slot in 0..len {
            assert_eq!(int(heap, frame.get(slot).unwrap()), value(number, slot));
        }
        assert!(frame.get(len).is_none());
        view = frame.up();
    }
    assert!(view.is_none());
}

#[test]
fn a_chain_of_frames_of_every_size_survives_every_collection() {
    for workers in [1, 4] {
        with_owned_heap(config(workers, false), |mut heap| {
            heap.with_roots(|heap, roots| {
                let env = heap.with_roots(|heap, temp| {
                    let mut env = None;
                    for (number, &len) in LENGTHS.iter().enumerate() {
                        // Garbage of the same size leaves holes between them.
                        frame(heap, temp, env, 0, len);
                        env = Some(frame(heap, temp, env, number, len));
                    }
                    roots.copy(env.unwrap())
                });
                check(heap, env);
                for major in [false, true, false, true] {
                    collect(heap, major);
                    check(heap, env);
                }
            });
        })
        .unwrap();
    }
}

/// A `let` or `rec` frame is allocated with one placeholder in all slots, which
/// are then set one by one while later definitions allocate. Its parent can be
/// set late as well.
#[test]
fn partly_filled_frames_survive_collections() {
    for (workers, stress) in [(1, false), (1, true), (4, false)] {
        for len in [1, 2, 3, 7, 64, 65] {
            with_owned_heap(config(workers, stress), |mut heap| {
                heap.with_roots(|heap, roots| {
                    let placeholder = heap.cell(roots, roots.blackhole()).unwrap();
                    let env = heap.env_filled(roots, None, len, placeholder).unwrap();
                    let parent = frame(heap, roots, None, 1, 3);
                    for filled in 0..=len {
                        let view = heap.env_view(env);
                        for slot in 0..len {
                            let cell = view.get(slot).unwrap();
                            if slot < filled {
                                assert_eq!(int(heap, cell), value(2, slot));
                            } else {
                                let hole = heap.cell_view(placeholder);
                                assert!(heap.same_cell_views(cell, hole));
                            }
                        }
                        // Old frames get young cells and a young parent.
                        collect(heap, filled % 3 == 2);
                        if filled < len {
                            heap.with_roots(|heap, temp| {
                                let young = temp.int(value(2, filled));
                                let young = heap.cell(temp, young).unwrap();
                                heap.env_set(env, filled, young);
                            });
                        }
                    }
                    heap.env_set_up(env, Some(parent));
                    for major in [false, true] {
                        collect(heap, major);
                        let up = heap.env_view(env).up().unwrap();
                        assert_eq!(int(heap, up.get(2).unwrap()), value(1, 2));
                        let last = heap.env_view(env).get(len - 1).unwrap();
                        assert_eq!(int(heap, last), value(2, len - 1));
                    }
                });
            })
            .unwrap();
        }
    }
}

#[test]
fn a_frame_takes_four_bytes_for_each_slot() {
    for len in 0..=65 {
        let layout = RawEnv::layout(len).unwrap();
        assert_eq!(layout.size(), (8 + 4 * len).next_multiple_of(8));
        assert_eq!(layout.align(), 8);
    }
}

/// The high bits of its address would be lost.
#[test]
#[should_panic(expected = "cannot be stored as a compressed pointer")]
fn a_cell_outside_the_heap_cannot_be_a_variable() {
    with_owned_heap(config(1, false), |mut heap| {
        heap.with_roots(|heap, roots| {
            let outside = Box::new(RawCell::new(Word::BLACKHOLE));
            let outside = roots.push::<CellKind>(NonNull::from(&*outside));
            let _ = heap.env(roots, None, &[outside]);
        });
    })
    .unwrap();
}
