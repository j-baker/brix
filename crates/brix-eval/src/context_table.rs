//! Numbers for the store paths that string contexts name.
//!
//! Every Nix string carries a context, the store paths it depends on, and a
//! path is named by very many strings: a derivation's path is the text of its
//! `drvPath` and in the context of every string built from any of its outputs.
//! The managed heap therefore keeps no text in a context. Its elements are
//! [`ContextItem`]s, which name a path by its number in the evaluation's
//! [`ContextTable`].
//!
//! The table keeps every path until the evaluation ends. So does the virtual
//! store for the derivations, and a valid path's entry shares the store's
//! reference-counted text.
//!
//! **Numbers say nothing about order.** They are handed out as paths are first
//! met, which depends on timing when several workers evaluate. Contexts are
//! kept in Nix's order, by kind and then by text, and [`ContextTable::compare`]
//! is the only way to get it: the numbers and the items deliberately do not
//! implement `Ord`. Equality needs no text, because equal text has one number.
//!
//! Output names have a second table rather than being symbols. Attribute sets
//! iterate in the order their symbols were created, and Nix creates none for
//! the output names in a context, so neither may we.

use std::cmp::Ordering;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

use brix_store::{StorePath, StorePathError};
use hashbrown::{DefaultHashBuilder, HashTable};

use crate::runtime::cell::{OnceCell, RefCell};
use crate::runtime::rc::Rc;
use crate::value::ContextElem;

/// The number of a store path's base name (`<hash>-<name>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PathId(u32);

/// The number of a derivation output's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OutputId(u32);

/// One element of a string context, as [`ContextElem`] but with numbers for
/// text. It holds no heap pointer, so it may be kept across a collection. Only
/// the [`ContextTable`] that made its numbers can interpret it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContextItem {
    LazyHash { offset: u32, tree: u32 },
    LazyPath(u32),
    Opaque(PathId),
    DrvDeep(PathId),
    Built { drv: PathId, output: OutputId },
    Path(PathId),
}

// Contexts are among the most numerous heap objects.
const _: () = assert!(size_of::<ContextItem>() == 12 && align_of::<ContextItem>() == 4);

impl ContextItem {
    /// Whether this counts as context in the language (`builtins.hasContext`).
    pub fn is_real(self) -> bool {
        matches!(
            self,
            Self::Opaque(_) | Self::DrvDeep(_) | Self::Built { .. }
        )
    }

    pub fn is_lazy_hash(self) -> bool {
        matches!(self, Self::LazyHash { .. })
    }

    /// The position of this kind among the others, as in [`ContextElem`].
    fn kind(self) -> u8 {
        match self {
            Self::LazyHash { .. } => 0,
            Self::LazyPath(_) => 1,
            Self::Opaque(_) => 2,
            Self::DrvDeep(_) => 3,
            Self::Built { .. } => 4,
            Self::Path(_) => 5,
        }
    }
}

/// What the table keeps of a path.
enum PathEntry {
    /// Validated once, here, however many derivations it is an input of.
    Valid(StorePath),
    /// An embedder can give a string any bytes as context. They are an error
    /// only where a store path is needed.
    Invalid(Box<[u8]>),
}

impl AsRef<[u8]> for PathEntry {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Valid(path) => path.as_str().as_bytes(),
            Self::Invalid(text) => text,
        }
    }
}

/// See the module documentation. One per evaluation, shared by its workers.
pub(crate) struct ContextTable {
    paths: Interner<PathEntry>,
    outputs: Interner<Box<[u8]>>,
    /// Context elements allocated by the heaps that are gone.
    items: AtomicU64,
}

/// Figures for `BRIX_TIMINGS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextStats {
    pub paths: usize,
    pub path_bytes: usize,
    /// Elements written to the heap. Strings that share a context count once.
    pub items: u64,
}

impl std::fmt::Display for ContextStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "string contexts: {} distinct store paths, {} bytes of path text, {} elements created",
            self.paths, self.path_bytes, self.items
        )
    }
}

