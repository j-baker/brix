use super::super::*;
use super::*;
use crate::code::LinkedCode;
use crate::ir::{Node, NodeId, Origin};
use crate::{Arena, Evaluator, NullHost, PruneEnvironments};

/// A node no file has.
const UNKNOWN_NODE: GlobalNode = GlobalNode(1 << 30);

/// Loads `outer: inner: <body>` and returns the node of its body.
fn body<'a>(evaluator: &Evaluator<'a>, source: &str) -> GlobalNode {
    body_inside(evaluator, source, 2)
}

/// Loads a file of `functions` nested functions and returns the node of the
/// innermost one's body.
fn body_inside<'a>(evaluator: &Evaluator<'a>, source: &str, functions: usize) -> GlobalNode {
    fn inside(code: &LinkedCode<'_>, node: NodeId) -> NodeId {
        match *code.node(node) {
            Node::Lambda(id) => code.lambda(id).body,
            other => panic!("not a function: {other:?}"),
        }
    }
    let expr = evaluator
        .parse_source(source.as_bytes(), b"/", &Origin::String)
        .unwrap();
    let code = evaluator
        .load(&expr, Origin::String, source.into(), None, false)
        .unwrap();
    let body = (0..functions).fold(code.root, |node, _| inside(code, node));
    GlobalNode(code.node_base + body.0)
}

/// Which slots of the environment were cleared. Reads the pointers only: a view
/// of a dead slot's cell panics in tests.
fn cleared(heap: &Heap<'_>, env: EnvRoot<'_, '_>) -> Vec<bool> {
    #[cfg(not(brix_parallel))]
    let dead = heap.environments.dead.pointer();
    #[cfg(brix_parallel)]
    let dead = heap.shared.environments.lock().unwrap().dead.pointer();
    let env = env.raw.read();
    // SAFETY: a rooted environment, and nothing collects meanwhile.
    unsafe {
        (0..env.as_ref().len as usize)
            .map(|index| RawEnv::slots(env).add(index).read().get() == dead)
            .collect()
    }
}

fn environment_of<'r, 'h>(
    heap: &Heap<'h>,
    roots: &Roots<'r, 'h>,
    thunk: CellRoot<'_, 'h>,
) -> EnvRoot<'r, 'h> {
    match heap.read(thunk) {
        ValueView::Thunk { env, .. } => env.root(roots),
        _ => panic!("not a thunk"),
    }
}

/// An environment with the parent `up` holding the integers from `first`.
fn frame<'r, 'h>(
    heap: &mut Heap<'h>,
    roots: &Roots<'r, 'h>,
    up: Option<EnvRoot<'_, 'h>>,
    first: i64,
    len: usize,
) -> EnvRoot<'r, 'h> {
    let cells: Vec<_> = (0..len as i64)
        .map(|slot| heap.cell(roots, roots.int(first + slot)).unwrap())
        .collect();
    heap.env(roots, up, &cells).unwrap()
}

