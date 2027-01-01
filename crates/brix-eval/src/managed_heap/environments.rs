//! Keeping only the variables live code can read.
//!
//! A thunk or function points at the environment it was made in, and through it
//! at every enclosing one. Its code reads a few of their variables; tracing all
//! of them let one unevaluated thunk hold everything that was in scope. So a
//! collection treats environment slots as weak edges (a
//! [`Pruning`](brix_gc::raw::Pruning) collection):
//!
//! - A thunk or function asks for the variables in its code's free set
//!   ([`FreeVariables`]), walking up the chain to reach them.
//! - A rooted environment belongs to running code, which may read anything, so it
//!   asks for its whole chain. So does a closure whose code has no known set.
//! - An environment keeps its parent, but asks for none of its own slots.
//!
//! When marking is done, every surviving environment is relinked: each slot gets
//! its value's new address, or [`DeadSlot`] if nobody asked for it.
//!
//! A dead slot can never be read again. Whatever reaches an environment later
//! starts from a closure alive at this collection, and runs its code or code
//! nested in it, whose needs its set includes.
//!
//! A major collection does this to every environment. A minor one does it to
//! those it promotes, so that a value held by an unread variable is not promoted
//! at all. Environments that were old already keep their slots until the next
//! major: a request that reaches one has nothing left to ask for and stops, and
//! if one was written to, it is remembered and traced in full.
//!
//! Only closures seen by a collection make requests, and a minor one sees no old
//! closure that has not changed. It need not: an edge from old to young is made
//! by writing, so everything it leads to belongs to objects that are young or
//! remembered. The exception is an old environment that is given a young parent,
//! as old closures inside it then reach that parent without having changed. Such
//! an environment asks for the whole chain above it (`trace_env`).
//!
//! # Invariants
//!
//! - A chain has one environment for each static scope, empty ones included,
//!   since a set names variables by depth.
//! - Every environment pointer is the parent of an environment, part of a thunk
//!   or function, or an `EnvKind` root. Another owner would have to ask for what
//!   it reads.
//! - While a pruned collection marks, nothing writes an environment whose slots
//!   it weakens: closures on other threads are reading it. Its parent edge keeps
//!   the old address until it is relinked, which also is how a minor collection
//!   tells young parents from old ones (`Tracer::weakens`).
//! - An old environment or cell is written only behind a write barrier.
//! - The evaluator roots the base environment for as long as it runs, as the
//!   sets leave its variables out.

use std::alloc::Layout;
use std::collections::HashSet;
use std::ptr::{addr_of_mut, NonNull};
use std::sync::{Arc, Mutex};

use brix_gc::range::{BlockBudget, Region, Run};
use brix_gc::raw::{Pruning, Relink, Tracer};

use super::cell::{RawClosure, Word};
use super::heap_layout::*;
use crate::code::free_variables::{FreeVariables, LoadedCode};
use crate::evaluator::PruneEnvironments;
use crate::value::GlobalNode;

/// The node of the thunk in [`DeadSlot`]. No code has it: files are given nodes
/// from zero up, and the last page is never handed out (the next file's start
/// would overflow). It is too large for a cell, which needs no number of its own
/// for this then: see [`DeadThunk`].
pub(crate) const DEAD_SLOT_NODE: GlobalNode = GlobalNode(u32::MAX);

/// Why evaluating [`DEAD_SLOT_NODE`] panics.
pub(crate) const DEAD_SLOT_READ: &str =
    "internal error: evaluated a variable that the garbage collector had cleared, \
     because no live code was known to read it (see managed_heap/environments.rs); \
     BRIX_GC_WHOLE_ENVIRONMENTS=1 keeps every variable";

/// The cell a cleared slot points to: a thunk that no code belongs to. It is not
/// the placeholder of slots that are yet to be filled, whose evaluation reports
/// infinite recursion, nor an error value, which Nix code could catch. Reaching
/// it means a free set is wrong, and the evaluation must not go on.
///
/// No collector manages it, so that collections leave pointers to it alone. But it
/// is in heap memory, where compressed pointers can name it, and which may be
/// written: forcing a cell claims it first.
struct DeadSlot {
    /// Holds a [`DeadThunk`].
    memory: Run,
}

#[repr(C)]
struct DeadThunk {
    cell: RawCell,
    /// Where the cell has its node and environment.
    closure: RawClosure,
    /// The empty environment of the thunk, as forcing it roots one.
    env: RawEnv,
}

impl DeadSlot {
    fn new() -> brix_gc::Result<Self> {
        // A budget of its own: a heap's limit counts what it allocates.
        let budget = BlockBudget::new(None);
        let memory = Run::allocate(&budget, Region::Cells, Layout::new::<DeadThunk>())?;
        let thunk = memory.pointer().cast::<DeadThunk>().as_ptr();
        // SAFETY: fresh memory of this layout. Only slots of the heap that owns
        // this will point to it, and the memory is freed with that heap.
        unsafe {
            let env = NonNull::new_unchecked(addr_of_mut!((*thunk).env));
            env.write(RawEnv { up: None, len: 0 });
            let closure = NonNull::new_unchecked(addr_of_mut!((*thunk).closure));
            closure.write(RawClosure {
                node: DEAD_SLOT_NODE,
                env: EnvRef::new(env),
            });
            let cell = NonNull::new_unchecked(addr_of_mut!((*thunk).cell));
            RawCell::initialize(cell, Word::boxed_thunk(closure));
        }
        Ok(Self { memory })
    }
    fn pointer(&self) -> CellPtr {
        // The cell is the first field.
        self.memory.pointer().cast()
    }
}

