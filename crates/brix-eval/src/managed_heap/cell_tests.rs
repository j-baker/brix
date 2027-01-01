//! What workers do to one cell at the same time, and what collections do to cells
//! that are being evaluated.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::Barrier;

use super::super::cell_word::tests::*;
use super::super::cell_word::BOXED_CODE;
use super::super::heap_layout::*;
use super::*;
use crate::parallel::{wait::WaitRegistry, MAX_WORKERS};
use crate::value::GlobalNode;

fn workers() -> [WorkerId; 3] {
    [0, 1, MAX_WORKERS as usize - 1].map(WorkerId::from_index)
}

#[test]
fn a_claim_takes_the_suspension_and_every_result_can_follow() {
    let [a, b, last] = workers();
    let mut heap = heap(1);
    let environment = env(&mut heap, None);
    let mut words: Vec<_> = inline_values()
        .into_iter()
        .filter(|value| !matches!(value, RawValue::Blackhole))
        .map(inline)
        .collect();
    for value in [
        RawValue::Int(i64::MIN),
        RawValue::Float(-0.0),
        RawValue::Lambda {
            node: GlobalNode(u32::MAX),
            env: environment,
        },
        RawValue::Thunk {
            node: GlobalNode(BOXED_CODE),
            env: environment,
        },
    ] {
        words.push(store(&mut heap, value, BOXED_CODE));
    }
    for &suspension in words.iter().filter(|word| word.is_suspended()) {
        for &result in &words {
            for (owner, awaited, flag) in [
                (a, false, false),
                (a, true, true),
                (last, true, false),
                (last, false, true),
            ] {
                let cell = RawCell::new(if flag {
                    suspension.with_flag()
                } else {
                    suspension
                });
                assert!(cell.is_suspended());
                assert!(!cell.mark_awaited(owner));
                assert!(cell.claim(owner) == Claim::Acquired(suspension));
                let running = cell.word();
                assert_eq!(cell.owner(), Some(owner));
                assert_eq!(running.flag(), flag);
                assert!(!running.has_edge() && running.edge().is_none());
                assert!(!cell.is_whnf() && !cell.is_suspended());
                assert_eq!(decoded(running), "Blackhole");
                // Nobody evaluates a new cell that is made from this one's value.
                let copy = RootedWord::from(running).for_cell().unwrap();
                assert!(copy == Word::BLACKHOLE);
                assert!(cell.claim(b) == Claim::Running(owner));
                assert!(!cell.mark_awaited(b));
                if awaited {
                    assert!(cell.mark_awaited(owner));
                    assert!(cell.mark_awaited(owner), "a second waiter");
                    assert_eq!(cell.owner(), Some(owner));
                    assert_eq!(cell.word().flag(), flag);
                    assert!(cell.claim(b) == Claim::Running(owner));
                }
                assert_eq!(cell.release(owner, result), awaited);
                let released = cell.word();
                assert_eq!(decoded(released), decoded(result));
                assert_eq!(cell.owner(), None);
                assert_eq!(cell.is_whnf(), result.is_whnf());
                let keeps_flag = !matches!(released.bits() >> 60, 1);
                assert_eq!(released.flag(), flag && keeps_flag);
                assert!(!cell.mark_awaited(owner));
                let again = cell.claim(b);
                if result.is_suspended() {
                    assert!(again == Claim::Acquired(result));
                } else {
                    assert!(again == Claim::Ready);
                }
            }
        }
    }
}

#[test]
fn a_placeholder_is_nobodys_and_can_be_filled() {
    let [a, ..] = workers();
    let cell = RawCell::new(Word::BLACKHOLE);
    assert!(cell.claim(a) == Claim::Ready);
    assert!(!cell.mark_awaited(a));
    assert_eq!(decoded(cell.word()), "Blackhole");
    // SAFETY: a cell of this thread's own.
    unsafe { RawCell::set(NonNull::from(&cell), inline(RawValue::Int(3))) };
    assert_eq!(decoded(cell.word()), "Int(3)");
}

#[test]
fn only_the_owner_can_release_a_cell() {
    let [a, b, _] = workers();
    let cell = RawCell::new(inline(RawValue::App(fake(8))));
    for claimed in [false, true] {
        if claimed {
            assert!(matches!(cell.claim(a), Claim::Acquired(_)));
        }
        let before = cell.word();
        let released =
            std::panic::catch_unwind(AssertUnwindSafe(|| cell.release(b, inline(RawValue::Null))));
        let message = released.expect_err("another worker's cell");
        let message = message.downcast_ref::<String>().unwrap();
        assert!(message.contains("only the owner"), "{message}");
        assert!(cell.word() == before);
    }
}

