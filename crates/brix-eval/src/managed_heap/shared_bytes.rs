//! The weak table through which equal large strings share one byte block.
//!
//! A Nix program often builds the same large string many times: nixpkgs'
//! buildRustCrate interpolates its phase scripts afresh on every call, and a
//! flake check of a Rust workspace held tens of thousands of equal copies. Large
//! texts are therefore not inside their strings (see `strings`) but in byte
//! blocks, which are never written after they are filled, and a new string can
//! refer to an equal block that exists already. Sharing is invisible to Nix, and
//! contexts are not involved: each string has its own.
//!
//! Entries do not keep their blocks alive. As in `weak_seen`, a collection
//! promotes every nursery survivor, and old-generation objects neither move nor
//! die in a minor collection, so a minor collection rekeys only the entries
//! recorded since the previous one.
//!
//! An entry may name a block nothing else refers to any more. Reusing it is
//! sound until the next collection, because only a collection frees blocks, and
//! the same collection removes the entry.

use std::collections::HashMap;

use xxhash_rust::xxh3::Xxh3Default;

use super::heap_layout::RawSlice;
use super::slice;

/// Shorter strings are never looked up, and have their text inside. They are most
/// strings but few of the bytes, and the table would cost more than it saves: an
/// entry to record and rekey for each, and a hash where a short copy is enough.
pub(super) const MIN_SHARED_BYTES: usize = 2 << 10;

#[derive(Default)]
pub(super) struct SharedBytes {
    /// Blocks that were in the old generation at the previous collection, by
    /// the hash of their contents.
    settled: HashMap<u64, RawSlice<u8>>,
    /// Blocks recorded since the previous collection.
    recent: HashMap<u64, RawSlice<u8>>,
}

// SAFETY: the table stores and copies pointers and never follows them. In the
// parallel build it is behind the mutex in `Shared`, and the blocks belong to
// the heap all of its workers share; `same_bytes`, which does read a block, has
// its own contract.
#[cfg(brix_parallel)]
unsafe impl Send for SharedBytes {}

/// The destination reserved before a collection changes any root. A failed
/// collection drops it and leaves the table as it was.
pub(super) enum Rekeyed {
    /// A minor collection: the surviving recent entries at their new addresses.
    Promoted(Vec<(u64, RawSlice<u8>)>),
    /// A major collection: the whole surviving table.
    All(HashMap<u64, RawSlice<u8>>),
}

/// The table's key for the concatenation of `parts`, however it is split.
pub(super) fn hash<'b>(parts: impl IntoIterator<Item = &'b [u8]>) -> u64 {
    let mut hasher = Xxh3Default::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.digest()
}

/// Whether `block` holds exactly the concatenation of `parts`.
///
/// # Safety
/// `block` must be an initialized byte block of the caller's heap, and no
/// collection may have run since it was obtained from a root or the table.
pub(super) unsafe fn same_bytes<'b>(
    block: RawSlice<u8>,
    parts: impl IntoIterator<Item = &'b [u8]>,
) -> bool {
    // SAFETY: the caller guarantees an initialized, current block. Published
    // bytes are immutable and the borrow ends before this function returns.
    let mut rest: &[u8] = unsafe { slice(block) };
    for part in parts {
        match rest.strip_prefix(part) {
            Some(tail) => rest = tail,
            None => return false,
        }
    }
    rest.is_empty()
}

impl SharedBytes {
    /// A block whose contents have this hash. Different contents can have the
    /// same hash, so the caller must compare them with `same_bytes`, before
    /// anything that can collect.
    pub fn candidate(&self, hash: u64) -> Option<RawSlice<u8>> {
        self.recent
            .get(&hash)
            .or_else(|| self.settled.get(&hash))
            .copied()
    }

    /// Record a block, which must be a whole allocation and already filled. On
    /// a hash collision the newer block replaces the older: the older one only
    /// stops being found.
    pub fn insert(&mut self, hash: u64, block: RawSlice<u8>) {
        self.recent.insert(hash, block);
    }

    fn len(&self) -> usize {
        self.settled.len() + self.recent.len()
    }

    /// `collects_old`: whether the coming collection is a major one, as
    /// requested or because the old generation reached its budget.
    pub fn prepare(&mut self, collects_old: bool) -> Rekeyed {
        if collects_old {
            Rekeyed::All(HashMap::with_capacity(self.len()))
        } else {
            self.settled.reserve(self.recent.len());
            Rekeyed::Promoted(Vec::with_capacity(self.recent.len()))
        }
    }

