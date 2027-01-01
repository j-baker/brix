//! String contexts in the moving heap: that they keep their elements through
//! every kind of collection, are shared where they can be, and come out in
//! Nix's order whichever worker met a path first. The table of their numbers
//! has its own tests.

use super::*;
use crate::context_table::OwnedContext as O;

fn owned_contexts<'h>(heap: &Heap<'h>, value: ValueRoot<'_, 'h>) -> Vec<O> {
    let ValueView::String(value) = heap.view(value) else {
        panic!("string")
    };
    heap.context_table().spell_out(value.contexts())
}

/// One element of every kind, in Nix's order, for a path of its own.
fn every_kind_of_context(seed: u32) -> Vec<O> {
    let path = format!("{seed:032}-dependency.drv").into_bytes();
    vec![
        O::LazyHash {
            offset: seed,
            tree: 1,
        },
        O::LazyPath(seed),
        O::Opaque(path.clone()),
        O::DrvDeep(path.clone()),
        O::Built {
            drv: path.clone(),
            output: b"out\xff".to_vec(),
        },
        O::Path(path),
    ]
}

fn string_with_texts<'r, 'h>(
    heap: &mut Heap<'h>,
    roots: &Roots<'r, 'h>,
    bytes: &[u8],
    context: &[O],
) -> ValueRoot<'r, 'h> {
    let items = heap.context_table().number(context);
    let context = heap.contexts(roots, &items).unwrap();
    heap.string_with_context(roots, bytes, context).unwrap()
}

fn check_contexts<'h>(heap: &Heap<'h>, strings: &[(u32, Lease<'h, ValueKind>)]) {
    for (seed, string) in strings {
        assert_eq!(
            owned_contexts(heap, string.root()),
            every_kind_of_context(*seed)
        );
    }
}

#[test]
fn contexts_survive_minor_sweeping_and_compacting_collections() {
    for workers in [1, 4] {
        let config = Config {
            workers,
            steady_threshold_bytes: None,
            trace_collections: false,
            threshold_bytes: 1 << 20,
            ..Config::default()
        };
        with_heap(config, |heap| {
            let mut strings = Vec::new();
            // Each half is smaller than the threshold, and both together are
            // larger, so that the third collection is a major one.
            for half in [0..6000, 6000..12000] {
                for seed in half {
                    heap.with_roots(|heap, roots| {
                        let context = every_kind_of_context(seed);
                        let string = string_with_texts(heap, roots, b"text", &context);
                        strings.push((seed, heap.persist(string)));
                    });
                }
                heap.collect_minor().unwrap();
                check_contexts(heap, &strings);
            }
            assert_eq!(heap.stats().minor_collections, 2);
            assert_eq!(heap.stats().major_collections, 0);
            // Nothing died, so this one sweeps instead of compacting.
            heap.collect_minor().unwrap();
            assert_eq!(heap.stats().major_collections, 1);
            assert_eq!(heap.stats().compacted_bytes, 0);
            check_contexts(heap, &strings);
            strings.retain(|(seed, _)| seed % 3 == 0);
            heap.collect().unwrap();
            assert!(heap.stats().compacted_bytes > 0);
            check_contexts(heap, &strings);
            assert_eq!(heap.context_stats().paths, 12000);
            assert_eq!(heap.context_stats().items, 6 * 12000);
        })
        .unwrap();
    }
}

#[test]
fn strings_that_depend_on_the_same_paths_share_one_context() {
    let stress = Config {
        stress: true,
        ..Config::default()
    };
    with_heap(stress, |heap| {
        heap.with_roots(|heap, roots| {
            let first = O::Opaque(b"00000000000000000000000000000000-first".to_vec());
            let last = O::Opaque(b"00000000000000000000000000000000-last".to_vec());
            // Numbered against their order.
            let b = string_with_texts(heap, roots, b"b", std::slice::from_ref(&last));
            let a = string_with_texts(heap, roots, b"a", std::slice::from_ref(&first));
            let plain = heap.string(roots, b"/bin:").unwrap();
            let created = heap.context_stats().items;
            let joined = heap
                .concat_strings(roots, &[b, plain, b], &[(b, 0), (plain, 1), (b, 6)])
                .unwrap();
            assert_eq!(heap.context_stats().items, created);
            heap.collect().unwrap();
            let (ValueView::String(ours), ValueView::String(theirs)) =
                (heap.view(joined), heap.view(b))
            else {
                panic!("strings")
            };
            assert!(std::ptr::eq(ours.contexts(), theirs.contexts()));
            assert_eq!(owned_contexts(heap, joined), std::slice::from_ref(&last));

            let both = heap
                .concat_strings(roots, &[b, a, joined], &[(b, 0), (a, 1), (joined, 2)])
                .unwrap();
            assert_eq!(heap.context_stats().items, created + 2);
            assert_eq!(owned_contexts(heap, both), [first, last.clone()]);

            // A lazy hash has another offset in the result.
            let hash = O::LazyHash { offset: 0, tree: 7 };
            let lazy = string_with_texts(heap, roots, &[b'0'; 32], &[hash, last.clone()]);
            let joined = heap
                .concat_strings(roots, &[plain, lazy], &[(lazy, 5)])
                .unwrap();
            heap.collect().unwrap();
            let moved = O::LazyHash { offset: 5, tree: 7 };
            assert_eq!(owned_contexts(heap, joined), [moved, last]);
        });
    })
    .unwrap();
}

/// Each worker meets the paths in an order of its own while the others collect,
/// and all of them must build the same contexts.
#[cfg(brix_parallel)]
#[test]
fn workers_build_the_same_contexts_while_others_collect() {
    let config = Config {
        threshold_bytes: 64 * 1024,
        chunk_bytes: 8 * 1024,
        steady_threshold_bytes: None,
        trace_collections: false,
        ..Config::default()
    };
    // SAFETY: every handle below comes from this heap or an attachment to it,
    // and none outlives the test.
    let mut heap = unsafe { Heap::new_parallel(config, 4) }.unwrap();
    let text = |seed: usize| O::Opaque(format!("{seed:032}-name").into_bytes());
    let attachments = [heap.attachment(1), heap.attachment(2), heap.attachment(3)];
    heap.blocking(|| {
        std::thread::scope(|scope| {
            for (worker, attachment) in attachments.into_iter().enumerate() {
                scope.spawn(move || {
                    let mut heap = attachment.attach().unwrap();
                    for round in 0..200 {
                        heap.with_roots(|heap, roots| {
                            let strings: Vec<_> = (0..20)
                                .map(|index| {
                                    let seed = (index * [1, 7, 11][worker] + worker) % 20;
                                    let text = [text(round * 20 + seed)];
                                    let string = string_with_texts(heap, roots, b"x", &text);
                                    heap.poll().unwrap();
                                    (string, 0)
                                })
                                .collect();
                            let joined = heap.concat_strings(roots, &[], &strings).unwrap();
                            heap.poll().unwrap();
                            let expected: Vec<_> =
                                (0..20).map(|seed| text(round * 20 + seed)).collect();
                            assert_eq!(owned_contexts(heap, joined), expected);
                        });
                    }
                });
            }
        });
    });
    assert!(heap.collection_epoch() > 0);
    assert_eq!(heap.context_stats().paths, 4000);
    assert_eq!(heap.context_stats().items, 3 * 200 * 40);
}