impl ContextTable {
    pub fn new() -> Self {
        Self {
            paths: Interner::new(PATH_SHARDS),
            // A handful of names, nearly always found: readers share the lock.
            outputs: Interner::new(1),
            items: AtomicU64::new(0),
        }
    }

    pub fn path(&self, path: &StorePath) -> PathId {
        let text = path.as_str().as_bytes();
        PathId(self.paths.intern(text, || PathEntry::Valid(path.clone())))
    }

    /// The number of a base name that need not be a valid one.
    pub fn path_from_text(&self, text: &[u8]) -> PathId {
        PathId(self.paths.intern(text, || match StorePath::new(text) {
            Ok(path) => PathEntry::Valid(path),
            Err(_) => PathEntry::Invalid(text.into()),
        }))
    }

    pub fn output(&self, name: &[u8]) -> OutputId {
        OutputId(self.outputs.intern(name, || name.into()))
    }

    pub fn path_text(&self, path: PathId) -> &[u8] {
        self.paths.get(path.0).as_ref()
    }

    /// The path itself, or what is wrong with its text.
    pub fn store_path(&self, path: PathId) -> Result<StorePath, StorePathError> {
        match self.paths.get(path.0) {
            PathEntry::Valid(path) => Ok(path.clone()),
            PathEntry::Invalid(text) => StorePath::new(text),
        }
    }

    pub fn output_name(&self, output: OutputId) -> &[u8] {
        self.outputs.get(output.0)
    }

    /// Nix's order of context elements: that of [`ContextElem`], by kind and
    /// then by text.
    pub fn compare(&self, a: ContextItem, b: ContextItem) -> Ordering {
        use ContextItem::*;
        match (a, b) {
            (
                LazyHash { offset, tree },
                LazyHash {
                    offset: other_offset,
                    tree: other_tree,
                },
            ) => (offset, tree).cmp(&(other_offset, other_tree)),
            (LazyPath(a), LazyPath(b)) => a.cmp(&b),
            (Opaque(a), Opaque(b)) | (DrvDeep(a), DrvDeep(b)) | (Path(a), Path(b)) => {
                self.paths.compare(a.0, b.0)
            }
            (
                Built { drv, output },
                Built {
                    drv: other_drv,
                    output: other_output,
                },
            ) => self
                .paths
                .compare(drv.0, other_drv.0)
                .then_with(|| self.outputs.compare(output.0, other_output.0)),
            _ => a.kind().cmp(&b.kind()),
        }
    }

    /// Put elements in Nix's order. Equal ones end up next to each other, for
    /// `dedup`. The input is mostly a few contexts one after the other, each in
    /// order already, which a stable sort merges instead of sorting again.
    pub fn sort(&self, items: &mut [ContextItem]) {
        items.sort_by(|&a, &b| self.compare(a, b));
    }

    /// Whether the elements are as every string's context must be: in Nix's
    /// order and without duplicates.
    pub fn is_canonical(&self, items: &[ContextItem]) -> bool {
        items.is_sorted_by(|&a, &b| self.compare(a, b).is_lt())
    }

    pub fn item(&self, elem: &ContextElem<'_>) -> ContextItem {
        match *elem {
            ContextElem::LazyHash { offset, tree } => ContextItem::LazyHash { offset, tree },
            ContextElem::LazyPath(tree) => ContextItem::LazyPath(tree),
            ContextElem::Opaque(path) => ContextItem::Opaque(self.path_from_text(path.as_bytes())),
            ContextElem::DrvDeep(path) => {
                ContextItem::DrvDeep(self.path_from_text(path.as_bytes()))
            }
            ContextElem::Built { drv, output } => ContextItem::Built {
                drv: self.path_from_text(drv.as_bytes()),
                output: self.output(output),
            },
            ContextElem::Path(path) => ContextItem::Path(self.path_from_text(path.as_bytes())),
        }
    }
}

