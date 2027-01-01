# brix-gc

A precise, single-threaded generational collector used by the managed brix evaluator.
The `raw` module handles descriptor-driven heterogeneous objects and interior
pointers; `roots` provides stable scoped slots, registered vectors and owning
leases. The evaluator supplies exact layouts and safe rooted views. Its one
dependency is `rustix`, for the system calls behind the heap's address range.

## Evaluator backend

`raw` bump-allocates into a copying nursery, using headerless typed spaces
for fixed-size objects and size prefixes for variable objects. Every survivor
is promoted at its first collection. Old objects live in segregated slabs:
one size class per fixed kind, four classes per size doubling for variable
objects, limiting rounding slack to 25%. Old payloads need no nursery prefix.
Slabs are at most 64 KiB unless one object needs more. A byte per old slot
records occupancy, marking and remembered state; variable slots also record
their logical length, in two bytes. An object that has a slab to itself can
exceed 64 KiB, so its length is a word in the slab's record instead. A
pre-reserved address-to-slab table maps virtual-address ranges to owners
without binary searches on each old edge; it supports unaligned slabs, shared
granules and large allocations. Size-class slack is included in capacity
statistics. Virgin old slots use a bump cursor, so reserving promotion
capacity does not write to every potential destination; swept slots are
reused through an intrusive free list.

Minor collections trace roots, modified old objects, and nursery survivors.
They do not trace or move the rest of the old graph. The evaluator records
managed-edge mutations with an allocation-free write barrier; dirty pages
identify the old slots to trace. Parallel mutators cannot reach the old
generation's metadata, so they log the owners they write to for the next
collection; `range::may_be_old` lets them leave out young ones, which are
traced anyway. It reads one bit for each 64 KiB block. Since every young
survivor is promoted, the remembered set can be cleared after each successful
collection. Unreachable old objects, including their weak identities, can remain
until a major GC.

Compacting major collections mark the full graph, compute forwarding destinations,
rewrite roots and live edges, repair weak references, drop dead owners, then
compact survivors in place within each size class. Packing into earlier slabs
releases empty slabs without allocating a second old heap. Interior pointers
retain their offsets, sharing and cycles survive, and owned resources are
dropped exactly once. An automatic major sweeps in place when at least 75%
of occupied slot capacity survives; it compacts when more is dead. Empty
slabs are returned in either case, and later promotions reuse swept holes.
Explicit `collect()` always compacts. Old addresses are not stable API identities.

### Address range

Nursery chunks, slabs and large objects are runs of whole 64 KiB blocks from one
range of addresses, 4 GiB to 32 GiB (`src/range.rs`). The process reserves it
once, without using memory, and all its heaps share it. Every object can then be
named by `address >> 3` in 32 bits (`src/compressed.rs`). The evaluator's
attributes, environments, applications, lists and tree nodes store their edges
like that, and it gives every kind an alignment of 8. The price is a limit
of 28 GiB on all heaps together, and a heap at a predictable address.

Single blocks come from the bottom of the range and longer runs from the top, so
that freed slabs leave no holes where a large object could have gone. At the end
of a collection the nursery chunks that the next nursery will fill are kept, and
all other free blocks lose their memory, unless it is less than 16 MiB. If part of
the range is taken, the free 1 GiB pieces are used; under `ulimit -v` the range is
at most half of what the limit leaves.

A collection needs free blocks for copies of all young objects, so a heap that
used up its blocks could not collect even pure garbage. An embedder therefore
calls `RawHeap::claim` before it allocates (`src/raw/claims.rs`). When memory gets
short, nursery chunks become a single block, so that many mutators can claim a few
each. When too little would stay free even so, the embedder compacts and calls
`claim_after_compaction`, which fails if the heap is then still as good as full:
with the evaluator's settings, if about 1 GiB more than the next collection can
need is not free. A collection with several workers that lacks the blocks for the
slabs they would fill in part runs with one. `Error::AddressSpace` says how
much was needed, what was left, whether the total or the largest piece was short,
and why the range is as large as it is. `Config::block_limit_bytes` limits one
heap in the same way, for tests.

The range supports 64-bit Linux. wasm, and builds with the `global-alloc`
feature, take the same memory from the global allocator instead. The feature is
for brix-gc alone: an evaluator that stores compressed pointers does not build
with it.

The global allocator pre-faults large allocations but does not see this memory,
so `brix-alloc` installs a function that the heap calls for new nursery chunks.

### Pruned collections

`RawHeap::collect_pruned` lets an embedder treat the fields of some kinds as
weak edges in a collection, and keep only those something asked for. The
evaluator does so for environments: a thunk or function asks for the variables
its code can read (`brix-eval/src/managed_heap/environments.rs`), so an
unevaluated thunk no longer holds everything that was in scope. `Pruning` names
the kinds, a context the descriptors can read through `Tracer::pruning`, a
`relink` callback, and whether minor collections prune too.

