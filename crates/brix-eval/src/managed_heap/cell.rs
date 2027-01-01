//! A cell: one value, or the suspension that will give it, in 8 bytes.
//!
//! [`Word`] says how the contents are laid out. This is what can be done with
//! them, and nothing else in the evaluator reads or writes a cell. Write barriers
//! and roots are up to the callers, in `managed_heap` and `parallel::heap`:
//!
//! - **Initialize** a new cell, before anything refers to it.
//! - **Load** the value. A cell that is being evaluated reads as a blackhole.
//! - **Claim** a suspension to evaluate it. The cell no longer holds it then, so
//!   the evaluating worker has to keep it alive.
//! - **Release** a claimed cell: publish its value, or give the suspension back.
//! - **Set** a cell nobody is evaluating, such as a placeholder.
//! - **Trace**: relocate the one pointer a cell can have.
//!
//! In the parallel build workers share a cell once another object refers to it.
//! Only a suspension and a running cell ever change then: a value is final.

use std::ptr::NonNull;
#[cfg(brix_parallel)]
use std::sync::atomic::{AtomicU64, Ordering};

use brix_gc::compressed::Compressed;
use brix_gc::raw::{RawHeap, Tracer};

use super::cell_word::{Boxed, Edge, NeedsBox};
pub(super) use super::cell_word::{RawClosure, RawNumber, RootedWord, Word};
use super::environments;
use super::heap_layout::{RawApp, RawEnv, RawValue, APP, CLOSURE, NUMBER};
#[cfg(brix_parallel)]
use crate::parallel::{Claim, WorkerId};
use crate::value::GlobalNode;

#[repr(transparent)]
pub(crate) struct RawCell {
    #[cfg(not(brix_parallel))]
    word: Word,
    /// A [`Word`].
    #[cfg(brix_parallel)]
    word: AtomicU64,
}

const _: () = assert!(size_of::<RawCell>() == 8 && align_of::<RawCell>() == 8);

impl RawCell {
    /// # Safety
    /// `cell` must be memory for a cell that nothing refers to yet.
    #[inline(always)]
    pub unsafe fn initialize(cell: NonNull<Self>, word: Word) {
        // SAFETY: forwarded caller contract.
        unsafe { cell.as_ptr().write(Self::new(word)) };
    }

    /// The value. A cell that is being evaluated reads as a blackhole.
    ///
    /// # Safety
    /// This must be a live cell of a heap.
    #[inline(always)]
    pub unsafe fn load(&self) -> RawValue {
        // SAFETY: just read, and the heap keeps what it refers to alive.
        unsafe { self.word().decode() }
    }

    /// Whether this is a value in weak head normal form: no suspension, no
    /// blackhole and no failure.
    #[inline(always)]
    pub fn is_whnf(&self) -> bool {
        self.word().is_whnf()
    }
}

#[cfg(not(brix_parallel))]
impl RawCell {
    #[inline(always)]
    pub const fn new(word: Word) -> Self {
        Self { word }
    }

    #[inline(always)]
    pub fn word(&self) -> Word {
        self.word
    }

    /// Replaces the contents of a cell that nobody is evaluating.
    ///
    /// # Safety
    /// `cell` must be a live cell. Roots and the write barrier are the caller's
    /// responsibility.
    #[inline(always)]
    pub unsafe fn set(cell: NonNull<Self>, word: Word) {
        // SAFETY: forwarded caller contract. No reference to a cell outlives one
        // operation on it, and a cell has no destructor.
        unsafe { cell.as_ptr().write(Self::new(word)) };
    }

    /// Takes the suspension, leaving a blackhole; `None` if there is none to take.
    /// Whoever takes it has to root it before anything can collect.
    ///
    /// # Safety
    /// `cell` must be a live cell.
    #[inline]
    pub unsafe fn claim(cell: NonNull<Self>) -> Option<Word> {
        // SAFETY: forwarded caller contract.
        unsafe {
            let word = cell.as_ref().word();
            if !word.is_suspended() {
                return None;
            }
            Self::set(cell, Word::BLACKHOLE);
            Some(word)
        }
    }
}

#[cfg(brix_parallel)]
impl RawCell {
    #[inline(always)]
    pub const fn new(word: Word) -> Self {
        Self {
            word: AtomicU64::new(word.bits()),
        }
    }