    /// Called from a collection's weak-update callback, for the collection
    /// `rekeyed` was prepared for.
    pub fn relocate(&self, rekeyed: &mut Rekeyed, relocation: &brix_gc::raw::Relocation<'_>) {
        let lookup = |(&hash, block): (&u64, &RawSlice<u8>)| {
            relocation
                .lookup(block.ptr)
                .map(|pointer| (hash, RawSlice::new(pointer, block.len)))
        };
        match rekeyed {
            Rekeyed::Promoted(promoted) => {
                // Settled entries left alone through a major collection would
                // name dead or moved blocks.
                assert!(!relocation.collects_old());
                promoted.extend(self.recent.iter().filter_map(lookup));
            }
            Rekeyed::All(all) => {
                // Recent entries go last, so that they win a hash collision
                // here as they do in `candidate`.
                all.extend(self.settled.iter().filter_map(lookup));
                all.extend(self.recent.iter().filter_map(lookup));
            }
        }
    }

    pub fn commit(&mut self, rekeyed: Rekeyed) {
        self.recent.clear();
        match rekeyed {
            Rekeyed::Promoted(promoted) => self.settled.extend(promoted),
            Rekeyed::All(all) => self.settled = all,
        }
    }
}

// Compiled in both builds: the serial heap keeps the table in `Heap`, the
// parallel one in `Shared`, and the tests reach it through `with_shared_bytes`.
#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;
    use crate::context_table::ContextItem;

    /// Never collects by itself.
    fn quiet() -> Config {
        Config {
            workers: 1,
            threshold_bytes: 1 << 30,
            ..Config::default()
        }
    }

    fn stress() -> Config {
        Config {
            stress: true,
            ..quiet()
        }
    }

    /// Distinct contents of `len` bytes for each seed, without a short period.
    fn text(seed: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|index| (index % 251) as u8 ^ (index / 251) as u8 ^ seed)
            .collect()
    }

    /// Concatenate two halves, neither of which is long enough to share.
    fn joined<'r, 'h>(
        heap: &mut Heap<'h>,
        roots: &Roots<'r, 'h>,
        bytes: &[u8],
    ) -> ValueRoot<'r, 'h> {
        let middle = bytes.len() / 2;
        assert!(bytes.len() - middle < MIN_SHARED_BYTES);
        heap.with_roots(|heap, inner| {
            let left = heap.string(inner, &bytes[..middle]).unwrap();
            let right = heap.string(inner, &bytes[middle..]).unwrap();
            roots.copy(heap.concat_strings(inner, &[left, right], &[]).unwrap())
        })
    }

    fn contents<'v, 'h>(heap: &'v Heap<'h>, value: ValueRoot<'_, 'h>) -> &'v [u8] {
        let ValueView::String(string) = heap.view(value) else {
            panic!("string")
        };
        string.bytes()
    }

    fn with_tree<'r, 'h>(
        heap: &mut Heap<'h>,
        roots: &Roots<'r, 'h>,
        bytes: &[u8],
        tree: u32,
    ) -> ValueRoot<'r, 'h> {
        let context = heap
            .contexts(roots, &[ContextItem::LazyPath(tree)])
            .unwrap();
        heap.string_with_context(roots, bytes, context).unwrap()
    }

    fn trees<'h>(heap: &Heap<'h>, value: ValueRoot<'_, 'h>) -> Vec<u32> {
        let ValueView::String(string) = heap.view(value) else {
            panic!("string")
        };
        string
            .contexts()
            .iter()
            .map(|context| match *context {
                ContextItem::LazyPath(tree) => tree,
                other => panic!("unexpected context {other:?}"),
            })
            .collect()
    }

    fn shares<'h>(heap: &Heap<'h>, a: ValueRoot<'_, 'h>, b: ValueRoot<'_, 'h>) -> bool {
        std::ptr::eq(contents(heap, a), contents(heap, b))
    }

    fn entries(heap: &mut Heap<'_>) -> (usize, usize) {
        heap.with_shared_bytes(|table| (table.settled.len(), table.recent.len()))
    }

    #[test]
    fn equal_large_strings_share_one_block_and_different_ones_do_not() {
        with_owned_heap(quiet(), |mut heap| {
            heap.with_roots(|heap, roots| {
                let bytes = text(1, 3000);
                let first = joined(heap, roots, &bytes);
                let used = heap.space_usage()[BYTES].1;
                // However the same bytes are split, and however they are built.
                let parts: Vec<_> = bytes
                    .chunks(700)
                    .map(|part| heap.string(roots, part).unwrap())
                    .collect();
                let split = heap.space_usage()[BYTES].1;
                assert_eq!(split, used, "short texts are inside their strings");
                let second = heap.concat_strings(roots, &parts, &[]).unwrap();
                let third = heap.string(roots, &bytes).unwrap();
                assert_eq!(heap.space_usage()[BYTES].1, split, "no second copy");
                assert!(shares(heap, first, second));
                assert!(shares(heap, first, third));
                assert_eq!(contents(heap, second), bytes);

                let other = joined(heap, roots, &text(2, 3000));
                assert!(!shares(heap, first, other));
                assert_eq!(contents(heap, other), text(2, 3000));
                // A prefix is a different string.
                let prefix = joined(heap, roots, &bytes[..2999]);
                assert!(!shares(heap, first, prefix));
                assert_eq!(contents(heap, prefix), &bytes[..2999]);
                assert_eq!(entries(heap), (0, 3));
            });
        })
        .unwrap();
    }

    #[test]
    fn only_strings_of_the_minimum_length_enter_the_table() {
        with_owned_heap(quiet(), |mut heap| {
            heap.with_roots(|heap, roots| {
                let short = text(1, MIN_SHARED_BYTES - 1);
                let first = joined(heap, roots, &short);
                let second = heap.string(roots, &short).unwrap();
                assert!(!shares(heap, first, second));
                assert_eq!(entries(heap), (0, 0));
                let long = text(1, MIN_SHARED_BYTES);
                let first = joined(heap, roots, &long);
                let second = heap.string(roots, &long).unwrap();
                assert!(shares(heap, first, second));
                assert_eq!(entries(heap), (0, 1));
            });
        })
        .unwrap();
    }

    #[test]
    fn a_hash_collision_compares_the_bytes() {
        with_owned_heap(quiet(), |mut heap| {
            heap.with_roots(|heap, roots| {
                let (wanted, other) = (text(1, 3000), text(2, 3000));
                let key = hash([wanted.as_slice()]);
                let impostor = heap.string(roots, &other).unwrap();
                let ValueView::String(string) = heap.view(impostor) else {
                    panic!("string")
                };
                // The view is current, and the block is only recorded.
                let bytes = string.bytes();
                let block = RawSlice::new(NonNull::from(bytes).cast(), bytes.len());
                for concatenate in [true, false] {
                    heap.with_shared_bytes(|table| table.insert(key, block));
                    let value = if concatenate {
                        joined(heap, roots, &wanted)
                    } else {
                        heap.string(roots, &wanted).unwrap()
                    };
                    assert!(!shares(heap, value, impostor));
                    assert_eq!(contents(heap, value), wanted);
                    assert_eq!(contents(heap, impostor), other);
                    // The newer block took the entry.
                    let again = joined(heap, roots, &wanted);
                    assert!(shares(heap, value, again));
                }
            });
        })
        .unwrap();
    }

    #[test]
    fn shared_bytes_keep_separate_contexts() {
        with_owned_heap(stress(), |mut heap| {
            heap.with_roots(|heap, roots| {
                let bytes = text(1, 3000);
                let one = with_tree(heap, roots, &bytes, 1);
                let two = with_tree(heap, roots, &bytes, 2);
                let plain = joined(heap, roots, &bytes);
                let concatenated = heap.concat_strings(roots, &[plain], &[(two, 0)]).unwrap();
                for _ in 0..2 {
                    assert!(shares(heap, one, two));
                    assert!(shares(heap, one, plain));
                    assert!(shares(heap, one, concatenated));
                    assert_eq!(trees(heap, one), [1]);
                    assert_eq!(trees(heap, two), [2]);
                    assert!(trees(heap, plain).is_empty());
                    assert_eq!(trees(heap, concatenated), [2]);
                    heap.collect().unwrap();
                }
            });
        })
        .unwrap();
    }

    #[test]
    fn entries_follow_live_blocks_and_do_not_keep_dead_ones() {
        with_owned_heap(quiet(), |mut heap| {
            heap.with_roots(|heap, roots| {
                let (live, dead) = (text(1, 3000), text(2, 3000));
                let kept = joined(heap, roots, &live);
                heap.with_roots(|heap, inner| {
                    joined(heap, inner, &dead);
                });
                assert_eq!(entries(heap), (0, 2));
                let young = contents(heap, kept).as_ptr();
                // A nursery survivor moves; the garbage leaves the table.
                heap.collect_minor().unwrap();
                assert_eq!(heap.stats().minor_collections, 1);
                assert_eq!(entries(heap), (1, 0));
                assert_ne!(contents(heap, kept).as_ptr(), young);
                let again = joined(heap, roots, &live);
                assert!(shares(heap, kept, again), "found at its new address");
                assert_eq!(entries(heap), (1, 0));

                // A settled entry is left alone by minor collections, beside a
                // recent one that is promoted.
                let second = joined(heap, roots, &dead);
                assert_eq!(entries(heap), (1, 1));
                heap.collect_minor().unwrap();
                assert_eq!(entries(heap), (2, 0));
                let found = joined(heap, roots, &dead);
                assert!(shares(heap, second, found));
                let found = joined(heap, roots, &live);
                assert!(shares(heap, kept, found));

                // A major collection may move old blocks too.
                heap.collect().unwrap();
                assert_eq!(entries(heap), (2, 0));
                let found = joined(heap, roots, &live);
                assert!(shares(heap, kept, found));
                assert_eq!(contents(heap, found), live);
            });
            // Nothing refers to the settled blocks now. A minor collection
            // frees no old block, so their entries may stay; a major one
            // removes them with the blocks.
            heap.collect_minor().unwrap();
            assert_eq!(entries(&mut heap), (2, 0));
            heap.collect().unwrap();
            assert_eq!(entries(&mut heap), (0, 0));
            assert_eq!(heap.space_usage()[BYTES].1, 0, "entries are weak");
        })
        .unwrap();
    }

    #[test]
    fn an_unreferenced_block_can_be_shared_until_the_next_collection() {
        with_owned_heap(quiet(), |mut heap| {
            heap.with_roots(|heap, roots| {
                let bytes = text(1, 3000);
                let block = heap.with_roots(|heap, inner| {
                    let value = joined(heap, inner, &bytes);
                    contents(heap, value).as_ptr()
                });
                let revived = joined(heap, roots, &bytes);
                assert_eq!(contents(heap, revived).as_ptr(), block);
                heap.collect_minor().unwrap();
                assert_eq!(contents(heap, revived), bytes);
                heap.collect().unwrap();
                assert_eq!(contents(heap, revived), bytes);
            });
        })
        .unwrap();
    }

    #[test]
    fn sharing_survives_a_collection_at_every_allocation() {
        with_owned_heap(stress(), |mut heap| {
            heap.with_roots(|heap, roots| {
                let texts: Vec<_> = (0..4).map(|seed| text(seed, 2500)).collect();
                let kept: Vec<_> = texts[..2]
                    .iter()
                    .map(|bytes| joined(heap, roots, bytes))
                    .collect();
                for round in 0..40 {
                    heap.with_roots(|heap, inner| {
                        let bytes = &texts[round % 4];
                        let value = joined(heap, inner, bytes);
                        assert_eq!(contents(heap, value), bytes);
                        if let Some(&first) = kept.get(round % 4) {
                            assert!(shares(heap, first, value));
                        }
                        if round % 7 == 0 {
                            heap.collect().unwrap();
                        }
                    });
                }
                for (value, bytes) in kept.iter().zip(&texts) {
                    assert_eq!(contents(heap, *value), bytes);
                }
            });
        })
        .unwrap();
    }

    // `collect` always compacts. A minor collection that finds the old
    // generation over its budget becomes a major one, which sweeps a densely
    // packed heap in place: blocks die without the survivors moving.
    #[test]
    fn entries_follow_a_minor_collection_that_becomes_a_sweeping_major() {
        let config = Config {
            threshold_bytes: 64 << 10,
            ..quiet()
        };
        with_owned_heap(config, |mut heap| {
            heap.with_roots(|heap, roots| {
                let dead = heap.with_roots(|heap, roots| {
                    let value = joined(heap, roots, &text(200, 3000));
                    heap.persist(value)
                });
                heap.collect_minor().unwrap();
                assert_eq!(heap.stats().major_collections, 0);
                assert_eq!(entries(heap), (1, 0));
                // Dead from here on, but in the old generation.
                drop(dead);
                let texts: Vec<_> = (0..40).map(|seed| text(seed, 3000)).collect();
                let kept: Vec<_> = texts.iter().map(|t| joined(heap, roots, t)).collect();
                heap.collect_minor().unwrap();
                assert!(heap.stats().major_collections > 0);
                assert_eq!(heap.stats().compacted_bytes, 0);
                // The unreferenced block is gone and every other one is found.
                assert_eq!(entries(heap), (kept.len(), 0));
                for (value, bytes) in kept.iter().zip(&texts) {
                    assert_eq!(contents(heap, *value), bytes);
                    let again = joined(heap, roots, bytes);
                    assert!(shares(heap, *value, again));
                }
            });
        })
        .unwrap();
    }

    // A collector that fails after `prepare` never reaches `commit`: its
    // reservations all happen before it changes a root.
    #[test]
    fn a_destination_that_is_not_committed_leaves_the_table_intact() {
        with_owned_heap(quiet(), |mut heap| {
            heap.with_roots(|heap, roots| {
                let (old, new) = (text(1, 3000), text(2, 3000));
                let settled = joined(heap, roots, &old);
                heap.collect_minor().unwrap();
                let recent = joined(heap, roots, &new);
                for collects_old in [false, true] {
                    heap.with_shared_bytes(|table| drop(table.prepare(collects_old)));
                    assert_eq!(entries(heap), (1, 1));
                    let found = joined(heap, roots, &old);
                    assert!(shares(heap, settled, found));
                    let found = joined(heap, roots, &new);
                    assert!(shares(heap, recent, found));
                }
                heap.collect().unwrap();
                assert_eq!(entries(heap), (2, 0));
            });
        })
        .unwrap();
    }

    #[cfg(brix_parallel)]
    mod workers {
        use super::*;

        fn heap(config: Config) -> Heap<'static> {
            // SAFETY: every handle the tests below use comes from this heap or
            // an attachment to it, and none outlives the test.
            unsafe { Heap::new_parallel(config, 3) }.unwrap()
        }

        #[test]
        fn a_block_is_shared_across_workers_and_followed_by_the_collector() {
            let mut heap = heap(quiet());
            let bytes = text(1, 3000);
            let attachment = heap.attachment(1);
            let theirs = heap.blocking(|| {
                std::thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            let mut heap = attachment.attach().unwrap();
                            heap.with_roots(|heap, roots| {
                                let value = joined(heap, roots, &bytes);
                                heap.persist(value)
                            })
                        })
                        .join()
                        .unwrap()
                })
            });
            heap.with_roots(|heap, roots| {
                // The block is still in the other worker's nursery.
                let ours = joined(heap, roots, &bytes);
                assert!(shares(heap, ours, theirs.root()));
                for major in [false, true] {
                    heap.collect_generation(major).unwrap();
                    assert_eq!(entries(heap), (1, 0));
                    assert!(shares(heap, ours, theirs.root()));
                    let again = joined(heap, roots, &bytes);
                    assert!(shares(heap, ours, again));
                    assert_eq!(contents(heap, ours), bytes);
                }
            });
            drop(theirs);
            heap.collect().unwrap();
            assert_eq!(entries(&mut heap), (0, 0));
        }

        #[test]
        fn workers_share_while_others_collect() {
            let mut heap = heap(Config {
                threshold_bytes: 64 * 1024,
                chunk_bytes: 8 * 1024,
                ..quiet()
            });
            let texts: Vec<_> = (0..4).map(|seed| text(seed, 3000)).collect();
            let attachments = [heap.attachment(1), heap.attachment(2)];
            heap.blocking(|| {
                std::thread::scope(|scope| {
                    for attachment in attachments {
                        scope.spawn(|| {
                            let mut heap = attachment.attach().unwrap();
                            for round in 0..400 {
                                heap.with_roots(|heap, roots| {
                                    let bytes = &texts[round % 4];
                                    let first = joined(heap, roots, bytes);
                                    heap.poll().unwrap();
                                    let second = joined(heap, roots, bytes);
                                    heap.poll().unwrap();
                                    assert_eq!(contents(heap, first), bytes);
                                    assert_eq!(contents(heap, second), bytes);
                                });
                            }
                        });
                    }
                });
            });
            assert!(heap.collection_epoch() > 0);
            heap.collect().unwrap();
            assert_eq!(entries(&mut heap), (0, 0));
        }

        #[test]
        fn a_failed_collection_leaves_the_table_intact() {
            let mut heap = heap(quiet());
            // Collect one worker's nursery on its own, which mutators must
            // never do: the coordinator then refuses to absorb that nursery.
            let mut other = heap.attachment(1).attach().unwrap();
            other.with_roots(|other, roots| {
                other.cell(roots, roots.null()).unwrap();
                let registry = other.registry.clone();
                // SAFETY: this worker has allocated only the cell rooted in its
                // own registry, and no view of it exists.
                let collected = unsafe {
                    other
                        .raw
                        .collect(|tracer| registry.trace_roots(tracer), |_| {})
                };
                collected.unwrap();
            });
            drop(other);
            heap.with_roots(|heap, roots| {
                let bytes = text(1, 3000);
                let value = joined(heap, roots, &bytes);
                for major in [false, true] {
                    assert_eq!(heap.collect_generation(major), Err(Error::InvalidRange));
                    assert_eq!(entries(heap), (0, 1));
                    let again = joined(heap, roots, &bytes);
                    assert!(shares(heap, value, again));
                }
            });
        }
    }
}