While marking, the descriptor of a pruned kind visits only the edges it always
keeps and writes nothing. Whoever wants a field relocates its value through the
surviving copy, without storing the result; several workers may be reading the
same object. `Tracer::claim_all_fields` sets a bit in the old slot's flag byte
and returns whether the caller was first, so that requests for whole chains stop
where another has been. After marking, and before a compaction is planned,
`relink` runs once for each surviving object of those kinds and gives every
field its value's address, or a placeholder if `Relink::lookup` finds the value
dead. That lookup tries the old page once, then the nursery, allocates nothing
and cannot fail. A panic in a pruned mark or in the relink pass aborts the
process: the graph is half rewritten by then.

A major collection weakens the fields of every object of those kinds. A minor
one weakens those of the objects it promotes, so that what only an unread field
holds is never promoted; older objects keep all their fields. Requests stop at
the first object that is not weakened (`Tracer::weakens`). An old object that
was written to is traced in full (`Tracer::is_remembered`), and if it was given
a young parent, it requests everything above it: unchanged owners of the old
object, which the collection does not see, can reach that parent. The relink
pass of a minor walks the nursery's index to find what was promoted, and looks
at no old page. An object promoted while running code uses it is kept whole
until the next major.

Without a `Pruning`, collections run as before, with no relink pass. `Stats` counts `pruned_fields`, `pruning_steps`,
`pruning_requests` and `relink_time`, and `last_major_live_bytes` tells what the
last major kept. `trace_collections` prints them for each collection.

### Relocation

The raw root callback runs twice during a compacting collection. Each root slot
and descriptor field must be visited exactly once per pass, and callbacks
must not dereference rewritten edges: final destinations are populated after
pointer repair. All promotion capacity and scratch are reserved before roots
change. A failed reservation leaves the graph intact but can retain empty
reserved slabs. Minor scratch scales with the nursery, and is allocated when
memory use peaks, so it is kept to about 2 bytes per small object. A bitmap
records which objects have been forwarded, and with several workers a second
one which have been claimed for copying; retired source payloads hold the
destination pointers. Fixed objects smaller than a pointer use a separate forwarding table.
Variable-object boundaries use a bitmap and prefix counts for constant-time
interior lookup, 16 bytes per 512 bytes of nursery; an object's length is read
from its size prefix. What slabs record per slot is in zeroed mappings that
neighbouring slabs share: most slabs that were reserved stay empty, and theirs
is never touched. The segmented mark stack reserves its worst-case capacity
before tracing but initializes only pushed entries, and queued slab/slot IDs
avoid another address lookup when popped. Major scratch additionally reserves
one forwarding word per old slot, initialized only when compacting.

`Tracer::relocate_fixed<T, KIND>` specializes nursery lookup, promotion, and
old-generation marking for known fixed-layout payload starts. Major marking
uses the known slot spacing without recovering object lengths or interior
offsets. The descriptor's size and alignment must
exactly match `T`, and the pointer must denote an object of `KIND`, not an
interior address. It shares forwarding metadata with generic tracing. Evaluator
cell fields use this path; variable layouts and slices use ordinary relocation.
`relocate_compressed` and `relocate_compressed_any` are the same two for fields
of four bytes. They abort the process if the new address could not be stored,
since unwinding would leave the graph half rewritten.

`roots` supplies stable scoped slots, rooted vectors, and owning leases.
Registering a persistent root reuses free entries in constant time; dropping
its final lease removes reachability. Scoped roots share a packed, tagged bump
buffer in each frame; cleanup resets one cursor, and tracing visits only its
initialized slots. The evaluator's safe API prevents borrowed heap views from
crossing collection and rejects handles from other runtimes.

`Config::threshold_bytes` is the initial nursery trigger, 2 GiB in the
facade (1 MiB in the raw default). After the first successful collection,
`Config::steady_threshold_bytes` replaces it: the facade uses 512 MiB;
the raw default is `None`, which retains the initial threshold. Old objects
do not consume the nursery allowance. A failed collection does not change
the nursery phase. The larger initial nursery avoids collection for short
evaluations; the smaller steady nursery bounds collection scratch and the
temporary overlap between young payloads and their promotion destinations.
Automatic collection runs a major cycle once old occupancy reaches its
budget, `Config::major_threshold_bytes` (4 GiB in the facade; by default the
initial nursery trigger). After a major cycle, its live-size multiplier grows from 2 to 4 to 8
when at least 75% of examined old occupancy survives, and resets to 2 when
more garbage is reclaimed. With a steady nursery configured, additional old
growth between major collections is capped at that budget, which also
remains a minimum. Explicit `collect()` always
collects both generations. These are soft triggers, not memory limits.
`Stats` separates minor/major counts and time, promoted and compacted bytes,
and reports total
bytes moved, reclamation, retained occupancy, cumulative time (zero on wasm),
and peak backing capacity including collector metadata. `trace_collections`
prints occupancy and reclamation at each collection. Retained occupancy
after a minor cycle includes old garbage awaiting major collection.

## Run

```sh
cargo test -p brix-gc --offline
cargo clippy -p brix-gc --all-targets --offline -- -D warnings
```

## Measurements

For collection throughput independently of evaluator execution, run:

```sh
cargo run --release -p brix-eval --example gc_throughput -- 2000000 5
```

This uses the CLI's allocator and measures minor collection and a dense major
collection separately, excluding construction and teardown. It covers chains,
trees, shared graphs with randomly distributed references, mixed fixed and
variable objects, and young graphs referencing an existing old graph. Two
unreachable nodes accompany every newly allocated live node. CSV output
includes known live object/edge counts, managed bytes, nanoseconds per live
object, and effective managed MB/s. Graph shape and locality matter: bytes per
second alone do not describe the collector's work. These cases are diagnostic;
validate changes on full evaluator workloads as well.

For pointer-visit counts on evaluator workloads, build with diagnostic counters:

```sh
cargo build --release -p brix-cli -p brix-gc --features brix-gc/trace-counts
BRIX_TIMINGS=1 target/release/brix <command>
```

Each collection reports total visits, young-object first and repeated visits,
and old-object marking visits, with young visits broken down by descriptor.
These counters add work to the tracing path, so use a normal build for timing
comparisons. They are absent from normal builds. During compaction, total visits
also include the pointer-repair pass; first/repeated visit counts describe the
initial marking and promotion pass.

An experimental four-byte forwarding table roughly halved collection time on
the randomly shared synthetic graph, but slightly regressed the trustless
evaluation in alternating runs. Adding an initialization bitmap did not improve
that workload either. The collector therefore retains forwarding pointers in
retired payloads. Synthetic locality gains alone are insufficient evidence for
changing the default representation.

On the trustless flake-check workload, specializing cell-pointer lookup and
promotion reduced mean GC time from 17.24 s to 16.46 s (4.5%) in two alternating
runs per version on the Ryzen AI 9 365, restricted to CPUs 0 and 2. Collection
remained single-threaded. Minor GC fell from 12.91 s to 12.17 s; peak cgroup
memory stayed around 8.2 GiB under a 10 GiB limit with swap disabled. Collection
counts, promoted bytes, and the 181 successful output checks were unchanged.

A subsequent paired comparison of fixed-layout major marking reduced mean
major-GC time from 4.33 s to 4.04 s (6.6%), and total GC from 16.59 s to 16.34 s
(1.5%). This used two runs per version with the same CPU and memory limits;
peak memory and output checks remained unchanged. End-to-end timings were
variable and did not establish an application-level speedup.

A subsequent `perf` recording separated the 36 minor collections from the two
major collections using collection timing and major-only stack frames. Across
2,408 minor-GC samples, tracing callbacks and their inlined pointer handling
accounted for about 39% of cycles (self), promotion for 36% (inclusive), and the
collector driver/setup for 17% (self). These categories do not overlap. The
out-of-line copy routine alone accounted for only 4.5% (self), but that excludes
small inline copies and kernel work beneath copying. This is not evidence that
all copying costs only 4.5%: metadata lookup, forwarding, allocation, and graph
traversal need to be measured separately from bulk memory bandwidth.

An experimental per-size-class promotion cursor cached virgin slab runs and
batched free-space accounting. It passed correctness tests but did not reliably
improve trustless: in the reverse-order pair, minor GC took 12.49 s with the
cursor versus 12.36 s without it. The earlier pair had a much slower baseline,
so its apparent gain was not sufficient evidence to retain the extra machinery.
The experiment was reverted.

Specializing application pointers was a smaller, repeatable improvement. These
objects accounted for about 15% of promotions in the diagnostic run. Two
alternating trustless runs per version reduced mean minor GC from 12.29 s to
12.14 s (1.2%) and total GC from 16.48 s to 16.27 s (1.3%). Both pairs improved;
the 181 output checks and managed allocation statistics matched exactly. Peak
cgroup memory remained around 8.1–8.2 GiB. The evaluator's application fields now
use `relocate_fixed<RawApp, APP>`; generic pointers retain their existing path.

Remembered-set processing took about 0.08 s across all minor collections in
these runs (about 0.6% of minor-GC time). That phase includes scanning modified
old owners and immediate promotions from their edges, but not the subsequent
young-object traversal in the graph phase. Write barriers execute during
evaluation and are outside these GC phase timings. Removing old-to-young edges
would not eliminate classification of young-to-old edges.

## Validation and boundaries

Generational tests cover bounded copying as a retained graph grows, remembered
interior owners, cross-generation cycles, compaction of sparse slabs, strong
and weak pointer repair, variable lengths/alignment, randomized graph models,
and reservation failure before root rewriting. Doctests in `roots` include
compile-fail cases for its scoped API.

The local toolchain lacks Miri. An AddressSanitizer build was also attempted,
but this Rust installation lacks `librustc-stable_rt.asan.a`, so it could not
link. Neither check has passed; these remain necessary follow-ups for the
unsafe memory implementation. Ordinary tests and strict Clippy checks pass.

The evaluator integration uses the `raw` and `roots` backends, with exact layouts,
weak identity tables and resource destruction supplied by `brix-eval`.
Hard-limit recovery and a strict RSS budget are not implemented.
