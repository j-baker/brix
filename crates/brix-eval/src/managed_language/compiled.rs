//! Compiled expressions: how they are stored and how a node's is found.
//!
//! Each node that runs becomes a Rust closure (see `crate::closure` for the
//! technique). Forcing a thunk and calling a function start from a node number,
//! so the way from there to the closure is taken millions of times. It is:
//!
//! 1. the root, which holds the address and the length of the page table,
//! 2. the page's entry there, which holds the same for the page's slots,
//! 3. the node's slot, which holds the address of the closure,
//! 4. the closure: the address of its machine code, then what it captured.
//!
//! Everything lies in one [`CodeArena`] below 32 GiB, where an address fits in
//! four bytes ([`Compressed`]). So an address and a length are one atomic word,
//! and a slot is four bytes, which matters because every node of a page has one
//! and most nodes never run. A closure starts with the address of its code
//! instead of being named by a fat pointer: that would not fit in a slot, and
//! the code's address would have to be read from a vtable somewhere else.
//!
//! Entries are only ever added, by the thread that holds the evaluator's
//! metadata gate. Readers take no lock.
#![allow(unsafe_code)]

use std::alloc::Layout;
use std::marker::PhantomData;
use std::mem::{align_of, size_of};
use std::num::NonZeroU32;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use brix_gc::compressed::{Compressed, ALIGNMENT};
use brix_gc::range::{BlockBudget, Region, Run, BLOCK};

use super::{EnvRoot, Language, LinkedCode, Machine, Roots, ValueRoot};
use crate::code::{Lambda, NODE_PAGE_BITS};
use crate::runtime::ThreadSafe;
use crate::value::GlobalNode;
use crate::Result;

/// Slots are allocated for this many nodes at a time, when the first of them is
/// compiled. Large files are seldom used whole.
const PAGE_BITS: u32 = 8;
pub(super) const PAGE: usize = 1 << PAGE_BITS;
// So that no page holds nodes of two files.
const _: () = assert!(PAGE_BITS <= NODE_PAGE_BITS);

/// The machine code of a closure. Its first argument is the closure itself.
///
/// # Safety
/// To be called only with the [`Eval`] that it was read from.
type Body<'a> = for<'r, 'h, 'e> unsafe fn(
    Eval<'a>,
    &Language<'a>,
    &mut Machine<'h>,
    &Roots<'r, 'h>,
    EnvRoot<'e, 'h>,
) -> Result<ValueRoot<'r, 'h>>;

#[repr(C)]
struct Compiled<'a, C> {
    body: Body<'a>,
    captured: C,
}

/// A compiled expression: evaluates it in an environment.
///
/// It points into the arena of the [`Language`] that compiled it and must not
/// outlive it. Only `managed_language` can name this type, and there only
/// other closures of the same arena store one.
pub(super) struct Eval<'a>(NonNull<Body<'a>>);

impl Copy for Eval<'_> {}
impl Clone for Eval<'_> {
    fn clone(&self) -> Self {
        *self
    }
}
impl PartialEq for Eval<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl std::fmt::Debug for Eval<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Eval({:?})", self.0)
    }
}

// SAFETY: a shared reference to a closure, in effect, and `CodeArena::closure`
// takes only closures that threads may share.
#[cfg(brix_parallel)]
unsafe impl Send for Eval<'_> {}
// SAFETY: as above.
#[cfg(brix_parallel)]
unsafe impl Sync for Eval<'_> {}

impl<'a> Eval<'a> {
    #[inline(always)]
    pub fn run<'r, 'h>(
        self,
        language: &Language<'a>,
        machine: &mut Machine<'h>,
        roots: &Roots<'r, 'h>,
        env: EnvRoot<'_, 'h>,
    ) -> Result<ValueRoot<'r, 'h>> {
        // SAFETY: every closure starts with its body, is never changed, and is
        // called with itself.
        unsafe { (*self.0.as_ptr())(self, language, machine, roots, env) }
    }