// SAFETY: this only hands out the addresses. In the parallel build the cell is
// one that workers share like any other: they only claim it and give it back.
unsafe impl Send for DeadSlot {}
unsafe impl Sync for DeadSlot {}

/// What a heap needs for pruning environments. Collector threads read it while
/// a collection marks; nothing changes it then, except for `requested`.
pub(crate) struct Environments {
    prune: PruneEnvironments,
    /// [`crate::Config::check_free_variables`].
    check: bool,
    /// The files of the evaluator whose closures the heap holds.
    loaded: Option<Arc<LoadedCode>>,
    free: FreeVariables,
    dead: DeadSlot,
    /// If `check`, the slots asked for in this collection, by index and the
    /// address of the environment's surviving copy: where it has been promoted
    /// to if it was young. Survivors stay there until they have been relinked.
    requested: Mutex<HashSet<(usize, u32)>>,
    /// [`brix_gc::Config::trace_collections`].
    report: bool,
}

impl Environments {
    pub fn new(config: &brix_gc::Config) -> brix_gc::Result<Self> {
        Ok(Self {
            prune: PruneEnvironments::Never,
            check: false,
            loaded: None,
            free: FreeVariables::default(),
            dead: DeadSlot::new()?,
            requested: Mutex::default(),
            report: config.trace_collections,
        })
    }

    /// Prune the closures of `evaluator` from now on, as its configuration
    /// says. A heap holds one evaluator's closures: another's nodes would be
    /// looked up in the wrong sets.
    pub fn follow(&mut self, evaluator: &crate::Evaluator<'_>) {
        let loaded = &evaluator.loaded_code;
        match &self.loaded {
            Some(followed) => assert!(
                Arc::ptr_eq(followed, loaded),
                "a managed heap serves one evaluator"
            ),
            None => self.loaded = Some(loaded.clone()),
        }
        self.prune = evaluator.config.prune_environments;
        self.check = evaluator.config.check_free_variables;
    }

    /// Whether every collection has to be a major one: a minor one would check
    /// nothing.
    pub fn majors_only(&self) -> bool {
        self.check && self.prune == PruneEnvironments::InMajors
    }

    /// Get ready for a collection, before it changes anything. `collects_old`
    /// says whether it is a major one.
    pub fn prepare(&mut self, collects_old: bool) {
        let prunes = match self.prune {
            PruneEnvironments::Never => false,
            PruneEnvironments::InMajors => collects_old,
            PruneEnvironments::Always => true,
        };
        if !prunes {
            return;
        }
        let Some(loaded) = &self.loaded else { return };
        let started = crate::platform::Instant::now();
        let before = self.free.files();
        self.free.update(loaded);
        if self.report {
            eprintln!(
                "gc free variables: new_files={} files={} unknown_files={} bytes={} ms={:.3}",
                self.free.files() - before,
                self.free.files(),
                self.free.unknown_files(),
                self.free.capacity_bytes(),
                started.elapsed().as_secs_f64() * 1000.0
            );
        }
    }

    /// Forget what the collection that just ended was asked for: the addresses
    /// mean nothing once compaction or evaluation goes on.
    pub fn finish(&mut self) {
        self.requested
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
    }

    /// How collections should treat environments; `None` to trace them like
    /// everything else.
    pub fn pruning(&self) -> Option<Pruning<'_>> {
        (self.prune != PruneEnvironments::Never).then_some(Pruning {
            minors: self.prune == PruneEnvironments::Always,
            kinds: &[ENV, ENV_ONE],
            context: self,
            relink: relink_env,
        })
    }

    #[cfg(test)]
    pub fn dead_cell(&self) -> CellPtr {
        self.dead.pointer()
    }

    #[cfg(test)]
    pub fn unknown_files(&self) -> usize {
        self.free.unknown_files()
    }

    /// Ask for one variable: trace the edge in slot `index` of `env`, without
    /// rewriting it.
    ///
    /// # Safety
    /// `env` must be a surviving environment that the collection in progress
    /// weakens.
    unsafe fn request(&self, env: NonNull<RawEnv>, index: u32, tracer: &mut Tracer<'_>) {
        // SAFETY: nothing writes an environment while a pruned collection marks.
        unsafe {
            assert!(
                index < env.as_ref().len,
                "a free variable names slot {index} of an environment with {} slots",
                env.as_ref().len
            );
            let slot = RawEnv::slots(env).add(index as usize);
            tracer.relocate_fixed::<RawCell, CELL>(slot.read().get());
        }
        if self.check {
            self.requested
                .lock()
                .unwrap()
                .insert((env.as_ptr() as usize, index));
        }
    }
}