    /// Acquire, so that the objects a published value refers to are complete.
    #[inline(always)]
    pub fn word(&self) -> Word {
        Word::from_bits(self.word.load(Ordering::Acquire))
    }

    /// Replaces the contents of a cell that nobody is evaluating.
    ///
    /// # Safety
    /// `cell` must be a live cell that no other worker is able to see: a
    /// constructor's placeholder has not escaped, and nothing else is ever
    /// overwritten. Or all workers are stopped for a collection. Roots and the
    /// write barrier are the caller's responsibility.
    #[inline(always)]
    pub unsafe fn set(cell: NonNull<Self>, word: Word) {
        // SAFETY: forwarded caller contract.
        let cell = unsafe { cell.as_ref() };
        debug_assert!(cell.owner().is_none(), "a running cell is released");
        cell.word.store(word.bits(), Ordering::Release);
    }

    /// Whether this is a suspension that no worker has claimed, at this instant.
    #[inline]
    pub fn is_suspended(&self) -> bool {
        self.word().is_suspended()
    }

    /// The worker that has claimed this cell, at this instant.
    #[inline]
    pub fn owner(&self) -> Option<WorkerId> {
        self.word().owner()
    }

    /// Takes the suspension for `worker`, which the calling thread must be. It has
    /// to root what it gets before anything can collect: the cell no longer does.
    ///
    /// The exchange compares the whole word. If the suspension was claimed and
    /// given back in between, it is the same one again: its objects cannot have
    /// been replaced by others at their addresses, as this worker has not stopped
    /// for a collection.
    #[inline]
    pub fn claim(&self, worker: WorkerId) -> Claim<Word> {
        let mut current = self.word();
        while current.is_suspended() {
            match self.word.compare_exchange_weak(
                current.bits(),
                current.claimed_by(worker).bits(),
                Ordering::Acquire,
                Ordering::Acquire,
            ) {
                Ok(_) => return Claim::Acquired(current.without_flag()),
                Err(actual) => current = Word::from_bits(actual),
            }
        }
        match current.owner() {
            Some(owner) => Claim::Running(owner),
            None => Claim::Ready,
        }
    }

    /// Asks `owner` to notify the wait registry when it gives the cell up. Called
    /// under the registry's lock, which the notification takes too, while the
    /// mutator still protects the cell against relocation. `false` if that worker
    /// no longer evaluates the cell: look again.
    pub fn mark_awaited(&self, owner: WorkerId) -> bool {
        let mut current = self.word();
        while current.owner() == Some(owner) {
            if current.is_awaited() {
                return true;
            }
            match self.word.compare_exchange_weak(
                current.bits(),
                current.awaited().bits(),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = Word::from_bits(actual),
            }
        }
        false
    }

    /// Ends the evaluation that `claim` began: with the suspension, which can be
    /// claimed again, or with anything else, which is the cell's final value.
    /// Returns whether somebody waits for that. Roots and the write barrier come
    /// first, and are the caller's responsibility.
    ///
    /// # Panics
    /// If `owner` does not evaluate the cell, which is then unchanged.
    #[inline]
    pub fn release(&self, owner: WorkerId, next: Word) -> bool {
        debug_assert!(next.is_whnf() || next.has_edge(), "released as running");
        // Waiters may set their bit meanwhile. Nobody else changes the word.
        let running = Word::from_bits(self.word.load(Ordering::Relaxed));
        assert_eq!(
            running.owner(),
            Some(owner),
            "only the owner may publish a thunk"
        );
        let next = next.with_flag_of(running);
        // Release, so that whoever loads this finds its objects complete.
        let previous = self.word.swap(next.bits(), Ordering::Release);
        Word::from_bits(previous).is_awaited()
    }
}

/// The word for `value`. What does not fit gets an object of its own, which takes
/// memory but never collects.
///
/// # Safety
/// Pointers in `value` must be to live objects of this heap, and the word has to be
/// in a cell before the next collection.
#[inline(always)]
pub(super) unsafe fn word_for(heap: &mut RawHeap, value: RootedWord) -> brix_gc::Result<Word> {
    match value.for_cell() {
        Ok(word) => Ok(word),
        // SAFETY: forwarded caller contract.
        Err(needs) => unsafe { boxed(heap, needs) },
    }
}