fn with_evaluator(config: crate::Config, test: impl FnOnce(&Evaluator<'_>)) {
    let arena = Arena::new();
    let host = NullHost;
    test(&Evaluator::new(&arena, config, &host));
}

#[derive(Clone, Copy, Debug)]
enum Collection {
    Minor,
    Major,
}
use Collection::{Major, Minor};

fn collect(heap: &mut Heap<'_>, collection: Collection) {
    match collection {
        Minor => heap.collect_minor(),
        Major => heap.collect(),
    }
    .unwrap();
}

#[test]
fn closures_keep_the_variables_their_code_reads() {
    with_evaluator(crate::Config::default(), |evaluator| {
        // Slots 0 of the enclosing function and of the innermost one.
        let outer = body(evaluator, "outer: inner: outer 1");
        let inner = body(evaluator, "outer: inner: inner 1");
        let nothing = body(evaluator, "outer: inner: map 1");
        for (nodes, kept) in [
            (&[outer][..], [true, false]),
            (&[inner], [false, true]),
            (&[outer, inner], [true, true]),
            (&[nothing], [false, false]),
        ] {
            for collections in [&[Minor, Minor, Major][..], &[Major, Minor]] {
                with_owned_heap(Config::default(), |mut heap| {
                    heap.follow_code(evaluator);
                    heap.with_roots(|heap, roots| {
                        let thunks = roots.vector::<CellKind>();
                        heap.with_roots(|heap, temp| {
                            let base = frame(heap, temp, None, 0, 1);
                            let far = frame(heap, temp, Some(base), 10, 3);
                            let near = frame(heap, temp, Some(far), 20, 1);
                            for &node in nodes {
                                // A thunk and a function are treated alike.
                                thunks.push(heap.thunk_cell(temp, near, node).unwrap());
                                let function = heap.lambda(temp, near, node);
                                heap.cell(temp, function).unwrap();
                            }
                        });
                        for &collection in collections {
                            collect(heap, collection);
                            heap.with_roots(|heap, temp| {
                                let near = environment_of(heap, temp, thunks.get(temp, 0).unwrap());
                                let far = heap.env_view(near).up().unwrap().root(temp);
                                let base = heap.env_view(far).up().unwrap().root(temp);
                                assert_eq!(cleared(heap, near), [!kept[1]]);
                                assert_eq!(cleared(heap, far), [!kept[0], true, true]);
                                // The real base environment has a root; this
                                // one does not.
                                assert_eq!(cleared(heap, base), [true]);
                            });
                        }
                    });
                })
                .unwrap();
            }
        }
    });
}

#[test]
fn minor_collections_can_leave_environments_alone() {
    let config = crate::Config {
        prune_environments: PruneEnvironments::InMajors,
        ..crate::Config::default()
    };
    with_evaluator(config, |evaluator| {
        let nothing = body(evaluator, "outer: inner: 1");
        with_owned_heap(Config::default(), |mut heap| {
            heap.follow_code(evaluator);
            heap.with_roots(|heap, roots| {
                let thunk = heap.with_roots(|heap, temp| {
                    let env = frame(heap, temp, None, 0, 4);
                    roots.copy(heap.thunk_cell(temp, env, nothing).unwrap())
                });
                for (collection, expected) in [(Minor, false), (Major, true)] {
                    collect(heap, collection);
                    // A root that outlives this would keep it whole.
                    heap.with_roots(|heap, temp| {
                        let env = environment_of(heap, temp, thunk);
                        assert_eq!(cleared(heap, env), [expected; 4]);
                    });
                }
            });
        })
        .unwrap();
    });
}

/// A cell and a `rec` environment that were promoted get young contents, which
/// the next minor collection sees through the remembered set only.
#[test]
fn old_objects_keep_what_they_are_given() {
    with_evaluator(crate::Config::default(), |evaluator| {
        let outer = body(evaluator, "outer: inner: outer 1");
        let inner = body(evaluator, "outer: inner: inner 1");
        with_owned_heap(Config::default(), |mut heap| {
            heap.follow_code(evaluator);
            heap.with_roots(|heap, roots| {
                let (cell, old) = heap.with_roots(|heap, temp| {
                    let env = frame(heap, temp, None, 0, 2);
                    let thunk = heap.thunk_cell(temp, env, inner).unwrap();
                    heap.env_set(env, 0, thunk);
                    let cell = heap.cell(temp, temp.int(0)).unwrap();
                    (roots.copy(cell), roots.copy(thunk))
                });
                collect(heap, Minor);
                heap.with_roots(|heap, temp| {
                    let old_env = environment_of(heap, temp, old);
                    assert_eq!(cleared(heap, old_env), [false, true]);
                    // The cell's new value is a closure over young
                    // environments that are nested in the old one.
                    let far = frame(heap, temp, Some(old_env), 10, 2);
                    let near = frame(heap, temp, Some(far), 20, 2);
                    let value = heap.lambda(temp, near, outer);
                    heap.store(cell, value).unwrap();
                    // The old environment gets a closure over another.
                    let young = frame(heap, temp, Some(old_env), 30, 2);
                    let thunk = heap.thunk_cell(temp, young, inner).unwrap();
                    heap.env_set(old_env, 1, thunk);
                });
                collect(heap, Minor);
                assert_eq!(heap.stats().major_collections, 0);
                let ValueView::Lambda { env, .. } = heap.read(cell) else {
                    panic!("not a function");
                };
                let near = env.root(roots);
                let far = heap.env_view(near).up().unwrap().root(roots);
                assert_eq!(cleared(heap, near), [true, true]);
                assert_eq!(cleared(heap, far), [false, true]);
                let old_env = environment_of(heap, roots, old);
                let above = heap.env_view(far).up().unwrap().root(roots);
                assert!(above.raw.read() == old_env.raw.read());
                assert_eq!(cleared(heap, old_env), [false, false]);
                let thunk = heap.env_view(old_env).get(1).unwrap().root(roots);
                let young = environment_of(heap, roots, thunk);
                assert_eq!(cleared(heap, young), [false, true]);
            });
        })
        .unwrap();
    });
}

/// Closures in an old environment are not seen by a minor collection, and can
/// read a young parent that the environment is given.
#[test]
fn a_new_parent_of_an_old_environment_is_kept_whole() {
    with_evaluator(crate::Config::default(), |evaluator| {
        let outer = body(evaluator, "outer: inner: outer 1");
        with_owned_heap(Config::default(), |mut heap| {
            heap.follow_code(evaluator);
            heap.with_roots(|heap, roots| {
                let thunk = heap.with_roots(|heap, temp| {
                    // What the thunk's code reads is in the parent.
                    let parent = frame(heap, temp, None, 0, 1);
                    let env = frame(heap, temp, Some(parent), 10, 1);
                    roots.copy(heap.thunk_cell(temp, env, outer).unwrap())
                });
                collect(heap, Minor);
                heap.with_roots(|heap, temp| {
                    let env = environment_of(heap, temp, thunk);
                    let grandparent = frame(heap, temp, None, 30, 2);
                    let parent = frame(heap, temp, Some(grandparent), 20, 2);
                    heap.env_set_up(env, Some(parent));
                });
                collect(heap, Minor);
                let env = environment_of(heap, roots, thunk);
                let parent = heap.env_view(env).up().unwrap().root(roots);
                let grandparent = heap.env_view(parent).up().unwrap().root(roots);
                assert_eq!(cleared(heap, parent), [false, false]);
                assert_eq!(cleared(heap, grandparent), [false, false]);
            });
        })
        .unwrap();
    });
}

#[test]
fn running_code_keeps_its_whole_chain() {
    with_evaluator(crate::Config::default(), |evaluator| {
        let nothing = body(evaluator, "outer: inner: 1");
        with_owned_heap(Config::default(), |mut heap| {
            heap.follow_code(evaluator);
            heap.with_roots(|heap, roots| {
                let (near, thunk) = heap.with_roots(|heap, temp| {
                    let far = frame(heap, temp, None, 10, 3);
                    let near = frame(heap, temp, Some(far), 20, 2);
                    let thunk = heap.thunk_cell(temp, near, nothing).unwrap();
                    (roots.copy(near), roots.copy(thunk))
                });
                // Each has to ask for it again, whatever the last one did.
                for collection in [Minor, Major, Minor, Major] {
                    collect(heap, collection);
                    let far = heap.env_view(near).up().unwrap().root(roots);
                    assert_eq!(cleared(heap, near), [false; 2]);
                    assert_eq!(cleared(heap, far), [false; 3]);
                    let env = environment_of(heap, roots, thunk);
                    assert!(env.raw.read() == near.raw.read());
                }
            });
        })
        .unwrap();
    });
}

/// Code without a set keeps everything above it. With several collector threads
/// its closures, which share most of their chains, race to ask for it.
#[test]
fn unknown_code_keeps_its_whole_chain() {
    const FRAMES: usize = 400;
    const UNKNOWN_FROM: usize = 150;
    with_evaluator(crate::Config::default(), |evaluator| {
        let inner = body(evaluator, "outer: inner: inner 1");
        for (workers, first) in [1, 2, 8].into_iter().flat_map(|n| [(n, Minor), (n, Major)]) {
            let config = Config {
                workers,
                ..Config::default()
            };
            with_owned_heap(config, |mut heap| {
                heap.follow_code(evaluator);
                heap.with_roots(|heap, roots| {
                    let thunks = roots.vector::<CellKind>();
                    heap.with_roots(|heap, temp| {
                        let mut up = None;
                        for index in 0..FRAMES {
                            let env = frame(heap, temp, up, index as i64 * 3, 3);
                            thunks.push(heap.thunk_cell(temp, env, inner).unwrap());
                            up = Some(env);
                            if index <= UNKNOWN_FROM && index % 3 == 0 {
                                for _ in 0..8 {
                                    let cell = heap.thunk_cell(temp, env, UNKNOWN_NODE).unwrap();
                                    thunks.push(cell);
                                }
                            }
                        }
                    });
                    for collection in [first, Major] {
                        collect(heap, collection);
                        heap.with_roots(|heap, temp| {
                            let last = thunks.get(temp, thunks.len() - 1).unwrap();
                            let mut env = environment_of(heap, temp, last);
                            for index in (0..FRAMES).rev() {
                                let whole = index <= UNKNOWN_FROM;
                                assert_eq!(
                                    cleared(heap, env),
                                    [false, !whole, !whole],
                                    "workers={workers} first={first:?} frame={index}"
                                );
                                let first = heap.env_view(env).get(0).unwrap();
                                assert!(matches!(
                                    heap.read_view(first),
                                    ValueView::Int(value) if value == index as i64 * 3
                                ));
                                if let Some(up) = heap.env_view(env).up() {
                                    env = up.root(temp);
                                }
                            }
                        });
                    }
                    let stats = heap.stats();
                    assert_eq!(stats.pruned_fields, (FRAMES - UNKNOWN_FROM - 1) * 2);
                    assert!(stats.pruning_steps >= UNKNOWN_FROM);
                });
            })
            .unwrap();
        }
    });
}

#[test]
fn the_off_switch_traces_environments_like_everything_else() {
    let config = crate::Config {
        prune_environments: PruneEnvironments::Never,
        ..crate::Config::default()
    };
    with_evaluator(config, |evaluator| {
        let nothing = body(evaluator, "outer: inner: 1");
        with_owned_heap(Config::default(), |mut heap| {
            heap.follow_code(evaluator);
            heap.with_roots(|heap, roots| {
                let thunk = heap.with_roots(|heap, temp| {
                    let env = frame(heap, temp, None, 0, 4);
                    roots.copy(heap.thunk_cell(temp, env, nothing).unwrap())
                });
                for collection in [Minor, Major] {
                    collect(heap, collection);
                    let env = environment_of(heap, roots, thunk);
                    assert_eq!(cleared(heap, env), [false; 4]);
                }
                let stats = heap.stats();
                assert_eq!(stats.pruning_requests + stats.pruned_fields, 0);
                assert!(stats.relink_time.is_zero());
            });
        })
        .unwrap();
    });
}

/// The check replaces what nobody asked for even if something else keeps it. If
/// only major collections prune, there are no others while checking.
#[test]
fn checking_clears_live_values_that_were_not_requested() {
    use PruneEnvironments::{Always, InMajors};
    for (check_free_variables, prune_environments, majors, expected) in [
        (false, Always, 0, [false, false]),
        (true, Always, 0, [false, true]),
        (false, InMajors, 0, [false, false]),
        (true, InMajors, 1, [false, true]),
    ] {
        let config = crate::Config {
            check_free_variables,
            prune_environments,
            ..crate::Config::default()
        };
        with_evaluator(config, |evaluator| {
            let inner = body(evaluator, "outer: inner: inner 1");
            with_owned_heap(Config::default(), |mut heap| {
                heap.follow_code(evaluator);
                heap.with_roots(|heap, roots| {
                    let (thunk, value) = heap.with_roots(|heap, temp| {
                        let env = frame(heap, temp, None, 0, 2);
                        let value = heap.env_view(env).get(1).unwrap().root(roots);
                        let thunk = heap.thunk_cell(temp, env, inner).unwrap();
                        (roots.copy(thunk), value)
                    });
                    collect(heap, Minor);
                    assert_eq!(heap.stats().major_collections, majors);
                    let env = environment_of(heap, roots, thunk);
                    assert_eq!(cleared(heap, env), expected);
                    assert!(matches!(heap.read(value), ValueView::Int(1)));
                });
            })
            .unwrap();
        });
    }
}

/// What keeps a chain of frames alive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Holder {
    /// A root on the innermost frame, as of running code.
    Frame,
    /// Only a thunk in the innermost frame, whose code reads some variables.
    Known,
    /// Such a thunk, but what its code reads is not known.
    Unknown,
}
const HOLDERS: [Holder; 3] = [Holder::Frame, Holder::Known, Holder::Unknown];