/// The context of the collection in progress, if it prunes environments.
#[inline(always)]
pub(super) fn pruning<'a>(tracer: &Tracer<'a>) -> Option<&'a Environments> {
    tracer.pruning().map(|context| {
        context
            .downcast_ref::<Environments>()
            .expect("the evaluator's heap prunes environments only")
    })
}

/// The rest of tracing a thunk or function, once its edge `edge` to the environment
/// has been relocated to `env`: ask for what the code at `node` reads there, if the
/// environment leaves that to its closures.
///
/// # Safety
/// `env` must be what relocating `edge` returned in the collection in progress.
#[inline(always)]
pub(super) unsafe fn trace_captured(
    edge: NonNull<RawEnv>,
    env: NonNull<RawEnv>,
    node: GlobalNode,
    tracer: &mut Tracer<'_>,
) {
    if let Some(environments) = pruning(tracer) {
        // SAFETY: forwarded caller contract.
        unsafe { request_free_variables(environments, edge, env, node, tracer) };
    }
}

/// # Safety
/// As for [`trace_captured`].
unsafe fn request_free_variables(
    environments: &Environments,
    edge: NonNull<RawEnv>,
    env: NonNull<RawEnv>,
    node: GlobalNode,
    tracer: &mut Tracer<'_>,
) {
    // Most closures a minor collection promotes were made in an old environment.
    if !tracer.weakens(edge.cast(), env.cast()) {
        return;
    }
    let Some(needs) = environments.free.needs(node) else {
        // SAFETY: forwarded caller contract.
        return unsafe { request_whole_chain(environments, edge, env, tracer) };
    };
    // Innermost variables first, so that one walk up the chain meets them all.
    let mut env = env;
    let mut frame = needs.depth;
    let mut requests = 0;
    'variables: for variable in needs.variables.iter().rev() {
        while frame != variable.frame {
            // SAFETY: a surviving environment that is weakened, so nothing writes
            // it; relocating its parent gives another survivor.
            unsafe {
                let up = env.as_ref().up.expect("an environment for each scope");
                let up = up.get();
                env = tracer.relocate(up.cast()).cast();
                frame -= 1;
                // It keeps its variables, and so do those above it.
                if !tracer.weakens(up.cast(), env.cast()) {
                    break 'variables;
                }
            }
        }
        // SAFETY: as above.
        unsafe { environments.request(env, variable.slot, tracer) };
        requests += 1;
    }
    tracer.count_requests((needs.depth - frame) as usize, requests);
}

/// Ask for every variable of an environment and of all its parents. Whoever
/// claims an environment first also goes on to its parent, so a later request
/// can stop.
///
/// # Safety
/// As for [`trace_captured`].
pub(super) unsafe fn request_whole_chain(
    environments: &Environments,
    edge: NonNull<RawEnv>,
    env: NonNull<RawEnv>,
    tracer: &mut Tracer<'_>,
) {
    let (mut edge, mut env) = (edge, env);
    // SAFETY: surviving environments that are weakened, which nothing writes.
    unsafe {
        while tracer.weakens(edge.cast(), env.cast()) && tracer.claim_all_fields(env.cast()) {
            let RawEnv { up, len } = env.read();
            for index in 0..len {
                environments.request(env, index, tracer);
            }
            tracer.count_requests(1, len as usize);
            let Some(up) = up else { break };
            let up = up.get();
            edge = up;
            env = tracer.relocate(up.cast()).cast();
        }
    }
}

/// Give every slot of a surviving environment its final pointer.
unsafe fn relink_env(object: NonNull<u8>, _: usize, relink: &mut Relink<'_>) {
    let environments = relink
        .context()
        .downcast_ref::<Environments>()
        .expect("the evaluator's heap prunes environments only");
    let requested = environments
        .check
        .then(|| environments.requested.lock().unwrap());
    let dead = environments.dead.pointer();
    let env = object.cast::<RawEnv>();
    // SAFETY: an initialized environment which this callback has to itself.
    // Unchanged words are not written: in a major most are, and writing them would
    // take the cache lines of the whole old generation for nothing. Rebuilding the
    // header from all its fields makes a new one fail to compile until it is
    // relinked too.
    unsafe {
        let RawEnv { up, len } = env.read();
        let parent = up.map(|up| {
            relink
                .lookup(up.get().cast())
                .expect("a live environment keeps its parent")
        });
        let parent = parent.map(|parent| EnvRef::new(parent.cast()));
        if parent != up {
            env.write(RawEnv { up: parent, len });
        }
        let mut cleared = 0;
        for index in 0..len {
            let slot = RawEnv::slots(env).add(index as usize);
            let value = slot.read().get();
            let wanted = requested
                .as_ref()
                .is_none_or(|requested| requested.contains(&(env.as_ptr() as usize, index)));
            let target = wanted
                .then(|| relink.lookup(value.cast()))
                .flatten()
                .map_or(dead, NonNull::cast);
            if target != value {
                cleared += usize::from(target == dead);
                slot.write(CellRef::new(target));
            }
        }
        relink.count_cleared(cleared);
    }
}

#[cfg(test)]
#[path = "environments_tests.rs"]
mod tests;