/// A heap's access to the table. It counts the elements its heap creates, so
/// that workers do not contend for a counter, and adds them to the table's when
/// the heap goes.
pub(crate) struct ContextTableHandle {
    table: Rc<ContextTable>,
    created: u64,
}

impl ContextTableHandle {
    pub fn new(table: Rc<ContextTable>) -> Self {
        Self { table, created: 0 }
    }

    pub fn table(&self) -> &Rc<ContextTable> {
        &self.table
    }

    pub fn count_created(&mut self, items: usize) {
        self.created += items as u64;
    }

    /// Leaves out the elements of other workers that are still attached.
    pub fn stats(&self) -> ContextStats {
        let (paths, path_bytes) = self.table.paths.usage();
        ContextStats {
            paths,
            path_bytes,
            items: self.table.items.load(Relaxed) + self.created,
        }
    }
}

impl Drop for ContextTableHandle {
    fn drop(&mut self) {
        self.table.items.fetch_add(self.created, Relaxed);
    }
}

/// Locks for finding a path's number. Most lookups find it and take their lock
/// for reading, and a new path takes one of these for writing.
const PATH_SHARDS: usize = if cfg!(brix_parallel) { 64 } else { 1 };

/// Gives each distinct text a number, and keeps one `T` for it.
struct Interner<T> {
    entries: AppendOnly<T>,
    shards: Box<[Shard]>,
    hasher: DefaultHashBuilder,
}

/// The numbers of the texts whose hash selects this shard. Workers write to the
/// lock even to read, so it must not share a cache line with another shard's
/// (processors fetch lines in pairs).
#[derive(Default)]
#[cfg_attr(brix_parallel, repr(align(128)))]
struct Shard(RefCell<HashTable<u32>>);

impl<T: AsRef<[u8]>> Interner<T> {
    fn new(shards: usize) -> Self {
        Self {
            entries: AppendOnly::new(),
            shards: (0..shards).map(|_| Shard::default()).collect(),
            hasher: DefaultHashBuilder::default(),
        }
    }

    /// The lock is held for operations on this table only: nothing here can
    /// reach a collection safepoint or wait for another worker's evaluation.
    fn intern(&self, text: &[u8], entry: impl FnOnce() -> T) -> u32 {
        let hash = self.hasher.hash_one(text);
        // The map uses the lowest bits and the top seven.
        let Shard(numbers) = &self.shards[(hash >> 40) as usize % self.shards.len()];
        let same = |&number: &u32| self.get(number).as_ref() == text;
        if let Some(&number) = numbers.borrow().find(hash, same) {
            return number;
        }
        let entry = entry();
        let mut numbers = numbers.borrow_mut();
        // Another worker may have added it since.
        if let Some(&number) = numbers.find(hash, same) {
            return number;
        }
        let number = self.entries.push(entry);
        numbers.insert_unique(hash, number, |&number| {
            self.hasher.hash_one(self.get(number).as_ref())
        });
        number
    }

    #[inline]
    fn get(&self, number: u32) -> &T {
        self.entries
            .get(number)
            .expect("a number is used with the table it came from")
    }

    /// By text. One number means one text, which most comparisons see.
    #[inline]
    fn compare(&self, a: u32, b: u32) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        self.get(a).as_ref().cmp(self.get(b).as_ref())
    }

    /// The number of entries and the length of their texts.
    fn usage(&self) -> (usize, usize) {
        let count = self.entries.len();
        // A worker may not have filled in its newest entry yet.
        let texts = (0..count).filter_map(|number| self.entries.get(number));
        (count as usize, texts.map(|text| text.as_ref().len()).sum())
    }
}

/// A list whose entries never move or change, so that readers need no lock. It
/// grows by buckets, each as large as all before it together.
struct AppendOnly<T> {
    buckets: [OnceCell<Box<[OnceCell<T>]>>; BUCKETS],
    len: AtomicU32,
}

