//! The ownership/publication word of a parallel thunk.
//!
//! The word is the first four bytes of a cell. Its low bits belong to the
//! cell's value (the tag, and a boolean's byte), so that a cell needs no
//! separate state word; the rest is the publication state. Both change in one
//! atomic operation, and every operation on a running cell keeps the bits it
//! does not mean to change: a waiter may be setting the awaited bit at any
//! moment, and losing it would leave that waiter asleep.
//!
//! This word does not own the payload. Its caller may read a suspended payload
//! only after successfully claiming it, and a completed payload only after an
//! acquire read observes Ready. While a worker owns a cell, it must keep the
//! original suspension rooted until it either publishes a result or restores
//! the suspension on unwind. GC may relocate a cell only with all mutators
//! stopped; no reference to this word may survive a parking boundary.

use std::sync::atomic::{AtomicU32, Ordering};

use super::WorkerId;

/// The value's share of the word. This module only carries these bits along;
/// `heap_layout` chooses their meaning. Whole bytes, so that the state is in
/// bytes which the value does not use and a published cell is a valid value.
const VALUE_BITS: u32 = 16;
const VALUE_MASK: u32 = (1 << VALUE_BITS) - 1;

// The states, in the bits above the value's. Ready is all ones, so that a
// read recognizes a published cell with one comparison whatever its value is.
const STATE_MASK: u32 = !VALUE_MASK;
const EMPTY: u32 = 0;
const READY: u32 = STATE_MASK;
const AWAITED: u32 = 1 << 31;
const OWNER_MASK: u32 = STATE_MASK & !AWAITED;
const INSPECTING: u32 = OWNER_MASK;
pub(crate) const MAX_WORKERS: u32 = (OWNER_MASK >> VALUE_BITS) - 1;

const fn word(state: u32, value_bits: u32) -> u32 {
    assert!(
        value_bits <= VALUE_MASK,
        "value bits overlap the publication state"
    );
    state | value_bits
}

