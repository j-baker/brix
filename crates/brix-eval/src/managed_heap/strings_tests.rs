//! Strings and paths with their text inside, and the strings that refer to a
//! text elsewhere.

use super::*;
use crate::context_table::ContextItem;
use brix_store::AccessorId;

fn stress() -> Config {
    Config {
        stress: true,
        ..Config::default()
    }
}

/// Never collects by itself.
fn quiet() -> Config {
    Config {
        workers: 1,
        threshold_bytes: 1 << 30,
        ..Config::default()
    }
}

/// `len` bytes without a short period, none of which is zero.
fn text(len: usize) -> Vec<u8> {
    (0..len)
        .map(|index| (index % 251) as u8 ^ (index / 251) as u8 | 1)
        .collect()
}

fn contents<'v, 'h>(heap: &'v Heap<'h>, value: ValueRoot<'_, 'h>) -> &'v [u8] {
    let ValueView::String(string) = heap.view(value) else {
        panic!("string")
    };
    string.bytes()
}

fn contexts<'v, 'h>(heap: &'v Heap<'h>, value: ValueRoot<'_, 'h>) -> &'v [ContextItem] {
    let ValueView::String(string) = heap.view(value) else {
        panic!("string")
    };
    string.contexts()
}

/// The bytes of all live objects that hold strings, after a major collection.
fn string_memory(heap: &mut Heap<'_>) -> usize {
    heap.collect().unwrap();
    let usage = heap.space_usage();
    usage[STRING].1 + usage[BYTES].1 + usage[CONTEXTS].1
}

#[test]
fn texts_of_every_length_survive_every_kind_of_collection() {
    // Around each multiple of 8, and around the length from which texts are
    // outside.
    for len in (0..70).chain(shared_bytes::MIN_SHARED_BYTES - 9..shared_bytes::MIN_SHARED_BYTES + 9)
    {
        with_heap(quiet(), |heap| {
            heap.with_roots(|heap, roots| {
                let text = text(len);
                let items = [ContextItem::LazyPath(1), ContextItem::LazyPath(2)];
                let context = heap.contexts(roots, &items).unwrap();
                let plain = heap.string(roots, &text).unwrap();
                let with_context = heap.string_with_context(roots, &text, context).unwrap();
                let (left, right) = text.split_at(len / 3);
                let left = heap.string(roots, left).unwrap();
                let right = heap.string_with_context(roots, right, context).unwrap();
                let joined = heap
                    .concat_strings(roots, &[left, right], &[(right, len / 3)])
                    .unwrap();
                for collection in 0..4 {
                    for (value, items) in
                        [(plain, &[][..]), (with_context, &items), (joined, &items)]
                    {
                        assert_eq!(contents(heap, value), text, "{len} bytes");
                        assert_eq!(contexts(heap, value), items, "{len} bytes");
                    }
                    if collection % 2 == 0 {
                        heap.collect_minor().unwrap();
                    } else {
                        heap.collect().unwrap();
                    }
                }
            });
        })
        .unwrap();
    }
}

#[test]
fn every_substring_has_its_bytes_and_so_has_every_substring_of_it() {
    with_heap(quiet(), |heap| {
        // One text that is inside, and one that is outside.
        for len in [75, shared_bytes::MIN_SHARED_BYTES] {
            let text = text(len);
            heap.with_roots(|heap, roots| {
                let source = heap.string(roots, &text).unwrap();
                let bounds = [0, 1, 7, 8, 9, 31, 32, 33, 34, 40, len - 1, len];
                for start in bounds {
                    for end in bounds.into_iter().filter(|&end| end >= start) {
                        heap.with_roots(|heap, inner| {
                            let part = heap.substring(inner, source, start..end).unwrap();
                            assert_eq!(contents(heap, part), &text[start..end]);
                            let (a, b) = ((end - start) / 5, end - start);
                            let part = heap.substring(inner, part, a..b).unwrap();
                            assert_eq!(contents(heap, part), &text[start + a..end]);
                            heap.collect_minor().unwrap();
                            assert_eq!(contents(heap, part), &text[start + a..end]);
                        });
                    }
                }
            });
        }
    })
    .unwrap();
}

#[test]
fn only_a_long_substring_keeps_the_text_it_is_part_of() {
    with_heap(quiet(), |heap| {
        heap.with_roots(|heap, _| {
            let baseline = string_memory(heap);
            let text = text(1000);
            let short = heap.with_roots(|heap, inner| {
                let source = heap.string(inner, &text).unwrap();
                let part = heap.substring(inner, source, 3..35).unwrap();
                heap.persist(part)
            });
            // `space_usage` counts a length prefix of 8 for old objects as well.
            assert_eq!(string_memory(heap), baseline + 8 + 40);
            assert_eq!(contents(heap, short.root()), &text[3..35]);
            let long = heap.with_roots(|heap, inner| {
                let source = heap.string(inner, &text).unwrap();
                let part = heap.substring(inner, source, 3..36).unwrap();
                heap.persist(part)
            });
            assert!(string_memory(heap) >= baseline + 1000);
            assert_eq!(contents(heap, long.root()), &text[3..36]);
        });
    })
    .unwrap();
}

#[test]
fn a_substring_of_a_substring_does_not_keep_the_one_between_them() {
    with_heap(stress(), |heap| {
        heap.with_roots(|heap, roots| {
            let text = text(500);
            let source = heap.string(roots, &text).unwrap();
            let before = string_memory(heap);
            let part = heap.with_roots(|heap, inner| {
                let between = heap.substring(inner, source, 10..400).unwrap();
                let part = heap.substring(inner, between, 10..300).unwrap();
                roots.copy(part)
            });
            let one_reference = string_memory(heap) - before;
            assert_eq!(one_reference, 24);
            let (ours, theirs) = (contents(heap, part), contents(heap, source));
            assert!(std::ptr::eq(ours, &theirs[20..310]));
        });
    })
    .unwrap();
}

#[test]
fn paths_of_every_length_keep_their_text_accessor_and_literal() {
    with_heap(stress(), |heap| {
        heap.with_roots(|heap, roots| {
            let paths: Vec<_> = (0..50)
                .map(|len| {
                    let path = heap
                        .path(roots, AccessorId(len as u32), &text(len))
                        .unwrap();
                    if len % 2 == 0 {
                        heap.set_path_literal(path, GlobalNode(len as u32));
                    }
                    path
                })
                .collect();
            heap.collect().unwrap();
            for (len, &path) in paths.iter().enumerate() {
                let ValueView::Path(path) = heap.view(path) else {
                    panic!("path")
                };
                assert_eq!(path.bytes(), text(len));
                assert_eq!(path.accessor(), AccessorId(len as u32));
                let literal = (len % 2 == 0).then_some(GlobalNode(len as u32));
                assert_eq!(path.literal(), literal);
            }
        });
    })
    .unwrap();
}

#[test]
fn a_string_of_two_gibibytes_is_refused_before_anything_is_allocated() {
    with_heap(quiet(), |heap| {
        heap.with_roots(|heap, roots| {
            let part = heap.string(roots, &text(1 << 20)).unwrap();
            let used = heap.used_bytes();
            let result = heap.concat_strings(roots, &vec![part; 2 << 10], &[]);
            assert!(matches!(result, Err(Error::AllocationTooLarge)));
            assert_eq!(heap.used_bytes(), used);
        });
    })
    .unwrap();
}