/// `word_for`, for a thunk. Nearly all take a few shifts.
///
/// # Safety
/// As for `word_for`.
#[inline(always)]
pub(super) unsafe fn word_for_thunk(
    heap: &mut RawHeap,
    node: GlobalNode,
    env: NonNull<RawEnv>,
) -> brix_gc::Result<Word> {
    match Word::thunk(node, env) {
        Some(word) => Ok(word),
        // SAFETY: forwarded caller contract.
        None => unsafe { word_for(heap, RootedWord::new(RawValue::Thunk { node, env })) },
    }
}

#[cold]
#[inline(never)]
unsafe fn boxed(heap: &mut RawHeap, needs: NeedsBox) -> brix_gc::Result<Word> {
    /// # Safety
    /// `KIND` must be the kind of `T`, whose pointers must be to live objects.
    unsafe fn put<T, const KIND: usize>(
        heap: &mut RawHeap,
        object: Boxed<T>,
    ) -> brix_gc::Result<Word> {
        // SAFETY: fixed objects of this kind are `T`s, and this one is complete
        // before the heap is used again.
        unsafe {
            let pointer = heap.allocate_slow(KIND, size_of::<T>())?.cast::<T>();
            let word = object.word(pointer);
            pointer.write(object.contents);
            Ok(word)
        }
    }
    // SAFETY: forwarded caller contract, and the kinds are those of the types.
    unsafe {
        match needs {
            NeedsBox::Number(number) => put::<RawNumber, NUMBER>(heap, number),
            NeedsBox::Closure(closure) => put::<RawClosure, CLOSURE>(heap, closure),
        }
    }
}

/// Mutators are stopped, so nothing else changes the cell. A running one refers to
/// nothing and keeps its owner and the mark of those who wait.
pub(super) unsafe fn trace_cell(object: NonNull<u8>, _: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: an initialized cell, whose edges are to the kinds they say, and which
    // this callback has to itself.
    unsafe {
        let cell = object.cast::<RawCell>();
        let word = cell.as_ref().word();
        if let Some(edge) = word.edge() {
            RawCell::set(cell, word.moved(relocate(edge, tracer)));
        }
    }
}

/// `trace_cell`, for a value in a root.
pub(super) unsafe fn trace_rooted(root: NonNull<u8>, tracer: &mut Tracer<'_>) {
    // SAFETY: an initialized root, whose edges are to the kinds they say, and which
    // this callback has to itself.
    unsafe {
        let root = root.cast::<RootedWord>();
        let value = root.read();
        if let Some(edge) = value.edge() {
            root.write(value.moved(relocate(edge, tracer)));
        }
    }
}

/// The new place of what a word refers to.
///
/// # Safety
/// The edge is to a live object of the kind it says.
#[inline(always)]
unsafe fn relocate(edge: Edge, tracer: &mut Tracer<'_>) -> Compressed<u8> {
    // SAFETY: forwarded caller contract.
    unsafe {
        match edge {
            Edge::Number(number) => tracer
                .relocate_compressed::<RawNumber, NUMBER>(number)
                .cast(),
            Edge::App(app) => tracer.relocate_compressed::<RawApp, APP>(app).cast(),
            Edge::Closure(closure) => tracer
                .relocate_compressed::<RawClosure, CLOSURE>(closure)
                .cast(),
            Edge::Env { env, node } => {
                let moved = tracer.relocate_compressed_any(env);
                environments::trace_captured(env.get(), moved.get(), node, tracer);
                moved.cast()
            }
            Edge::Other(target) => tracer.relocate_compressed_any(target),
        }
    }
}

/// Like a thunk or function that is in its cell: the cell leaves it to this object
/// to ask for the variables that the code reads.
pub(super) unsafe fn trace_closure(object: NonNull<u8>, _: usize, tracer: &mut Tracer<'_>) {
    // SAFETY: an initialized closure, which this callback has to itself. No `..`: a
    // new field has to be traced here.
    unsafe {
        let closure = object.cast::<RawClosure>();
        let RawClosure { node, env } = closure.read();
        let moved = tracer.relocate_compressed_any(env);
        environments::trace_captured(env.get(), moved.get(), node, tracer);
        closure.write(RawClosure { node, env: moved });
    }
}

#[cfg(all(test, brix_parallel))]
#[path = "cell_tests.rs"]
mod tests;