/// The state bits of a cell `worker` is evaluating, not counting AWAITED.
fn owned_by(worker: WorkerId) -> u32 {
    worker.get() << VALUE_BITS
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Suspended,
    Running(WorkerId),
    Ready,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Claim {
    Acquired,
    Running(WorkerId),
    Ready,
}

/// Four bytes; wait records live outside the heap and exist only on contention.
#[repr(transparent)]
pub(crate) struct Publication(AtomicU32);

impl Publication {
    pub const fn suspended(value_bits: u32) -> Self {
        Self(AtomicU32::new(word(EMPTY, value_bits)))
    }

    pub const fn ready(value_bits: u32) -> Self {
        Self(AtomicU32::new(word(READY, value_bits)))
    }

    fn decode(word: u32) -> State {
        match word & STATE_MASK {
            EMPTY => State::Suspended,
            READY => State::Ready,
            INSPECTING => unreachable!("inspection is retried before decoding"),
            state => State::Running(WorkerId::from_index(
                ((state & OWNER_MASK) >> VALUE_BITS) as usize - 1,
            )),
        }
    }

    /// The common case of every read: the value bits of a published cell.
    #[inline(always)]
    pub fn published(&self) -> Option<u32> {
        let word = self.0.load(Ordering::Acquire);
        if word >= READY {
            Some(word & VALUE_MASK)
        } else {
            None
        }
    }

    #[inline]
    pub fn state(&self) -> State {
        loop {
            let word = self.0.load(Ordering::Acquire);
            if word & STATE_MASK != INSPECTING {
                return Self::decode(word);
            }
            std::hint::spin_loop();
        }
    }

    /// Claim a suspension, or observe its owner/completion. Acquiring the word
    /// also observes a suspension restored by a previous owner after an unwind.
    /// The suspension's value bits stay in place while its owner runs.
    #[inline]
    pub fn claim(&self, worker: WorkerId) -> Claim {
        let mut current = self.0.load(Ordering::Acquire);
        loop {
            match current & STATE_MASK {
                EMPTY => match self.0.compare_exchange_weak(
                    current,
                    current | owned_by(worker),
                    Ordering::Acquire,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return Claim::Acquired,
                    Err(actual) => current = actual,
                },
                INSPECTING => {
                    std::hint::spin_loop();
                    current = self.0.load(Ordering::Acquire);
                }
                _ => {
                    return match Self::decode(current) {
                        State::Running(owner) => Claim::Running(owner),
                        State::Ready => Claim::Ready,
                        State::Suspended => unreachable!("suspensions are claimed above"),
                    }
                }
            }
        }
    }

    /// The value bits of the original suspension, for its owner only.
    #[inline]
    pub fn owned(&self, owner: WorkerId) -> u32 {
        // The owner's own claim already acquired the suspension, and nobody
        // else changes these bits before the owner releases the cell.
        let word = self.0.load(Ordering::Relaxed);
        assert_eq!(
            word & OWNER_MASK,
            owned_by(owner),
            "only the owner may read a running thunk"
        );
        word & VALUE_MASK
    }

    /// Inspect an unclaimed suspension without racing its evaluator. The
    /// callback receives the value bits and must only copy the payload: never
    /// block, allocate, or reenter. Completed/running cells are returned to
    /// the caller for classification; the error is never `Suspended`.
    pub fn inspect<T>(&self, read: impl FnOnce(u32) -> T) -> Result<T, State> {
        struct Restore<'a>(&'a AtomicU32, u32);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                // A plain store loses nothing: claims wait for an inspection
                // to end, and only a running cell can be marked awaited.
                self.0.store(self.1, Ordering::Release);
            }
        }
        let mut current = self.0.load(Ordering::Acquire);
        loop {
            match current & STATE_MASK {
                EMPTY => match self.0.compare_exchange_weak(
                    current,
                    current | INSPECTING,
                    Ordering::Acquire,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        let _restore = Restore(&self.0, current);
                        return Ok(read(current & VALUE_MASK));
                    }
                    Err(actual) => current = actual,
                },
                INSPECTING => {
                    std::hint::spin_loop();
                    current = self.0.load(Ordering::Acquire);
                }
                _ => return Err(Self::decode(current)),
            }
        }
    }

    /// Called under the wait registry's lock, while the mutator still protects
    /// the cell against relocation. Completion must notify that same registry
    /// when this bit was set. A changed owner/completed cell means retry.
    pub fn mark_awaited(&self, owner: WorkerId) -> bool {
        let mut current = self.0.load(Ordering::Acquire);
        loop {
            // Neither a suspended, an inspected nor a ready cell has owner
            // bits equal to a worker's.
            if current & OWNER_MASK != owned_by(owner) {
                return false;
            }
            if current & AWAITED != 0 {
                return true;
            }
            match self.0.compare_exchange_weak(
                current,
                current | AWAITED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// Publish an initialized result (including a memoized failure), whose
    /// value bits replace the suspension's. The return value says whether to
    /// notify the wait registry. No registry access is needed for an
    /// uncontended evaluation.
    #[inline]
    pub fn finish(&self, owner: WorkerId, value_bits: u32) -> bool {
        self.release(owner, word(READY, value_bits))
    }

    /// Publish the restored original suspension after an unwind. Restoration
    /// and root/write-barrier handling precede this operation.
    pub fn abandon(&self, owner: WorkerId, value_bits: u32) -> bool {
        self.release(owner, word(EMPTY, value_bits))
    }

    #[inline]
    fn release(&self, owner: WorkerId, next: u32) -> bool {
        // Only the owner changes the payload/state, except for the waited bit.
        // Check ownership before changing the word even in release builds.
        let mut current = self.0.load(Ordering::Relaxed);
        loop {
            assert_eq!(
                current & OWNER_MASK,
                owned_by(owner),
                "only the owner may publish a thunk"
            );
            match self
                .0
                .compare_exchange_weak(current, next, Ordering::Release, Ordering::Relaxed)
            {
                Ok(previous) => return previous & AWAITED != 0,
                Err(actual) => current = actual,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Barrier;

    #[test]
    fn ownership_publication_and_retry() {
        let a = WorkerId::from_index(0);
        let b = WorkerId::from_index(1);
        let cell = Publication::suspended(3);
        assert_eq!(std::mem::size_of::<Publication>(), 4);
        assert_eq!(cell.published(), None);
        assert_eq!(cell.claim(a), Claim::Acquired);
        assert_eq!(cell.owned(a), 3);
        assert_eq!(cell.claim(b), Claim::Running(a));
        assert!(!cell.mark_awaited(b));
        assert!(cell.mark_awaited(a));
        // Marking twice, and reading while awaited, change nothing.
        assert!(cell.mark_awaited(a));
        assert_eq!(cell.state(), State::Running(a));
        assert_eq!(cell.owned(a), 3);
        assert!(cell.abandon(a, 4));
        assert_eq!(cell.inspect(|bits| bits), Ok(4));
        assert_eq!(cell.state(), State::Suspended);
        assert_eq!(cell.claim(b), Claim::Acquired);
        assert_eq!(cell.inspect(|bits| bits), Err(State::Running(b)));
        assert!(!cell.finish(b, VALUE_MASK));
        assert_eq!(cell.published(), Some(VALUE_MASK));
        assert_eq!(cell.claim(a), Claim::Ready);
        assert_eq!(cell.inspect(|bits| bits), Err(State::Ready));
        assert!(!cell.mark_awaited(b));
    }

    #[test]
    fn every_value_and_the_last_worker_fit_beside_each_other() {
        let last = WorkerId::from_index(MAX_WORKERS as usize - 1);
        for bits in 0..=VALUE_MASK {
            let cell = Publication::suspended(bits);
            assert_eq!(cell.published(), None);
            assert_eq!(cell.inspect(|bits| bits), Ok(bits));
            assert_eq!(cell.claim(last), Claim::Acquired);
            assert_eq!(cell.published(), None);
            assert!(cell.mark_awaited(last));
            assert_eq!(cell.published(), None);
            assert_eq!(cell.state(), State::Running(last));
            assert_eq!(cell.owned(last), bits);
            assert!(cell.finish(last, VALUE_MASK - bits));
            assert_eq!(cell.published(), Some(VALUE_MASK - bits));
            assert_eq!(Publication::ready(bits).published(), Some(bits));
        }
    }

    #[test]
    #[should_panic(expected = "only the owner may publish a thunk")]
    fn another_worker_cannot_publish() {
        let cell = Publication::suspended(1);
        assert_eq!(cell.claim(WorkerId::from_index(0)), Claim::Acquired);
        cell.finish(WorkerId::from_index(1), 2);
    }

    #[test]
    #[should_panic(expected = "value bits overlap the publication state")]
    fn value_bits_cannot_reach_the_state() {
        Publication::ready(VALUE_MASK + 1);
    }

    /// The owner releases each cell while two waiters mark it and a reader
    /// inspects it. The owner must learn of a waiter exactly when one of them
    /// was told that it is registered, and no read may see the old value bits
    /// with the new state.
    #[test]
    fn release_racing_waiters_and_readers_loses_no_bit() {
        const ROUNDS: usize = 4000;
        let owner = WorkerId::from_index(6);
        let before = |round: usize| round as u32 & VALUE_MASK;
        let after = |round: usize| !(round as u32) & VALUE_MASK;
        let abandoned = |round: usize| round % 2 == 0;
        let cells: Vec<_> = (0..ROUNDS)
            .map(|round| {
                let cell = Publication::suspended(before(round));
                assert_eq!(cell.claim(owner), Claim::Acquired);
                cell
            })
            .collect();
        let marked: Vec<_> = (0..ROUNDS).map(|_| AtomicBool::new(false)).collect();
        let start = Barrier::new(4);
        // Checked only after the threads have joined: a panic in between would
        // leave the others at the barrier.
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
                        match cell.inspect(|bits| bits) {
                            Ok(bits) => break (State::Suspended, Some(bits)),
                            Err(State::Ready) => break (State::Ready, cell.published()),
                            Err(_) => std::hint::spin_loop(),
                        }
                    });
                }
                read
            });
            let released: Vec<bool> = cells
                .iter()
                .enumerate()
                .map(|(round, cell)| {
                    start.wait();
                    if abandoned(round) {
                        cell.abandon(owner, after(round))
                    } else {
                        cell.finish(owner, after(round))
                    }
                })
                .collect();
            (released, reader.join().unwrap())
        });
        for (round, read) in read.into_iter().enumerate() {
            let state = if abandoned(round) {
                State::Suspended
            } else {
                State::Ready
            };
            assert_eq!(read, (state, Some(after(round))), "round {round}");
        }
        for (round, (released, marked)) in released.into_iter().zip(marked).enumerate() {
            assert_eq!(released, marked.into_inner(), "round {round}");
        }
    }
}