/// Workers take turns evaluating one cell, giving it back with a different
/// suspension each time, while the others read it and sleep on it. A lost waiter
/// hangs the test; a torn or doubly claimed cell fails `check`.
#[test]
fn contended_cell_is_never_torn_and_never_loses_a_waiter() {
    const WORKERS: usize = 4;
    const ROUNDS: usize = 20_000;
    const LAST: i64 = -7;
    // Each suspension's fields all derive from its round number, and the two
    // kinds use different addresses.
    fn suspension(round: usize) -> RawValue {
        if round % 2 == 0 {
            RawValue::Thunk {
                env: fake(0x10_0000 + 16 * round),
                node: GlobalNode(round as u32),
            }
        } else {
            RawValue::App(fake(0x1000_0000 + 16 * round))
        }
    }
    /// The round of a suspension, which has to be whole.
    fn round_of(word: Word) -> Option<usize> {
        // SAFETY: nothing here follows a pointer.
        let round = match unsafe { word.decode() } {
            RawValue::Thunk { node, .. } => node.0 as usize,
            RawValue::App(_) => {
                let address = (word.bits() & u64::from(u32::MAX)) as usize * 8;
                address.checked_sub(0x1000_0000)? / 16
            }
            _ => return None,
        };
        (round < ROUNDS && word == inline(suspension(round))).then_some(round)
    }
    let cell = RawCell::new(inline(suspension(0)).with_flag());
    let round = AtomicUsize::new(1);
    let claims: Vec<_> = (0..ROUNDS).map(|_| AtomicUsize::new(0)).collect();
    let registry = WaitRegistry::new(WORKERS);
    // Counted instead of asserted in the threads: a panicking owner would leave
    // the others asleep.
    let wrong = AtomicUsize::new(0);
    let check = |holds: bool| {
        if !holds {
            wrong.fetch_add(1, Ordering::Relaxed);
        }
    };
    std::thread::scope(|scope| {
        for index in 0..WORKERS {
            let (cell, round, claims) = (&cell, &round, &claims);
            let (registry, check) = (&registry, &check);
            scope.spawn(move || {
                let me = WorkerId::from_index(index);
                loop {
                    let seen = cell.word();
                    check(
                        seen.owner().is_some()
                            || seen == inline(RawValue::Int(LAST))
                            || round_of(seen.without_flag()).is_some(),
                    );
                    match cell.claim(me) {
                        Claim::Acquired(original) => {
                            match round_of(original) {
                                Some(round) => {
                                    claims[round].fetch_add(1, Ordering::Relaxed);
                                }
                                None => check(false),
                            }
                            check(cell.word().flag());
                            let next = round.fetch_add(1, Ordering::Relaxed);
                            if next % 8 == 0 {
                                // Let the others reach the running cell.
                                std::thread::yield_now();
                            }
                            let value = if next < ROUNDS {
                                suspension(next)
                            } else {
                                RawValue::Int(LAST)
                            };
                            if cell.release(me, inline(value)) {
                                registry.notify(me);
                            }
                        }
                        Claim::Running(owner) => {
                            let ticket = registry
                                .register(me, owner, || cell.mark_awaited(owner))
                                .unwrap();
                            if let Some(ticket) = ticket {
                                ticket.wait().unwrap();
                            }
                        }
                        Claim::Ready => break,
                    }
                }
            });
        }
    });
    assert_eq!(wrong.into_inner(), 0);
    assert_eq!(round.into_inner(), ROUNDS + 1);
    assert!(claims.into_iter().all(|claims| claims.into_inner() == 1));
    assert_eq!(decoded(cell.word()), shown(RawValue::Int(LAST)));
}