    /// # Safety
    /// The closure must have been made with captured data of type `C`.
    #[inline(always)]
    unsafe fn captured<'s, C>(self) -> &'s C {
        // SAFETY: the caller's promise; the arena outlives every use.
        unsafe { &(*self.0.cast::<Compiled<'a, C>>().as_ptr()).captured }
    }

    /// What calls of this function need.
    ///
    /// # Safety
    /// The closure must be that of a lambda expression.
    #[inline(always)]
    pub unsafe fn lambda<'s>(self) -> &'s CompiledLambda<'a> {
        // SAFETY: `CodeArena::lambda` makes these.
        unsafe { self.captured() }
    }
}

/// A lambda expression. One closure serves for both of its uses: evaluating the
/// expression, which makes a function, and calling that function.
pub(super) struct CompiledLambda<'a> {
    pub code: &'a LinkedCode<'a>,
    pub definition: &'a Lambda<'a>,
    node: GlobalNode,
    /// The function's body, compiled when the first call has matched its
    /// argument.
    pub body: Slot<'a>,
}

/// Room for one [`Eval`], in four bytes.
#[derive(Default)]
#[repr(transparent)]
pub(super) struct Slot<'a>(AtomicU32, PhantomData<Eval<'a>>);

// SAFETY: like an atomic `Option<Eval>`.
#[cfg(brix_parallel)]
unsafe impl Send for Slot<'_> {}
// SAFETY: as above.
#[cfg(brix_parallel)]
unsafe impl Sync for Slot<'_> {}

impl<'a> Slot<'a> {
    #[inline(always)]
    pub fn get(&self) -> Option<Eval<'a>> {
        // Acquire: what it points to was written before.
        let bits = NonZeroU32::new(self.0.load(Ordering::Acquire))?;
        Some(Eval(Compressed::from_bits(bits).get()))
    }

    pub fn set(&self, eval: Eval<'a>) {
        self.0
            .store(Compressed::new(eval.0).bits().get(), Ordering::Release);
    }
}

/// A slice in the arena that can be replaced while others read it, as one word:
/// its compressed address below its length. Zero is the empty slice.
#[repr(transparent)]
struct ArenaSlice<T>(AtomicU64, PhantomData<T>);

impl<T> Default for ArenaSlice<T> {
    fn default() -> Self {
        Self(AtomicU64::new(0), PhantomData)
    }
}

impl<T> ArenaSlice<T> {
    #[inline(always)]
    fn get(&self) -> &[T] {
        let word = self.0.load(Ordering::Acquire);
        match NonZeroU32::new(word as u32) {
            // SAFETY: `set` stored a slice of the arena. The arena keeps it for
            // as long as the table that this belongs to.
            Some(bits) => unsafe {
                let first = Compressed::<T>::from_bits(bits).get();
                std::slice::from_raw_parts(first.as_ptr(), (word >> u32::BITS) as usize)
            },
            None => &[],
        }
    }

    /// # Safety
    /// The slice must be from the arena that belongs to this table.
    unsafe fn set(&self, slice: &[T]) {
        let first = Compressed::new(NonNull::from(slice).cast::<T>());
        let len = u32::try_from(slice.len()).expect("no more entries than nodes");
        let word = u64::from(len) << u32::BITS | u64::from(first.bits().get());
        self.0.store(word, Ordering::Release);
    }

    fn copy(&self) -> Self {
        Self(AtomicU64::new(self.0.load(Ordering::Acquire)), PhantomData)
    }
}

/// The closures of all nodes, by node number.
#[derive(Default)]
pub(super) struct CodeTable<'a> {
    arena: CodeArena,
    pages: ArenaSlice<ArenaSlice<Slot<'a>>>,
}