const FIRST_BUCKET_BITS: u32 = 6;
/// Enough for every `u32`.
const BUCKETS: usize = (u32::BITS + 1 - FIRST_BUCKET_BITS) as usize;

/// The bucket of an entry, its position there, and the bucket's length.
#[inline]
fn locate(number: u32) -> (usize, usize, usize) {
    let position = u64::from(number) + (1 << FIRST_BUCKET_BITS);
    let bits = position.ilog2();
    let length = 1u64 << bits;
    (
        (bits - FIRST_BUCKET_BITS) as usize,
        (position - length) as usize,
        length as usize,
    )
}

impl<T> AppendOnly<T> {
    fn new() -> Self {
        Self {
            buckets: [const { OnceCell::new() }; BUCKETS],
            len: AtomicU32::new(0),
        }
    }

    fn len(&self) -> u32 {
        self.len.load(Relaxed)
    }

    fn push(&self, value: T) -> u32 {
        // Only hands out the number. Whoever reads the entry synchronizes with
        // the cells that hold it.
        let number = self.len.fetch_add(1, Relaxed);
        assert!(
            number != u32::MAX,
            "too many store paths in string contexts"
        );
        let (bucket, index, length) = locate(number);
        let bucket =
            self.buckets[bucket].get_or_init(|| (0..length).map(|_| OnceCell::new()).collect());
        assert!(
            bucket[index].set(value).is_ok(),
            "a number is handed out once"
        );
        number
    }

    #[inline]
    fn get(&self, number: u32) -> Option<&T> {
        let (bucket, index, _) = locate(number);
        self.buckets[bucket].get()?[index].get()
    }
}

/// Contexts with their text, for tests. Its derived order is the rule that
/// contexts followed when their elements held text, and that
/// [`ContextTable::compare`] must reproduce.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum OwnedContext {
    LazyHash { offset: u32, tree: u32 },
    LazyPath(u32),
    Opaque(Vec<u8>),
    DrvDeep(Vec<u8>),
    Built { drv: Vec<u8>, output: Vec<u8> },
    Path(Vec<u8>),
}

#[cfg(test)]
impl ContextTable {
    pub fn number(&self, context: &[OwnedContext]) -> Vec<ContextItem> {
        let number = |element: &OwnedContext| match element {
            OwnedContext::LazyHash { offset, tree } => ContextItem::LazyHash {
                offset: *offset,
                tree: *tree,
            },
            OwnedContext::LazyPath(tree) => ContextItem::LazyPath(*tree),
            OwnedContext::Opaque(path) => ContextItem::Opaque(self.path_from_text(path)),
            OwnedContext::DrvDeep(path) => ContextItem::DrvDeep(self.path_from_text(path)),
            OwnedContext::Built { drv, output } => ContextItem::Built {
                drv: self.path_from_text(drv),
                output: self.output(output),
            },
            OwnedContext::Path(path) => ContextItem::Path(self.path_from_text(path)),
        };
        context.iter().map(number).collect()
    }