/// The owner releases each cell while two waiters mark it and a reader looks at
/// it. The owner must learn of a waiter exactly when one of them was told that it
/// is registered, and the reader sees nothing but the running cell and the result.
#[test]
fn release_racing_waiters_and_readers_loses_no_bit() {
    const ROUNDS: usize = 4000;
    let owner = WorkerId::from_index(6);
    let suspended = |round: usize, address: usize| {
        inline(RawValue::Thunk {
            node: GlobalNode(round as u32),
            env: fake(address),
        })
    };
    let after = |round: usize| {
        if round % 2 == 0 {
            suspended(round, 0x2000)
        } else {
            inline(RawValue::String(fake(8 * (round + 1))))
        }
    };
    let cells: Vec<_> = (0..ROUNDS)
        .map(|round| {
            let cell = RawCell::new(suspended(round, 0x1000));
            assert!(cell.claim(owner) == Claim::Acquired(suspended(round, 0x1000)));
            cell
        })
        .collect();
    let marked: Vec<_> = (0..ROUNDS).map(|_| AtomicBool::new(false)).collect();
    let start = Barrier::new(4);
    // Checked only after the threads have joined: a panic in between would leave
    // the others at the barrier.
    let (released, read) = std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                for (cell, marked) in cells.iter().zip(&marked) {
                    start.wait();
                    if cell.mark_awaited(owner) {
                        marked.store(true, Ordering::Relaxed);
                    }
                }
            });
        }
        let reader = scope.spawn(|| {
            let mut read = Vec::with_capacity(ROUNDS);
            for cell in &cells {
                start.wait();
                read.push(loop {
                    let word = cell.word();
                    if word.owner() != Some(owner) {
                        break word;
                    }
                    std::hint::spin_loop();
                });
            }
            read
        });
        let released: Vec<bool> = cells
            .iter()
            .enumerate()
            .map(|(round, cell)| {
                start.wait();
                cell.release(owner, after(round))
            })
            .collect();
        (released, reader.join().unwrap())
    });
    for (round, read) in read.into_iter().enumerate() {
        assert!(read == after(round), "round {round}");
    }
    for (round, (released, marked)) in released.into_iter().zip(marked).enumerate() {
        assert_eq!(released, marked.into_inner(), "round {round}");
    }
}

#[test]
fn completion_racing_registration_and_parking() {
    let [a, b, _] = workers();
    let registry = WaitRegistry::new(2);
    let barrier = Barrier::new(2);
    // Reuse the OS threads to exercise both sides of the registration race.
    let suspension = inline(RawValue::App(fake(8)));
    let cell = RawCell::new(suspension);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..2000 {
                barrier.wait();
                if let Some(ticket) = registry.register(b, a, || cell.mark_awaited(a)).unwrap() {
                    ticket.wait().unwrap();
                }
                barrier.wait();
            }
        });
        for _ in 0..2000 {
            assert!(cell.claim(a) == Claim::Acquired(suspension));
            barrier.wait();
            if cell.release(a, suspension) {
                registry.notify(a);
            }
            barrier.wait();
        }
    });
}