/// Makes `thunk` the only holder of its environment, or roots that as well.
fn hold<'r, 'h>(
    heap: &mut Heap<'h>,
    roots: &Roots<'r, 'h>,
    env: EnvRoot<'_, 'h>,
    known: GlobalNode,
    holder: Holder,
) -> CellRoot<'r, 'h> {
    let node = match holder {
        // The root counts, whatever the thunk needs.
        Holder::Frame | Holder::Known => known,
        Holder::Unknown => UNKNOWN_NODE,
    };
    if holder == Holder::Frame {
        roots.copy(env);
    }
    heap.with_roots(|heap, temp| {
        let thunk = heap.thunk_cell(temp, env, node).unwrap();
        roots.copy(thunk)
    })
}

/// A function of `len` named arguments, for a frame whose slots are
/// `<name>_0` and so on.
fn function(name: &str, len: usize) -> String {
    let names: Vec<_> = (0..len).map(|slot| format!("{name}_{slot}")).collect();
    format!("{{ {} }}: ", names.join(", "))
}

fn integer<'h>(heap: &Heap<'h>, env: EnvRoot<'_, 'h>, slot: usize) -> i64 {
    match heap.read_view(heap.env_view(env).get(slot).unwrap()) {
        ValueView::Int(value) => value,
        _ => panic!("slot {slot} is not an integer"),
    }
}

