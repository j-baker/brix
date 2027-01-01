//! A cell that is being evaluated refers to nothing. These tests check that the
//! suspension lives on in the evaluating worker's roots, and comes back when the
//! evaluation cannot be completed. In both builds.

use std::sync::Arc;

use brix_gc::Config;
use brix_store::{CanonPath, MemoryAccessor, SourceAccessor};

use super::*;
use crate::ir::Origin;
use crate::managed_heap::{with_owned_heap, FAIL_STORE};
use crate::managed_language::Language;

/// Takes the suspension in `cell`, which nobody else evaluates.
fn claim<'r, 'h>(
    heap: &mut Heap<'h>,
    roots: &Roots<'r, 'h>,
    cell: CellRoot<'_, 'h>,
) -> Suspension<'r, 'h> {
    #[cfg(not(brix_parallel))]
    return heap.claim(roots, cell).expect("a suspension");
    #[cfg(brix_parallel)]
    match heap.claim(roots, cell) {
        crate::parallel::Claim::Acquired(suspension) => suspension,
        _ => panic!("a suspension"),
    }
}

fn collect(heap: &mut Heap<'_>, major: bool) {
    if major {
        heap.collect().unwrap();
    } else {
        heap.collect_minor().unwrap();
    }
}

fn configs() -> impl Iterator<Item = Config> {
    [1, 4].into_iter().map(|workers| Config {
        workers,
        ..Config::default()
    })
}

/// Large enough to see in the heap's size whether it lives.
const TEXT: usize = 100_000;

/// An environment with one long string in it, and a thunk and an application
/// that are all that refers to it.
fn suspended<'r, 'h>(
    heap: &mut Heap<'h>,
    roots: &Roots<'r, 'h>,
    application: bool,
) -> CellRoot<'r, 'h> {
    heap.with_roots(|heap, temp| {
        let text = heap.string(temp, &[b'x'; TEXT]).unwrap();
        let text = heap.cell(temp, text).unwrap();
        let cell = if application {
            heap.app_cell(temp, text, text).unwrap()
        } else {
            let env = heap.env(temp, None, &[text]).unwrap();
            heap.thunk_cell(temp, env, GlobalNode(7)).unwrap()
        };
        roots.copy(cell)
    })
}

fn is_intact<'h>(heap: &Heap<'h>, cell: CellRoot<'_, 'h>, application: bool) -> bool {
    let text = match heap.read(cell) {
        ValueView::App(app) if application => app.arg(),
        ValueView::Thunk { env, node } if !application => {
            assert_eq!(node, GlobalNode(7));
            env.get(0).unwrap()
        }
        _ => return false,
    };
    matches!(heap.read_view(text), ValueView::String(s) if s.bytes() == [b'x'; TEXT])
}

/// Young and old cells, restored before and after they were promoted. An old cell
/// that gets a young suspension back has to be remembered.
#[test]
fn a_claimed_suspension_survives_in_its_roots_and_can_be_restored() {
    for config in configs() {
        for application in [false, true] {
            for (before, during) in [
                (None, None),
                (None, Some(false)),
                (None, Some(true)),
                (Some(false), Some(false)),
                (Some(true), Some(true)),
            ] {
                with_owned_heap(config, |mut heap| {
                    heap.with_roots(|heap, roots| {
                        let cell = suspended(heap, roots, application);
                        before.into_iter().for_each(|major| collect(heap, major));
                        heap.with_roots(|heap, owner| {
                            let suspension = claim(heap, owner, cell);
                            for _ in 0..2 {
                                assert!(matches!(heap.read(cell), ValueView::Blackhole));
                                assert!(!heap.is_whnf(cell));
                                during.into_iter().for_each(|major| collect(heap, major));
                            }
                            heap.restore(cell, suspension);
                        });
                        for major in [false, true] {
                            assert!(is_intact(heap, cell, application));
                            collect(heap, major);
                        }
                        // And again: nothing of the first claim is left.
                        heap.with_roots(|heap, owner| {
                            let suspension = claim(heap, owner, cell);
                            heap.restore(cell, suspension);
                        });
                        assert!(is_intact(heap, cell, application));
                    });
                })
                .unwrap();
            }
        }
    }
}

#[test]
fn a_running_cell_does_not_keep_its_suspension_alive() {
    for config in configs() {
        for application in [false, true] {
            for major in [false, true] {
                with_owned_heap(config, |mut heap| {
                    heap.with_roots(|heap, roots| {
                        let cell = suspended(heap, roots, application);
                        heap.with_roots(|heap, owner| {
                            claim(heap, owner, cell);
                            collect(heap, major);
                            assert!(heap.used_bytes() > TEXT);
                        });
                        // Nothing could restore the cell now.
                        heap.collect().unwrap();
                        assert!(heap.used_bytes() < 100);
                        assert!(matches!(heap.read(cell), ValueView::Blackhole));
                        heap.store(cell, roots.int(1)).unwrap();
                        assert!(matches!(heap.read(cell), ValueView::Int(1)));
                    });
                })
                .unwrap();
            }
        }
    }
}

struct Files(Arc<dyn SourceAccessor>);