/// A collection moves what a cell refers to, and leaves a running cell alone: its
/// owner and waiters stay, and what it was suspended on dies unless the owner
/// roots it.
#[test]
fn collections_relocate_edges_and_keep_every_state() {
    let [a, b, _] = workers();
    // Both the serial and the parallel collector copy and trace cells.
    for workers in [1, 2] {
        let mut heap = heap(workers);
        let shared = env(&mut heap, None);
        // Reachable only through a cell that is being evaluated.
        let captured = env(&mut heap, Some(shared));
        let thunk = |env, node| RawValue::Thunk {
            env,
            node: GlobalNode(node),
        };
        let function = RawValue::Lambda {
            env: shared,
            node: GlobalNode(1),
        };
        let function = store(&mut heap, function, BOXED_CODE);
        let function = put(&mut heap, CELL, RawCell::new(function));
        let application = RawApp {
            fun: CellRef::new(function),
            arg: CellRef::new(function),
        };
        let application = put(&mut heap, APP, application);
        let mut cells = vec![function];
        for (value, limit) in [
            (RawValue::App(application), BOXED_CODE),
            (thunk(shared, 2), BOXED_CODE),
            (thunk(shared, u32::MAX), BOXED_CODE),
            (RawValue::Int(-5), BOXED_CODE),
            (RawValue::Int(i64::MIN), BOXED_CODE),
            (RawValue::Float(-0.0), BOXED_CODE),
            (RawValue::Bool(true), BOXED_CODE),
            (RawValue::Blackhole, BOXED_CODE),
            // The ones that are claimed below.
            (thunk(captured, 3), BOXED_CODE),
            (thunk(captured, 4), 0),
            (RawValue::App(application), BOXED_CODE),
        ] {
            let word = store(&mut heap, value, limit);
            cells.push(put(&mut heap, CELL, RawCell::new(word)));
        }
        // SAFETY: live cells, looked up again after each collection.
        let cell =
            |cells: &[CellPtr], index: usize| unsafe { &*cells[index].as_ptr().cast_const() };
        assert!(matches!(cell(&cells, 9).claim(a), Claim::Acquired(_)));
        assert!(matches!(cell(&cells, 10).claim(b), Claim::Acquired(_)));
        assert!(cell(&cells, 10).mark_awaited(b));
        // Its owner roots what it took from this one.
        let Claim::Acquired(suspension) = cell(&cells, 11).claim(b) else {
            panic!("nobody else evaluates it")
        };
        let mut suspension = RootedWord::from(suspension);
        // Values that are in no cell yet.
        let mut thunk_to_store = RootedWord::new(thunk(shared, u32::MAX));
        let mut number_to_store = RootedWord::new(RawValue::Int(i64::MAX));
        let running = [9, 10, 11].map(|index| cell(&cells, index).word());

        for major in [false, true, false, true] {
            let before = cells[0];
            let roots = |tracer: &mut Tracer<'_>| {
                for cell in &mut cells {
                    // SAFETY: a root is the start of a cell.
                    *cell = unsafe { tracer.relocate_fixed::<RawCell, CELL>(*cell) };
                }
                for root in [&mut suspension, &mut thunk_to_store, &mut number_to_store] {
                    // SAFETY: a value that is in no cell.
                    unsafe { trace_rooted(NonNull::from(root).cast(), tracer) };
                }
            };
            // SAFETY: `cells` and `suspension` hold every pointer that is used
            // afterwards.
            unsafe {
                if major {
                    heap.collect(roots, |_| {}).unwrap();
                } else {
                    heap.collect_minor(roots, |_| {}).unwrap();
                }
            }
            // Later collections may leave old objects in place.
            if heap.stats().collections == 1 {
                assert_ne!(cells[0], before);
            }
            // SAFETY: as above.
            let value = |index| unsafe { cell(&cells, index).load() };
            let RawValue::Lambda {
                env: shared,
                node: GlobalNode(1),
            } = value(0)
            else {
                panic!("a function stays one")
            };
            // SAFETY: a live environment.
            assert!(unsafe { shared.as_ref().up }.is_none());
            let RawValue::App(application) = value(1) else {
                panic!("an application stays one")
            };
            // SAFETY: a live application.
            let RawApp { fun, arg } = unsafe { application.read() };
            assert_eq!([fun.get(), arg.get()], [cells[0]; 2]);
            assert_eq!(shown(value(2)), shown(thunk(shared, 2)));
            assert_eq!(shown(value(3)), shown(thunk(shared, u32::MAX)));
            assert_eq!(shown(value(4)), "Int(-5)");
            assert_eq!(shown(value(5)), shown(RawValue::Int(i64::MIN)));
            assert_eq!(shown(value(6)), "Float(-0.0)");
            assert_eq!(shown(value(7)), "Bool(true)");
            assert_eq!(shown(value(8)), "Blackhole");
            assert!([9, 10, 11].map(|index| cell(&cells, index).word()) == running);
            // SAFETY: nothing has been collected since they were traced.
            let root = |root: RootedWord| shown(unsafe { root.decode() });
            assert_eq!(root(suspension), shown(RawValue::App(application)));
            assert_eq!(root(thunk_to_store), shown(thunk(shared, u32::MAX)));
            assert_eq!(root(number_to_store), shown(RawValue::Int(i64::MAX)));
        }
        // What the first two running cells were suspended on is gone: one of the two
        // environments and one of the two closures.
        let env_bytes = heap
            .allocation_extent(ENV, RawEnv::layout(0).unwrap().size())
            .unwrap();
        let numbers = 2 * size_of::<RawNumber>();
        assert_eq!(
            heap.used_bytes(),
            12 * 8 + size_of::<RawApp>() + env_bytes + numbers + size_of::<RawClosure>()
        );
        // The collections kept the one waiter's mark, and added none.
        assert!(!cell(&cells, 9).release(a, inline(RawValue::Null)));
        assert!(cell(&cells, 10).release(b, inline(RawValue::Int(5))));
        let suspension = suspension.for_cell().unwrap();
        assert!(!cell(&cells, 11).release(b, suspension));
        assert!(cell(&cells, 11).word() == suspension);
    }
}