    pub fn spell_out(&self, context: &[ContextItem]) -> Vec<OwnedContext> {
        let text = |path| self.path_text(path).to_vec();
        let spell_out = |item: &ContextItem| match *item {
            ContextItem::LazyHash { offset, tree } => OwnedContext::LazyHash { offset, tree },
            ContextItem::LazyPath(tree) => OwnedContext::LazyPath(tree),
            ContextItem::Opaque(path) => OwnedContext::Opaque(text(path)),
            ContextItem::DrvDeep(path) => OwnedContext::DrvDeep(text(path)),
            ContextItem::Built { drv, output } => OwnedContext::Built {
                drv: text(drv),
                output: self.output_name(output).to_vec(),
            },
            ContextItem::Path(path) => OwnedContext::Path(text(path)),
        };
        context.iter().map(spell_out).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::seq::SliceRandom;
    use rand::{RngExt, SeedableRng};
    use rand_pcg::Pcg64;

    const HASH: &str = "00000000000000000000000000000000";

    /// Valid paths, and everything else a context could hold: no text at all,
    /// prefixes of one another, and bytes that are not UTF-8.
    fn texts() -> Vec<Vec<u8>> {
        let mut texts: Vec<Vec<u8>> = vec![
            b"".to_vec(),
            b"a".to_vec(),
            b"ab".to_vec(),
            b"\0".to_vec(),
            b"\xff".to_vec(),
            b"\xff\xfe".to_vec(),
            "\u{fc}".as_bytes().to_vec(),
            HASH.as_bytes().to_vec(),
            format!("{HASH}-").into_bytes(),
            format!("{HASH}-\u{fc}").into_bytes(),
            format!("{HASH}-a/b").into_bytes(),
        ];
        for index in 0..40 {
            texts.push(format!("{index:032}-name").into_bytes());
            texts.push(format!("{index:032}-name.drv").into_bytes());
            texts.push(format!("{HASH}-name-{index}").into_bytes());
        }
        texts
    }

    fn random_context(rng: &mut Pcg64, texts: &[Vec<u8>]) -> Vec<OwnedContext> {
        let outputs: [&[u8]; 6] = [b"out", b"dev", b"", b"o", b"out\xff", b"\xff"];
        let length = rng.random_range(0..40);
        (0..length)
            .map(|_| {
                let path = texts[rng.random_range(0..texts.len())].clone();
                match rng.random_range(0..6) {
                    0 => OwnedContext::LazyHash {
                        offset: rng.random_range(0..3),
                        tree: rng.random_range(0..3),
                    },
                    1 => OwnedContext::LazyPath(rng.random_range(0..3)),
                    2 => OwnedContext::Opaque(path),
                    3 => OwnedContext::DrvDeep(path),
                    4 => OwnedContext::Built {
                        drv: path,
                        output: outputs[rng.random_range(0..outputs.len())].to_vec(),
                    },
                    _ => OwnedContext::Path(path),
                }
            })
            .collect()
    }

    fn assert_follows_text_order(table: &ContextTable, rng: &mut Pcg64, texts: &[Vec<u8>]) {
        for _ in 0..300 {
            let mut expected = random_context(rng, texts);
            let mut items = table.number(&expected);
            assert_eq!(table.spell_out(&items), expected);
            for (a, text_a) in items.iter().zip(&expected) {
                for (b, text_b) in items.iter().zip(&expected) {
                    assert_eq!(table.compare(*a, *b), text_a.cmp(text_b));
                    assert_eq!(a == b, text_a == text_b);
                }
            }
            expected.sort();
            table.sort(&mut items);
            assert_eq!(table.spell_out(&items), expected);
            expected.dedup();
            items.dedup();
            assert_eq!(table.spell_out(&items), expected);
            assert!(table.is_canonical(&items));
            if let [first, .., last] = items[..] {
                assert!(!table.is_canonical(&[last, first]));
                assert!(!table.is_canonical(&[first, first]));
            }
        }
    }

    #[test]
    fn contexts_are_ordered_by_text_whatever_the_numbers() {
        let mut rng = Pcg64::seed_from_u64(1);
        for _ in 0..4 {
            let table = ContextTable::new();
            let mut texts = texts();
            texts.shuffle(&mut rng);
            for text in &texts {
                table.path_from_text(text);
            }
            assert_follows_text_order(&table, &mut rng, &texts);
        }
    }

    #[test]
    fn a_context_element_and_its_numbered_form_agree() {
        let table = ContextTable::new();
        let path = format!("{HASH}-x.drv");
        let elements = [
            ContextElem::LazyHash { offset: 4, tree: 5 },
            ContextElem::LazyPath(6),
            ContextElem::Opaque(&path),
            ContextElem::DrvDeep("not a store path"),
            ContextElem::Built {
                drv: &path,
                output: b"out\xff",
            },
            ContextElem::Path(&path),
        ];
        let items: Vec<_> = elements.iter().map(|elem| table.item(elem)).collect();
        assert_eq!(
            table.spell_out(&items),
            [
                OwnedContext::LazyHash { offset: 4, tree: 5 },
                OwnedContext::LazyPath(6),
                OwnedContext::Opaque(path.clone().into()),
                OwnedContext::DrvDeep(b"not a store path".to_vec()),
                OwnedContext::Built {
                    drv: path.clone().into(),
                    output: b"out\xff".to_vec(),
                },
                OwnedContext::Path(path.clone().into()),
            ]
        );
        for (a, elem_a) in items.iter().zip(&elements) {
            for (b, elem_b) in items.iter().zip(&elements) {
                assert_eq!(table.compare(*a, *b), elem_a.cmp(elem_b));
            }
        }
    }

    #[test]
    fn a_path_has_one_number_and_invalid_text_keeps_its_error() {
        let table = ContextTable::new();
        for text in texts() {
            let number = table.path_from_text(&text);
            assert_eq!(table.path_from_text(&text), number);
            assert_eq!(table.path_text(number), text);
            let direct = StorePath::new(&text);
            if let Ok(path) = &direct {
                assert_eq!(table.path(path), number);
            }
            assert_eq!(table.store_path(number), direct);
        }
        let expected = (texts().len(), texts().iter().map(Vec::len).sum());
        assert_eq!(table.paths.usage(), expected);
    }

    #[test]
    fn a_heap_adds_its_elements_to_the_table_when_it_goes() {
        let table = Rc::new(ContextTable::new());
        let mut first = ContextTableHandle::new(table.clone());
        let mut second = ContextTableHandle::new(table);
        first.count_created(3);
        second.count_created(4);
        assert_eq!(first.stats().items, 3);
        drop(second);
        assert_eq!(first.stats().items, 7);
    }

    #[test]
    fn buckets_cover_every_number_without_gaps() {
        assert_eq!(locate(0), (0, 0, 64));
        assert_eq!(locate(63), (0, 63, 64));
        assert_eq!(locate(64), (1, 0, 128));
        assert_eq!(locate(191), (1, 127, 128));
        assert_eq!(locate(192), (2, 0, 256));
        assert_eq!(locate(u32::MAX).0, BUCKETS - 1);
        let list = AppendOnly::new();
        for value in 0..5000u32 {
            assert_eq!(list.get(value), None);
            assert_eq!(list.push(value), value);
        }
        for value in 0..5000 {
            assert_eq!(list.get(value), Some(&value));
        }
        assert_eq!(list.get(5000), None);
    }

    /// Workers that meet the same paths in different orders must agree on the
    /// numbers, and no order of meeting may show in a context.
    #[cfg(brix_parallel)]
    #[test]
    fn workers_interning_in_different_orders_agree() {
        for seed in 0..8 {
            let table = ContextTable::new();
            let texts = texts();
            let start = std::sync::Barrier::new(8);
            let numbers: Vec<Vec<PathId>> = std::thread::scope(|scope| {
                let workers: Vec<_> = (0..8)
                    .map(|worker| {
                        let (table, texts, start) = (&table, &texts, &start);
                        scope.spawn(move || {
                            let mut rng = Pcg64::seed_from_u64(seed * 8 + worker);
                            let mut order: Vec<usize> = (0..texts.len()).collect();
                            order.shuffle(&mut rng);
                            start.wait();
                            for index in order {
                                let number = table.path_from_text(&texts[index]);
                                assert_eq!(table.path_text(number), texts[index]);
                            }
                            assert_follows_text_order(table, &mut rng, texts);
                            texts
                                .iter()
                                .map(|text| table.path_from_text(text))
                                .collect()
                        })
                    })
                    .collect();
                workers.into_iter().map(|w| w.join().unwrap()).collect()
            });
            assert!(numbers.iter().all(|worker| *worker == numbers[0]));
            assert_eq!(table.paths.usage().0, texts.len());
        }
    }
}