fn workers_took_part(heap: &Heap<'_>, workers: usize) {
    let stats = heap.stats();
    let parallel = if workers == 1 { 0 } else { stats.collections };
    assert_eq!(stats.parallel_collections, parallel);
}

/// Frames of one slot are a kind of their own. Large ones have a nursery chunk
/// and an old slab to themselves, and odd ones end on padding.
#[test]
fn frames_of_every_size_are_pruned() {
    const LENGTHS: &[usize] = &[0, 1, 2, 1, 3, 7, 8, 9, 1, 63, 64, 65, 1001, 1, 20_001, 1];
    // The code names no more variables of a frame: thousands are slow to compile.
    let named = |number: usize| LENGTHS[number].min(65);
    // Nothing of every other frame, the middle and the last of those of the rest.
    let read = |number: usize, slot: usize| {
        number % 2 == 0 && [named(number) / 2, named(number) - 1].contains(&slot)
    };
    let value = |number: usize, slot: usize| (number * 100_000 + slot) as i64;
    let mut source = String::new();
    let mut reads = String::new();
    for number in 0..LENGTHS.len() {
        source += &function(&format!("v{number}"), named(number));
        for slot in (0..named(number)).filter(|&slot| read(number, slot)) {
            reads += &format!("v{number}_{slot} ");
        }
    }
    source += &format!("[ {reads}]");
    with_evaluator(crate::Config::default(), |evaluator| {
        let known = body_inside(evaluator, &source, LENGTHS.len());
        for (workers, holder, collections) in [1, 4].into_iter().flat_map(|workers| {
            HOLDERS.into_iter().flat_map(move |holder| {
                [&[Minor, Minor, Major, Minor][..], &[Major, Minor, Major]]
                    .map(|collections| (workers, holder, collections))
            })
        }) {
            let config = Config {
                workers,
                chunk_bytes: 4096,
                ..Config::default()
            };
            with_owned_heap(config, |mut heap| {
                heap.follow_code(evaluator);
                heap.with_roots(|heap, roots| {
                    let thunk = heap.with_roots(|heap, temp| {
                        let mut env = None;
                        for (number, &len) in LENGTHS.iter().enumerate() {
                            // Garbage of the same size leaves holes.
                            frame(heap, temp, env, 0, len);
                            env = Some(match env {
                                Some(up) if len == 1 => {
                                    let cell = heap.cell(temp, temp.int(value(number, 0))).unwrap();
                                    heap.env_one(temp, up, cell).unwrap()
                                }
                                _ => frame(heap, temp, env, value(number, 0), len),
                            });
                        }
                        hold(heap, roots, env.unwrap(), known, holder)
                    });
                    for (turn, &collection) in collections.iter().enumerate() {
                        collect(heap, collection);
                        heap.with_roots(|heap, temp| {
                            let mut env = Some(environment_of(heap, temp, thunk));
                            for (number, &len) in LENGTHS.iter().enumerate().rev() {
                                let frame = env.expect("a parent for each frame");
                                let cleared = cleared(heap, frame);
                                assert_eq!(cleared.len(), len);
                                for (slot, cleared) in cleared.into_iter().enumerate() {
                                    assert_eq!(
                                        cleared,
                                        holder == Holder::Known && !read(number, slot),
                                        "workers={workers} {holder:?} {collections:?}[{turn}] \
                                         frame={number} slot={slot}"
                                    );
                                    if !cleared {
                                        assert_eq!(integer(heap, frame, slot), value(number, slot));
                                    }
                                }
                                env = heap.env_view(frame).up().map(|up| up.root(temp));
                            }
                            assert!(env.is_none());
                        });
                    }
                    workers_took_part(heap, workers);
                });
            })
            .unwrap();
        }
    });
}