impl<'a> CodeTable<'a> {
    /// The closure of a node that has been compiled.
    #[inline(always)]
    pub fn get(&self, node: GlobalNode) -> Option<Eval<'a>> {
        let page = self.pages.get().get(node.0 as usize >> PAGE_BITS)?;
        page.get().get(node.0 as usize % PAGE)?.get()
    }

    /// The slot of a node of `code`. It stays where it is.
    ///
    /// The caller holds the metadata gate.
    pub fn slot(&self, code: &LinkedCode<'a>, node: GlobalNode) -> &Slot<'a> {
        let index = node.0 as usize >> PAGE_BITS;
        let mut pages = self.pages.get();
        if index >= pages.len() {
            let old = pages;
            pages = self.arena.slice((index + 1).next_power_of_two(), |index| {
                old.get(index)
                    .map_or_else(ArenaSlice::default, ArenaSlice::copy)
            });
            // SAFETY: made in this arena.
            unsafe { self.pages.set(pages) };
        }
        let page = &pages[index];
        if page.get().is_empty() {
            // A file's last page is partly unused: nothing is allocated there.
            let first = (index << PAGE_BITS) - code.node_base as usize;
            let len = PAGE.min(code.nodes.len() - first);
            // SAFETY: made in this arena.
            unsafe { page.set(self.arena.slice(len, |_| Slot::default())) };
        }
        &page.get()[node.0 as usize % PAGE]
    }

    /// Stores a closure. It is never dropped.
    pub fn closure<F>(&self, function: F) -> Eval<'a>
    where
        F: for<'r, 'h, 'e> Fn(
                &Language<'a>,
                &mut Machine<'h>,
                &Roots<'r, 'h>,
                EnvRoot<'e, 'h>,
            ) -> Result<ValueRoot<'r, 'h>>
            + ThreadSafe
            + 'a,
    {
        /// # Safety
        /// `this` must have been made with captured data of type `F`.
        unsafe fn body<'a, 'r, 'h, F>(
            this: Eval<'a>,
            language: &Language<'a>,
            machine: &mut Machine<'h>,
            roots: &Roots<'r, 'h>,
            env: EnvRoot<'_, 'h>,
        ) -> Result<ValueRoot<'r, 'h>>
        where
            F: for<'s, 'i, 'e> Fn(
                &Language<'a>,
                &mut Machine<'i>,
                &Roots<'s, 'i>,
                EnvRoot<'e, 'i>,
            ) -> Result<ValueRoot<'s, 'i>>,
        {
            // SAFETY: the caller's promise.
            let function = unsafe { this.captured::<F>() };
            function(language, machine, roots, env)
        }
        self.arena.compiled(body::<F>, function)
    }

    /// Stores the closure of the lambda expression at `node`.
    pub fn lambda(
        &self,
        code: &'a LinkedCode<'a>,
        definition: &'a Lambda<'a>,
        node: GlobalNode,
    ) -> Eval<'a> {
        /// # Safety
        /// `this` must be the closure of a lambda expression.
        unsafe fn body<'a, 'r, 'h>(
            this: Eval<'a>,
            _: &Language<'a>,
            machine: &mut Machine<'h>,
            roots: &Roots<'r, 'h>,
            env: EnvRoot<'_, 'h>,
        ) -> Result<ValueRoot<'r, 'h>> {
            // SAFETY: the caller's promise.
            let lambda = unsafe { this.lambda() };
            Ok(machine.heap.lambda(roots, env, lambda.node))
        }
        self.arena.compiled(
            body,
            CompiledLambda {
                code,
                definition,
                node,
                body: Slot::default(),
            },
        )
    }

    #[cfg(test)]
    pub fn page_table_len(&self) -> usize {
        self.pages.get().len()
    }

    /// Bytes handed out for closures, slots and the page table.
    pub fn used_bytes(&self) -> usize {
        self.arena.space().used
    }

    /// How many slots there are, and how many of them hold a closure.
    pub fn slots(&self) -> (usize, usize) {
        let pages = self.pages.get().iter().map(ArenaSlice::get);
        pages.fold((0, 0), |(slots, filled), page| {
            let new = page.iter().filter(|slot| slot.get().is_some()).count();
            (slots + page.len(), filled + new)
        })
    }
}

/// Memory below 32 GiB that is freed as a whole. What it holds is not dropped.
#[derive(Default)]
struct CodeArena(Mutex<Space>);

struct Space {
    /// The unused end of the last run.
    next: NonNull<u8>,
    left: usize,
    used: usize,
    runs: Vec<Run>,
    budget: Arc<BlockBudget>,
}

// SAFETY: the pointer leads into memory that `runs` owns.
unsafe impl Send for Space {}

impl Default for Space {
    fn default() -> Self {
        Self {
            next: NonNull::dangling(),
            left: 0,
            used: 0,
            runs: Vec::new(),
            // Collections do not free this memory, so it does not count
            // towards the limit of the heap.
            budget: BlockBudget::new(None),
        }
    }
}

