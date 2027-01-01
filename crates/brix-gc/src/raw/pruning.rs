//! Weak slots: collections that keep only the edges somebody asks for.
//!
//! Some objects are shared by owners that each use a few of their fields. An
//! evaluator's environment frame is one: every closure created in it points at
//! the whole frame, and most read one or two of its variables. Tracing every
//! field keeps alive what no owner can reach.
//!
//! [`RawHeap::collect_pruned`] lets the integration treat the fields of chosen
//! kinds as weak for one collection. The kinds' own trace callbacks then
//! leave those fields alone, and the callbacks of their owners relocate the
//! fields they need, reading them from the surviving copy. When marking has
//! finished, a relink pass visits every survivor of those kinds and either
//! updates a field or replaces it.
//!
//! # Minor collections
//!
//! A minor collection weakens only the objects it promotes. Those that were old
//! before keep every field: it does not see their owners, as it traces no old
//! object that has not changed. Everyone who can reach a promoted object is
//! seen, because an edge to it starts in another young object or in a remembered
//! one. That leaves two duties to the callbacks:
//!
//! - An owner's walk from object to object stops at the first whose fields are
//!   not weak ([`Tracer::weakens`]). Nothing it wants further up needs asking
//!   for: an old object's fields are strong, and if they changed, it is
//!   remembered and traced in full.
//! - A pruned kind's own callback traces a remembered object in full
//!   ([`Tracer::is_remembered`]). If such an object has gained an edge to a
//!   young one of a pruned kind, owners that were not seen can go through it, so
//!   it has to ask for whatever they might read there.
//!
//! The relink pass then finds the promoted objects through the index of the
//! nursery, which the collection has anyway, and looks at no old page.
//!
//! The pass runs before compaction is planned, because pointer repair requires
//! every traced edge to name a marked object. Like the rest of a collection
//! after roots have changed, it neither allocates nor fails.

use super::*;
use std::any::Any;

/// The integration's own data. Collector threads share it while tracing.
pub type Context = dyn Any + Send + Sync;

/// What the integration supplies to one pruned collection.
pub struct Pruning<'a> {
    /// Whether minor collections prune what they promote. Otherwise only
    /// collections of the old generation prune.
    pub minors: bool,
    /// The kinds whose fields are weak. A survivor of any other kind is never
    /// relinked.
    pub kinds: &'a [usize],
    /// Handed to trace callbacks by [`Tracer::pruning`] while marking, and to
    /// `relink` by [`Relink::context`]. Borrowed for one collection only.
    pub context: &'a Context,
    /// Rewrites every managed field of one survivor through [`Relink::lookup`].
    /// The contract is that of a descriptor's `trace`: it may access only its
    /// own payload, and must not unwind, allocate in this heap, or reenter it.
    pub relink: unsafe fn(Pointer, usize, &mut Relink<'_>),
}

/// Work done on behalf of weak slots while marking.
#[derive(Clone, Copy, Default)]
pub(super) struct Counts {
    pub steps: usize,
    pub requests: usize,
}

/// The completed marking, before any survivor has been compacted.
pub struct Relink<'a> {
    pub(super) old: &'a OldHeap,
    pub(super) forwarded: &'a Forwarding,
    pub(super) ranges: &'a [ChunkRange],
    pub(super) range_index: &'a RangeIndex,
    pub(super) pruning: &'a Pruning<'a>,
    pub(super) major: bool,
    pub(super) cleared: usize,
}

impl<'a> Relink<'a> {
    pub fn context(&self) -> &'a Context {
        self.pruning.context
    }

    /// Where a field's target is now, or `None` if nothing kept it alive.
    /// External pointers are returned unchanged.
    ///
    /// [`Relocation::lookup`] answers the same question, but asks the nursery
    /// first and then the old generation twice. Most slots name old objects,
    /// so this looks at the old page once and at the nursery only if there is
    /// none.
    ///
    /// A minor collection needs the nursery only: old objects all stay.
    #[inline]
    pub fn lookup(&self, pointer: Pointer) -> Option<Pointer> {
        if self.major {
            if let Some(marked) = self.old.is_marked(pointer) {
                return marked.then_some(pointer);
            }
        }
        let Some(object) = find(self.ranges, self.range_index, pointer) else {
            return Some(pointer);
        };
        self.forwarded.get(&object).map(|target| {
            // SAFETY: offset is inside this object's same-sized destination.
            unsafe { Pointer::new_unchecked(target.as_ptr().add(object.offset)) }
        })
    }

    /// Report fields replaced because their targets died, for [`Stats`].
    #[inline]
    pub fn count_cleared(&mut self, fields: usize) {
        self.cleared += fields;
    }

    pub(super) fn page(&mut self, page: usize, descriptors: &'static [Descriptor]) {
        if !self.pruning.kinds.contains(&self.old.page_kind(page)) {
            return;
        }
        for slot in 0..self.old.slots(page) {
            if let Some((pointer, bytes, _)) = self.old.marked_object(page, slot, descriptors) {
                // SAFETY: an initialized survivor, visited once by the only
                // worker that was given its page. Lookups read metadata only.
                unsafe { (self.pruning.relink)(pointer, bytes, self) };
            }
        }
    }

    /// Relink what a minor collection promoted from one nursery chunk.
    pub(super) fn range(&mut self, range: &ChunkRange) {
        if !self.pruning.kinds.contains(&range.kind) {
            return;
        }
        range.objects(|local, source, bytes| {
            let object = range.located(local, source, bytes);
            if let Some(target) = self.forwarded.get(&object) {
                // SAFETY: as in `page`. Each nursery object was copied once, and
                // one worker is given its chunk.
                unsafe { (self.pruning.relink)(target, bytes, self) };
            }
        });
    }
}