impl crate::Host for Files {
    fn root_accessor(&self) -> Arc<dyn SourceAccessor> {
        self.0.clone()
    }

    fn allowed_paths(&self) -> Vec<CanonPath> {
        vec![CanonPath::new("/files").unwrap()]
    }
}

fn host() -> Files {
    let mut files = MemoryAccessor::new();
    for (path, text) in [
        ("/files/good.nix", "\"good \" + \"file\""),
        ("/files/bad.nix", "throw \"bad file\""),
    ] {
        files
            .add_file(&CanonPath::new(path).unwrap(), text, false)
            .unwrap();
    }
    Files(Arc::new(files))
}

/// What a force or an evaluation came to, in text.
fn outcome<'h>(heap: &Heap<'h>, result: Result<ValueRoot<'_, 'h>>) -> String {
    match result {
        Ok(value) => match heap.view(value) {
            ValueView::String(text) => String::from_utf8(text.bytes().to_vec()).unwrap(),
            _ => panic!("not a string"),
        },
        Err(error) => format!(
            "{:?}: {}",
            error.kind,
            String::from_utf8_lossy(error.msg.as_ref())
        ),
    }
}

/// Values and failures of thunks and applications that cannot be stored. The
/// error is about memory, and the next attempt starts from the beginning.
#[test]
fn a_result_that_cannot_be_stored_restores_the_suspension() {
    let arena = crate::Arena::new();
    let host = host();
    for stress in [false, true] {
        let language = Language::new(crate::Evaluator::new(
            &arena,
            crate::Config::default(),
            &host,
        ));
        let legacy = language.legacy();
        let config = Config {
            stress,
            ..Config::default()
        };
        with_owned_heap(config, |heap| {
            let mut machine = Machine::new(heap);
            machine.with_roots(|m, roots| {
                let env = language.base_env(m, roots).unwrap();
                for (source, expected) in [
                    ("\"a\" + \"b\"", "ab"),
                    ("throw \"no value\"", "Thrown: no value"),
                ] {
                    let source = source.as_bytes();
                    let parsed = legacy.parse_source(source, b"/", &Origin::String).unwrap();
                    let code = legacy
                        .load(&parsed, Origin::String, source.to_vec(), None, false)
                        .unwrap();
                    let node = GlobalNode(code.node_base + code.root.0);
                    let thunk = m.heap.thunk_cell(roots, env, node).unwrap();
                    check(&language, m, roots, thunk, expected);
                }
                for (function, expected) in [
                    ("x: x + \"!\"", "argument!"),
                    ("x: throw x", "Thrown: argument"),
                ] {
                    let function = language
                        .eval_str(m, roots, function.as_bytes(), "/")
                        .unwrap();
                    let function = m.heap.cell(roots, function).unwrap();
                    let argument = m.heap.string(roots, b"argument").unwrap();
                    let argument = m.heap.cell(roots, argument).unwrap();
                    let application = m.heap.app_cell(roots, function, argument).unwrap();
                    check(&language, m, roots, application, expected);
                }
            });
        })
        .unwrap();
    }

    fn check<'h>(
        language: &Language<'_>,
        m: &mut Machine<'h>,
        roots: &Roots<'_, 'h>,
        cell: CellRoot<'_, 'h>,
        expected: &str,
    ) {
        for _ in 0..2 {
            FAIL_STORE.set(true);
            let Err(error) = language.force(m, roots, cell, SrcPos::NONE) else {
                panic!("the result has no room")
            };
            assert_eq!(error.kind, ErrorKind::OutOfMemory);
            assert!(!FAIL_STORE.get());
            m.heap.collect().unwrap();
            assert!(matches!(
                m.heap.read(cell),
                ValueView::Thunk { .. } | ValueView::App(_)
            ));
        }
        for _ in 0..2 {
            let result = language.force(m, roots, cell, SrcPos::NONE);
            assert_eq!(outcome(&m.heap, result), expected);
        }
    }
}

/// An import has a cell of its own, which later imports of the file share. One
/// that could not be stored must not be found there as an endless recursion.
#[test]
fn an_import_that_cannot_be_stored_can_be_repeated() {
    let arena = crate::Arena::new();
    let host = host();
    for (source, expected) in [
        ("import /files/good.nix", "good file"),
        ("import /files/bad.nix", "Thrown: bad file"),
    ] {
        let language = Language::new(crate::Evaluator::new(
            &arena,
            crate::Config::default(),
            &host,
        ));
        with_owned_heap(Config::default(), |heap| {
            let mut machine = Machine::new(heap);
            machine.with_roots(|m, roots| {
                language.base_env(m, roots).unwrap();
                FAIL_STORE.set(true);
                let Err(error) = language.eval_str(m, roots, source.as_bytes(), "/") else {
                    panic!("the file's value has no room")
                };
                assert_eq!(error.kind, ErrorKind::OutOfMemory);
                assert!(!FAIL_STORE.get());
                for _ in 0..2 {
                    let result = language.eval_str(m, roots, source.as_bytes(), "/");
                    assert_eq!(outcome(&m.heap, result), expected);
                }
            });
        })
        .unwrap();
    }
}