/// The most memory taken at a time, except for a single larger object.
const LARGEST_RUN: usize = 64 * BLOCK;

impl CodeArena {
    fn space(&self) -> std::sync::MutexGuard<'_, Space> {
        // Nothing but the allocation failure below panics under the lock.
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Room for a `T`, on a multiple of 8.
    fn reserve<T>(&self, count: usize) -> NonNull<T> {
        const { assert!(align_of::<T>() <= ALIGNMENT && size_of::<T>() != 0) };
        let bytes = Layout::array::<T>(count)
            .expect("compiled code fits in memory")
            .size()
            .next_multiple_of(ALIGNMENT);
        let mut space = self.space();
        if bytes > space.left {
            // In proportion, so that small evaluations stay small.
            let size = (space.used / 2)
                .clamp(BLOCK, LARGEST_RUN)
                .max(bytes)
                .next_multiple_of(BLOCK);
            let layout = Layout::from_size_align(size, ALIGNMENT).expect("fits in memory");
            let run = Run::allocate(&space.budget, Region::Other, layout)
                .unwrap_or_else(|error| panic!("no memory for compiled code: {error}"));
            space.next = run.pointer();
            space.left = size;
            space.runs.push(run);
        }
        let pointer = space.next;
        // SAFETY: the run has this many bytes left.
        space.next = unsafe { pointer.add(bytes) };
        space.left -= bytes;
        space.used += bytes;
        pointer.cast()
    }

    /// A slice that lives as long as the arena.
    fn slice<T>(&self, len: usize, mut value: impl FnMut(usize) -> T) -> &[T] {
        let first = self.reserve::<T>(len);
        // SAFETY: the memory is big enough and nobody else's.
        unsafe {
            for index in 0..len {
                first.add(index).write(value(index));
            }
            std::slice::from_raw_parts(first.as_ptr(), len)
        }
    }

    fn compiled<'a, C: ThreadSafe>(&self, body: Body<'a>, captured: C) -> Eval<'a> {
        let pointer = self.reserve::<Compiled<'a, C>>(1);
        // SAFETY: the memory is big enough and nobody else's.
        unsafe { pointer.write(Compiled { body, captured }) };
        Eval(pointer.cast())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_and_table_entries_are_one_word_or_less() {
        assert_eq!(size_of::<Slot<'_>>(), 4);
        assert_eq!(size_of::<ArenaSlice<Slot<'_>>>(), 8);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(size_of::<Compiled<'_, CompiledLambda<'_>>>(), 32);
    }

    #[test]
    fn the_arena_keeps_objects_apart_and_on_multiples_of_eight() {
        let arena = CodeArena::default();
        // Sizes that do not fill a run evenly, and one larger than any run.
        let sizes = [1, 7, 8, 9, 1000, BLOCK - 1, BLOCK + 1, LARGEST_RUN + 1, 3];
        let slices: Vec<(u8, &[u8])> = (0u8..)
            .zip(sizes.into_iter().cycle().take(5 * sizes.len()))
            .map(|(fill, len)| (fill, arena.slice(len, |_| fill)))
            .collect();
        for (fill, slice) in &slices {
            assert!(slice.iter().all(|byte| byte == fill));
            assert!(Compressed::try_new(NonNull::from(*slice).cast::<u8>()).is_some());
        }
        let bytes: usize = slices
            .iter()
            .map(|(_, s)| s.len().next_multiple_of(8))
            .sum();
        assert_eq!(arena.space().used, bytes);
    }

    #[test]
    fn a_replaced_slice_leaves_the_old_one_readable() {
        let arena = CodeArena::default();
        let published = ArenaSlice::<u64>::default();
        assert!(published.get().is_empty());
        let old = arena.slice(3, |index| index as u64);
        // SAFETY: both slices are from the arena, which outlives `published`'s
        // last use.
        unsafe { published.set(old) };
        let seen = published.get();
        unsafe { published.set(arena.slice(5, |index| 10 + index as u64)) };
        assert_eq!(seen, [0, 1, 2]);
        assert_eq!(published.get(), [10, 11, 12, 13, 14]);
        assert_eq!(published.copy().get(), published.get());
    }
}