/// The frame of a `let` starts with a placeholder in every slot, and gets its
/// values, and here in the end another parent, while collections promote it.
#[test]
fn frames_that_are_filled_late_are_pruned() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Slot {
        Hole,
        Filled,
        Cleared,
    }
    for len in [1, 2, 3, 7, 64, 65, 1001] {
        let source = format!(
            "{}{}[ v_0 v_{} up_2 ]",
            function("up", 3),
            function("v", len),
            len - 1
        );
        let read = |slot: usize| slot == 0 || slot == len - 1;
        with_evaluator(crate::Config::default(), |evaluator| {
            let known = body(evaluator, &source);
            for ((workers, stress), holder) in [(1, false), (1, true), (4, false)]
                .into_iter()
                .flat_map(|run| HOLDERS.map(|holder| (run, holder)))
                // A collection for each of a thousand values takes too long.
                .filter(|&((_, stress), _)| !stress || len < 1000)
            {
                let config = Config {
                    workers,
                    stress,
                    chunk_bytes: 4096,
                    ..Config::default()
                };
                with_owned_heap(config, |mut heap| {
                    heap.follow_code(evaluator);
                    heap.with_roots(|heap, roots| {
                        let hole = heap.cell(roots, roots.blackhole()).unwrap();
                        let thunk = heap.with_roots(|heap, temp| {
                            let up = frame(heap, temp, None, 10, 3);
                            let env = heap.env_filled(temp, Some(up), len, hole).unwrap();
                            hold(heap, roots, env, known, holder)
                        });
                        let mut slots = vec![Slot::Hole; len];
                        // Under stress, creating the thunk promoted the frame.
                        let mut young = !stress;
                        let mut next = 0;
                        for turn in 0.. {
                            // The first values come while the frame is young.
                            let filled = (next + len.div_ceil(5)).min(len);
                            for (slot, state) in
                                slots.iter_mut().enumerate().take(filled).skip(next)
                            {
                                heap.with_roots(|heap, temp| {
                                    let cell = heap.cell(temp, temp.int(slot as i64)).unwrap();
                                    let env = environment_of(heap, temp, thunk);
                                    heap.env_set(env, slot, cell);
                                });
                                *state = Slot::Filled;
                            }
                            let collection = if turn % 3 == 2 { Major } else { Minor };
                            collect(heap, collection);
                            // A minor collection leaves old frames alone, and
                            // the placeholder is alive anyway.
                            if holder == Holder::Known && (young || matches!(collection, Major)) {
                                for (slot, state) in slots.iter_mut().enumerate() {
                                    if *state == Slot::Filled && !read(slot) {
                                        *state = Slot::Cleared;
                                    }
                                }
                            }
                            young = false;
                            heap.with_roots(|heap, temp| {
                                let env = environment_of(heap, temp, thunk);
                                let cleared = cleared(heap, env);
                                for (slot, &state) in slots.iter().enumerate() {
                                    assert_eq!(
                                        cleared[slot],
                                        state == Slot::Cleared,
                                        "len={len} workers={workers} stress={stress} \
                                         {holder:?} turn={turn} slot={slot}"
                                    );
                                    match state {
                                        Slot::Filled => {
                                            assert_eq!(integer(heap, env, slot), slot as i64);
                                        }
                                        Slot::Hole => assert!(heap.same_cell_views(
                                            heap.env_view(env).get(slot).unwrap(),
                                            heap.cell_view(hole)
                                        )),
                                        Slot::Cleared => {}
                                    }
                                }
                            });
                            if next == len {
                                break;
                            }
                            next = filled;
                        }
                        heap.with_roots(|heap, temp| {
                            let up = frame(heap, temp, None, 20, 3);
                            let env = environment_of(heap, temp, thunk);
                            heap.env_set_up(env, Some(up));
                        });
                        // The minor one does not see the thunk, which is old.
                        for (collection, pruned) in [(Minor, false), (Major, true), (Minor, true)] {
                            collect(heap, collection);
                            heap.with_roots(|heap, temp| {
                                let env = environment_of(heap, temp, thunk);
                                let up = heap.env_view(env).up().unwrap().root(temp);
                                let unread = pruned && holder == Holder::Known;
                                assert_eq!(cleared(heap, up), [unread, unread, false]);
                                assert_eq!(integer(heap, up, 2), 22);
                                assert_eq!(integer(heap, env, len - 1), len as i64 - 1);
                            });
                        }
                        workers_took_part(heap, workers);
                    });
                })
                .unwrap();
            }
        });
    }
}

#[test]
fn reading_a_dead_slot_panics() {
    with_evaluator(crate::Config::default(), |evaluator| {
        let nothing = body(evaluator, "outer: inner: 1");
        let result = with_owned_heap(Config::default(), |mut heap| {
            heap.follow_code(evaluator);
            heap.with_roots(|heap, roots| {
                let thunk = heap.with_roots(|heap, temp| {
                    let env = frame(heap, temp, None, 0, 1);
                    roots.copy(heap.thunk_cell(temp, env, nothing).unwrap())
                });
                heap.collect().unwrap();
                let env = environment_of(heap, roots, thunk);
                let slot = heap.env_view(env).get(0).unwrap().root(roots);
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    heap.read(slot);
                }))
                .expect_err("a dead slot was read")
            })
        })
        .unwrap();
        let message = result.downcast_ref::<String>().expect("a message");
        assert!(message.contains(DEAD_SLOT_READ), "{message}");
    });
}
