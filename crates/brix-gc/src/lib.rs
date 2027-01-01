//! Precise moving garbage collector used by the brix evaluator.
//!
//! The crate has two parts:
//!
//! - [`raw`]: the generational collector. [`raw::RawHeap`] owns a bump-allocated
//!   nursery and a compacting old generation, and traces objects through
//!   caller-supplied [`raw::Descriptor`] tables. Its API is `unsafe`: the
//!   integrating runtime is responsible for object layout and rooting.
//! - [`roots`]: the scoped root registry that reports mutator roots to a
//!   collection.
//!
//! [`Config`], [`Error`], [`Result`] and [`Stats`] are shared by both.

#![deny(unsafe_op_in_unsafe_fn)]

// The tracer ranks a bitmap word on every edge into variable-size nursery
// storage. Without POPCNT that is a dozen instructions instead of one.
// rustdoc reads this file without the build's code generation flags.
#[cfg(all(target_arch = "x86_64", not(target_feature = "popcnt"), not(doc)))]
compile_error!(
    "brix-gc requires POPCNT on x86-64: build with `-C target-feature=+popcnt` \
     (.cargo/config.toml sets it; an explicit RUSTFLAGS must repeat it)"
);

pub mod compressed;
pub mod range;
pub mod raw;
pub mod roots;

use std::fmt;
use std::time::Duration;

use range::{RangeError, Region};

/// Collector tuning. Thresholds are soft triggers, not process memory caps.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub chunk_bytes: usize,
    /// Maximum GC participants, including the calling thread. Zero selects
    /// automatically (up to eight); one keeps collection serial. Raw callers
    /// must separately opt into worker-safe tracing. Ignored on wasm. Explicit
    /// counts are capped at 64.
    pub workers: usize,
    /// Initial nursery budget.
    pub threshold_bytes: usize,
    /// Nursery budget after the first successful collection. `None` keeps
    /// `threshold_bytes` for every nursery cycle.
    pub steady_threshold_bytes: Option<usize>,
    /// How large the old generation gets before the first major collection, and
    /// the least it can grow to before a later one. With a steady nursery
    /// budget it is also the most it can grow by. `None` uses `threshold_bytes`.
    pub major_threshold_bytes: Option<usize>,
    /// Emit per-collection diagnostics to stderr.
    pub trace_collections: bool,
    /// Collect before every managed allocation (correctness testing only).
    pub stress: bool,
    /// Most bytes of memory blocks (see [`range`]) the heap may hold, counted in
    /// whole 64 KiB blocks. Heaps that share a [`raw::SpareChunkPool`] share the
    /// limit. Going over it is [`Error::AddressSpace`]; [`raw::RawHeap::claim`]
    /// says in time that only a collection can prevent that.
    pub block_limit_bytes: Option<usize>,
    /// The kind whose objects are evaluation cells, to be placed in
    /// [`range::Region::Cells`].
    pub cell_kind: Option<usize>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            chunk_bytes: 64 * 1024,
            workers: 0,
            steady_threshold_bytes: None,
            major_threshold_bytes: None,
            trace_collections: false,
            threshold_bytes: 1024 * 1024,
            stress: false,
            block_limit_bytes: None,
            cell_kind: None,
        }
    }
}

impl Config {
    /// See [`Self::major_threshold_bytes`].
    fn major_budget(&self) -> usize {
        self.major_threshold_bytes.unwrap_or(self.threshold_bytes)
    }

    /// The most workers that a collection can have.
    fn most_workers(&self) -> usize {
        if cfg!(target_family = "wasm") {
            1
        } else if self.workers == 0 {
            std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(8)
        } else {
            self.workers.min(64)
        }
    }

    fn region(&self, kind: usize) -> Region {
        if self.cell_kind == Some(kind) {
            Region::Cells
        } else {
            Region::Other
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    AllocationTooLarge,
    OutOfMemory,
    InvalidRange,
    /// There is no address space for another block. Behind a reference because
    /// every allocation returns this type and should fit in two registers.
    AddressSpace(&'static RangeError),
}

impl From<RangeError> for Error {
    #[cold]
    fn from(error: RangeError) -> Self {
        match error {
            RangeError::OutOfMemory { .. } => Self::OutOfMemory,
            // Leaked: it ends an evaluation, so there are few.
            error => Self::AddressSpace(Box::leak(Box::new(error))),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::AllocationTooLarge => "GC allocation is too large",
            Self::OutOfMemory => "GC backing allocation failed",
            Self::InvalidRange => "byte slice is outside its buffer",
            Self::AddressSpace(error) => return error.fmt(f),
        })
    }
}
impl std::error::Error for Error {}
pub type Result<T> = std::result::Result<T, Error>;

/// Counters are updated on collection, not on every allocation.
#[derive(Default, Clone, Debug)]
pub struct Stats {
    /// Participants selected for the last completed collection.
    pub last_collection_workers: usize,
    pub parallel_collections: usize,
    pub collections: usize,
    /// Nursery collections in the generational raw backend.
    pub minor_collections: usize,
    /// Full collections in the generational raw backend.
    pub major_collections: usize,
    /// Bytes moved by promotion/copying and old-generation compaction.
    pub copied_bytes: usize,
    /// Subset of copied bytes moved within the old generation.
    pub compacted_bytes: usize,
    /// Bytes copied from the nursery to the old generation.
    pub promoted_bytes: usize,
    /// Old-generation garbage reclaimed by major collections.
    pub old_reclaimed_bytes: usize,
    pub reclaimed_bytes: usize,
    /// Retained occupancy; after a minor cycle this includes unswept old garbage.
    pub last_live_bytes: usize,
    /// What survived the last major collection, without the garbage that later
    /// minor cycles leave in `last_live_bytes`.
    pub last_major_live_bytes: usize,
    /// Fields replaced by pruned collections (see [`raw::Pruning`]) because no
    /// owner needed their targets.
    pub pruned_fields: usize,
    /// Objects that owners walked through to reach the fields they need, and
    /// the fields they requested.
    pub pruning_steps: usize,
    pub pruning_requests: usize,
    /// Time spent updating or replacing those fields; part of the collection
    /// times above.
    pub relink_time: Duration,
    /// Worst backing capacity during a collection, including forwarding scratch
    /// but excluding root storage and allocator overhead.
    pub peak_collection_capacity: usize,
    pub collection_time: Duration,
    pub minor_collection_time: Duration,
    pub major_collection_time: Duration,
}
