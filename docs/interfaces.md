# Interfaces

## gfx1030 compute fixtures

The first input is little-endian gfx1030 machine code for a compute fixture with optional statically resolved forward scalar branches. The synthetic ABI starts with full Wave32 EXEC and reserves vector general-purpose register (VGPR) 0 for the grid index used by buffer accesses. Resource operands select documented synthetic bindings. The parser must require explicit target identification and validate all lengths before allocating. Console containers and AMDHSA initialization require separate contracts.

The production decoder takes borrowed code bytes. Its output records typed instructions, operand classes, original offsets and byte lengths. Unknown encodings and unsupported forms fail with a byte offset. The reference interpreter takes the original bytes and input words and performs its own decoding. It shares no production instruction definitions.

The compiler lifts decoded instructions to typed operations and verifies register initialization, supported resource offsets and termination before generating MSL. The buffer subset uses two disjoint equal-length word buffers. The input is read-only. Lane-local single-word accesses keep the original rule that an invocation writes its own output word. Multi-word, non-lane-local indexed dword and atomic forms use the bounded shared output image of [ADR 0005](adr/0005-mubuf-shared-output-memory.md): output memory starts at zero, out-of-range components read as zero or are dropped, and every normal or atomic write footprint must be statically disjoint across the dispatch. The compiler and reference check instruction boundaries, termination placement and buffer bindings throughout the stream. Register initialization and transfer state are checked on the path selected by compile-time scalar branches, including bounded statically unrolled loops and the narrower verified structured run-time-loop subset documented in [Run-time lane-divergent EXEC](shaders/exec-divergence.md). [Run-time EXEC divergence](shaders/exec-divergence.md) permits predicated integer writes and forward wave-uniform EXEC-testing regions. Memory and waits under a run-time EXEC mask, and recomputation of mutable memory operations, are refused; structured run-time loops keep vector writes lane-predicated and reject barriers in potentially divergent loops. Cross-lane operations outside the bounded Local Data Share subset remain unsupported. That subset gives each Wave32 wave a zero-initialized 1024-byte synthetic LDS allocation, requires provably aligned in-range accesses and full EXEC, permits at most one outstanding returning DS operation, completes it with `s_waitcnt lgkmcnt(0)`, and maps `s_barrier` to a threadgroup memory barrier. All generated DS accesses use atomic threadgroup words. Deterministic DS fixture inputs must keep ordinary writes disjoint across lanes and synchronize cross-lane dependencies; contending returning atomics do not promise a fixed lane assignment. The DS kernel declares a Metal pipeline limit of 512 threads per threadgroup, enforced by the native backend before dispatch. Callers must select a nonzero multiple of 32 within the available limit; the validated fixtures use the default width of 64.

The Wave32 execution mask (EXEC) starts full. A supported scalar move can
assign a known 32-bit value to its low half. Each bit selects the corresponding
logical lane, numbered by the one-dimensional grid index modulo 32. Partial
masks limit vector arithmetic and moves to selected lanes. These instructions
must write an initialized destination so inactive lanes can retain their values.
Empty EXEC suppresses vector arithmetic and moves. Reachable vector memory
operations require full EXEC. Forward branches on EXEC or the vector condition
code (VCC) test only their low halves. VCC must be initialized before use.

Wave32 lane permutations (`ds_permute_b32` and `ds_bpermute_b32`) use
private threadgroup scratch and require a static EXEC mask. Their
selectors wrap within 32 lanes and their register results require an LGKM
wait. A multi-wave dispatch uses a threadgroup width divisible by 32.

The native backend exposes `NativeCompute::new()` and `run_words(source, entry, input)` for trusted MSL. It binds input at index 0 and output at index 1, dispatches one invocation per word and returns owned readback after completion. The output is poison-filled in that legacy path as a write-coverage diagnostic. Compute translation exposes `CompiledShader::compute_output`: `LaneLocal` uses `run_words`, `SharedIndexed` requires `run_words_zeroed` to initialize the shared MUBUF output, and `FlatAperture` requires `run_words_flat` for a four-word-per-invocation output. Graphics translation has no compute output contract. `run_words_profiled` returns the same output plus measured library, pipeline, GPU and host durations for the benchmark harness; those timings are single submissions, not distributions. The caller runs generated MSL in a bounded child process. Raw MSL is a trusted developer input. Errors report the operation and backend detail. Across other stages, diagnostics carry a stage, error kind, optional byte offset and human-readable context.

## Multi-group guest compute dispatch

The normal guest graphics service path provides a separate
[synthetic compute ABI](runtime/guest-compute.md) using the existing
device, command-list, queue, resource, descriptor heap and fence objects.
`xenora_shader::compile_guest_compute` verifies original gfx1030
bytes against a fixed nine-view binding layout and a bounded integer
Wave32 subset. Groups have 32–256 threads and share 1,024 bytes of LDS
across all their waves. Three-dimensional group counts are bounded to
256 groups. The compiler admits a verified uniform runtime countdown,
dword SRV/UAV operations, CBV loads and group barriers with integer
atomic addition. It supplies MSL and binding requirements.

`xenora_ref::guest_compute::execute` independently decodes the bytes and
executes whole groups with private LDS. `NativeCompute::run_guest_dispatch`
binds eleven separate Metal buffers and submits complete threadgroups.
Both consume the current UAV snapshots and return new contents after
success. Guest list execution stages these contents and resource states
until all commands succeed. The original two-buffer host fixture ABI
above remains available with its original wave-local LDS model.

## Typed formatted buffer contract

Non-D16 MTBUF compute fixtures use a tightly packed synthetic structured
buffer with zero base and format-sized records of one, two or four dwords.
The format determines the packed memory width independently of the number of
data VGPRs. Supported normalized formats convert packed 8- or 16-bit signed
or unsigned values to binary32 and back under the documented bounded
conversion rules in [Typed formatted buffers](shaders/buffer-memory.md#typed-formatted-buffers).
Record indices are scaled in widened arithmetic. Every component of an
out-of-range formatted load returns zero, and the complete out-of-range
store is dropped. Statically proved output footprints must remain disjoint.
The backend uses the existing zero-initialized shared indexed output contract.

## Flat memory contract

Compute fixtures using FLAT or GLOBAL memory forms address a synthetic flat space through the 64-bit per-lane VGPR pair. The high word selects an aperture: zero is the dispatch input, one is the output. The output aperture holds `4 * grid` words, zero-initialized before dispatch; input reads past the input words return zero. The low word must be a compile-time lane-affine byte offset proven aligned to the access width, in range for every dispatch size, and lane-disjoint for stores; anything else is rejected at compile time. Both CPU references fault explicitly on aperture, alignment, range and overlap violations, the Metal lowering carries the same bounds, v0 is the immutable dispatch lane index in these programs, and FLAT forms cannot be mixed with MUBUF or sampled-texture contracts in one program.

Compute fixtures may also use bounded SCRATCH private-memory forms: unsigned and signed byte/short loads, byte/short stores, `SCRATCH_LOAD_DWORD`, `_DWORDX2`, `_DWORDX3` and `_DWORDX4` plus the matching dword-width stores. The supported encoding uses a VGPR private-memory byte offset plus the signed 12-bit immediate offset, null SADDR, no LDS route and clear cache-control bits. In the bounded model the effective byte offset is the mathematical sum of the zero-extended VGPR value and the sign-extended immediate; negative sums and sums at or beyond the 64-byte allocation are outside the allocation rather than being wrapped. Xenora models a 64-byte zero-initialized private allocation per work-item with a Metal `thread` byte array. Because scratch is private, cross-lane aliasing and the hardware's physical swizzle are unobservable in this bounded model. All supported accesses are byte-addressed, so the misaligned accesses AMD permits are implemented exactly. Unsigned byte/short loads zero-extend and signed byte/short loads sign-extend into the destination dword; byte/short stores write only the low 8 or 16 bits of the source register in little-endian order. An access is in range only when its whole byte/short/dword/x2/x3/x4 footprint lies inside the 64-byte allocation; otherwise the whole store is ignored and the whole load returns zero under Xenora's explicit bounded memory-error contract. A scratch load must not precede completion of an outstanding vector-memory store, and a scratch store must not precede completion of an outstanding vector-memory load; programs use the existing `s_waitcnt_vscnt null, 0` and `s_waitcnt vmcnt(0)` forms. D16, SGPR-offset, LDS-return, cache-control and wave64 forms remain unsupported. Xbox scratch base/register initialization and hardware memory layout are not claimed.

## Synthetic guest experiment

The retired X1–X4 prototype loaded fixed-base PE32+ fixtures, interpreted a
bounded x86-64 subset and dispatched synthetic services. Its fixed-size
compute and draw command records and Metal shaders are superseded by the
production guest graphics and native Metal contracts described below. The
[retirement record](testing/x1-retirement.md) maps the prototype files to
their production equivalents and retains its byte-built fixtures.

The multi-function guest fixture (X6) maps PE32+ sections with separate
read, write and execute permissions. Its interpreter tracks the expected
return slot and continuation for each call. A return from the authenticated
root frame ends execution.

The named-import fixture (X7) resolves imports for one synthetic module
before guest entry. An indirect call may invoke only a resolved slot in the
guest import address table. The handler validates the guest buffer and
operates on words in checked guest memory. The command prints the guest
exit value, while its host exit code reports whether loading and execution
succeeded.

With the Metal feature, the guest compute fixture (X8) adds the
`xenora_compute` import to the same loader. RCX points to a four-byte-aligned
readable and writable three-word buffer. RDX points to a readable aligned
16-byte record containing four little-endian 32-bit fields: command 1,
handle 0, input slot 0, and word count 3. Handle 0 names the buffer supplied
on this call and is consumed after a successful dispatch. A second submission
within the same guest run fails with a stale-resource fault.
The CPU validates both spans before creating a Metal context.
It selects the original translated XOR program, waits for completion,
writes the three output words back to guest memory, and returns 3.
The guest can read the result through its existing report import.

A general guest command stream must submit validated resource handles and ranges through an explicit address translation boundary. The graphics side owns mappings and the lifetime of in-flight views. Completion and fence signaling flow back across the command boundary. Guest addresses are never host pointers.

`NativeCompute::run_guest_words` takes a host-provided immutable resource
table and a synthetic guest view. The view selects an input slot, table index,
byte offset and byte length. The backend validates slot zero, little-endian
32-bit words, alignment, bounds and dispatch size before copying the selected
range into a Metal buffer. Slot one holds a separate output buffer. The call
returns owned words after command completion or a stage-specific error.

## Guarded ARM64 floating-point translation

Legacy SSE and SSE2 scalar and 128-bit packed arithmetic, square root,
minimum/maximum, comparison, binary32/binary64 conversion and signed
integer-to-float forms have a native-eligible path. Nonalternating FMA3
scalar and 128-bit packed register forms also use the guarded path. `dbt::is_native` indicates eligibility and
`dbt::is_guarded_native` identifies forms whose runtime operands determine
whether the shared semantics is needed. Native execution is bounded to masked
round-to-nearest-even MXCSR, default host FPCR and finite normal or signed-zero
active floating-point inputs. Every signed integer input is representable
as a conversion source. Precision-only results update the guest precision
flag, and arithmetic preserves the caller's FPSR. Exceptional controls, input classes,
arithmetic exceptions and inexact results at the tiny/normal boundary use the
existing shared semantics. Each such execution increments
`DbtMetrics::interpreter_fallbacks`. The static PE probe reports guarded
eligibility explicitly. FMA3 memory, 256-bit and alternating-sign forms and
floating-point-to-integer conversions use shared semantics.

## Indirect branch and return prediction

`DbtEngine::new_with_dynamic_link_prediction` enables a replaceable data-only
last-target slot per near return and indirect jump or call site.
`DbtEngine::new_with_return_stack_prediction` additionally enables a bounded
32-entry stack of call-site continuation slots within each execution slice.
The architectural target is obtained through the existing checked operand or
stack access before any prediction. A candidate link must match the target,
verification epoch and remaining instruction budget. A return-stack mismatch
clears the stack and checks the indirect site's last-target slot. An
unavailable or invalid link returns to the existing dispatcher, which can
train that slot after selecting a verified translation. Stack overflow,
execution slice boundaries, service/fault stops and arena recycling clear the
return prediction stack. Cached site slots require epoch revalidation.
Both constructors are opt-in. The standard constructor uses ordinary linking.

`DbtEngine::new_with_rip_hash_prediction` additionally enables a 64-entry
RIP hash table within one execution slice. Only dispatcher-selected verified
full blocks populate the table. A predicted target uses the same key, epoch
and budget checks before entering its native body. Collisions overwrite a
single slot. `RipHashMetrics` reports probes, followed links, insertions and
evictions separately from existing dispatch/link counters.

## ARM64 vector data movement

The native vector permutation path covers decoded immediate shuffles and
blends, broadcasts, lane duplication, VEX zeroing and 128-bit half insertion,
extraction and permutation. AArch64 byte-table and lane operations preserve
source bytes exactly. VEX 256-bit lane-local operations apply their selectors
to both 128-bit halves, while whole-vector permutations select across both
halves. The decoder supplies the checked memory footprint and destination
length. Variable-selector VPERMIL forms continue through shared semantics.

## Register-only ARM64 DBT forwarding

Consecutive native 32- or 64-bit register/immediate ADD, SUB, AND, OR, XOR,
ADC, SBB, INC and DEC operations can retain up to twelve repeatedly used
guest general-purpose registers in caller-saved ARM64 registers. Repeated
writers receive priority, followed by other operands used across multiple
instructions. A destination becomes resident on its first write; a selected
read-only operand loads once on first use. Unassigned registers use the
ordinary state loads and stores. Only dirty resident destinations spill at
the end of the contiguous admitted run, including the zero-extended upper
bits of 32-bit writes. The single-destination X11 forwarding path remains
available for a chain without other repeated operands.

A contiguous run of legacy 128-bit XMM register-only lane-binary integer
operations with exact native NEON rules maps guest XMM0–15 to caller-saved
V16–31. Every explicit operand loads on first use and subsequent operations
read the resident value, including aliases and noncommutative operands.
The translator stores only dirty lower 128-bit destinations when the run
ends and preserves all upper YMM halves.

Partial-register operations, other instruction classes, VEX forms, memory
operands, shared semantics, control transfers and block boundaries end an
admitted register run. A budget-limited translation follows the same rule
at its own end. All dirty state is materialized before a helper, possible
fault, deferred CMP or guest block exit. Register spills preserve host NZCV;
per-flag liveness and fault retirement follow the existing translation
contract.

For an immediately following conditional branch, native register-only ADD,
ADC, SUB, SBB, CMP, INC, DEC, AND, OR, XOR and TEST can supply a directly
equivalent ARM64 negative, zero, carry or overflow condition. The preceding
instruction normally materializes every guest flag. Parity, unsigned compound
conditions after addition, and carry-dependent conditions after INC or DEC
reload the guest flags. An original CMP/JBE witness saves four ARM64 words
in the block body. The paired-register spills preserve these host conditions.

A full block ending in non-faulting native CMP and a Jcc with an equivalent
host condition can defer the CMP flag writeback when a static successor
appears to begin with a complete flag writer. The original operands stay in
caller-saved registers through the branch and static link checks. Only the
metadata of the current RIP-, epoch- and budget-verified target authorizes
skipping the writeback. The first target instruction must be a non-faulting
native register/immediate ADD, SUB or CMP that writes all six arithmetic
flags before reading any. A verified target that needs the flags receives
all six before entry. Link misses, disabled linking, instruction-budget
stops and unverified or retired targets reconstruct the CMP flags at the
original operand width before returning to the dispatcher. Fault guards
before the CMP retain the preceding architectural flags. The lookahead
cannot surface a speculative guest fault. `LinkMetrics::flag_spills_elided`
counts complete CMP writebacks omitted on followed verified edges. Independent
acceptance and idle-machine workload speed measurements are pending.

## Persistent ARM64 DBT translation cache

`xenora_loader::dbt_cache` stores bounded ARM64 translations in a caller-owned
directory. It is opt-in: `DbtEngine::attach_persistent_cache` takes a cache and
a `CacheIdentity`, and `DbtEngine::detach_persistent_cache` removes the seam.
`CacheIdentity::new` binds a host architecture, a translator-configuration
digest and a guest-code digest; `default_identity` uses the current portable
translator for one guest image. Every cache operation first checks that the
identity belongs to this host and translator revision.

Only translations the emitter proved free of host code pointers and direct
links may be written. Such a translation carries its guest source bytes, its
ARM64 words, the starting guest RIP and the block limit. A file is published by
writing a temporary file, syncing it, renaming it and syncing the directory;
an advisory lock covers updates and lookups, and interrupted temporary files
are removed before the next write. Storage is bounded by entry count and total
bytes, with deterministic eviction.

A lookup is a candidate hit only when the whole file digest, the identity, a
portable-entry marker, the source and native digests, the current host and the
guest bytes at the recorded address all match. Before publication the engine
then decodes the verified source, re-emits the ARM64 words through the same
deterministic translation path used for a cold block, and compares them with
the stored words. Digests are integrity checks, not authority: an entry whose
words differ from a fresh translation of its source is rejected even when every
digest was recomputed, and no stored word reaches executable memory. Entries
that would need link stubs or helper pointers cannot be reproduced and are
rejected. A missing file is a miss; a present file that fails any check is an
explicit `CacheError`, which the engine reports as
`ExitReason::PersistentCacheRejected` instead of falling back to a new
translation. Cached blocks never carry direct links, so every entry into one
passes the dispatcher's source check. `persistent_cache_error` exposes the most
recent rejection, and `persistent_cache_snapshot` returns stable process-local
counters for cold/warm benchmark harnesses; a post-lookup validation failure
counts as a rejection, not a hit. These counters are operation counts, not guest
timing or host speed.

The interface is ARM64-native only. It does not validate Microsoft binaries,
Xbox hardware behavior, commercial-title compatibility or guest execution, and
it has not received independent acceptance.

## PE32+ fixture startup and static import reports

`xenora_loader::startup::run_synthetic_startup` takes an original, trusted
fixture, guest memory addresses, a service registry and an entry instruction
budget. It maps and rebases the image, binds imports, initializes thread-local
storage, invokes its callbacks and runs the entry point. The fixture entry point
uses a Win64-aligned stack. It may end with HLT, call `ExitProcess`, or return.
The result includes the loaded guest memory and the entry execution outcome.

A guest ends its process through `kernel32.dll!ExitProcess`, also reachable as
`api-ms-win-core-processthreads-l1-1-0.dll!ExitProcess`. Execution stops with
`ExitReason::ProcessExit(status)`, where the status is the full 32-bit value
the guest passed. Only the guest stops: the host process is not ended. A
returning executable entry point does the same with EAX as the status.
Completed Win32 process shutdown closes the process service handle tables:
kernel objects, WinHTTP objects, Winsock sockets and task-queue handles,
which `ServicesState::open_handle_count` counts together. Synthetic children
retain their existing shared kernel object-table policy. Files stay on the
synthetic `C:` drive and the main image remains available for inspection.
Changes still cached on a mounted [package drive](#guest-package-drive) are
written to its overlay when those handles close.
Completed Win32 process shutdown releases runtime-loaded images and their TLS
storage as described below. The Win32 process services do not run `atexit`
functions. `ServicesState::exit_status` reports the committed status. After an
exit the `DbtEngine` that ran the guest executes no further guest instruction and answers every later `run` with the same
`ProcessExit`. A service callback that was in progress is never resumed.

A C program ends through the C runtime instead. `ucrtbase.dll` and
`api-ms-win-crt-runtime-l1-1-0.dll` provide three ways out, each ending the
guest with `ProcessExit` and closing the same service handle tables. Those CRT
paths still bypass runtime DLL detach and ownership release:

| Service | Behaviour |
| --- | --- |
| `exit(status)` | Calls the functions registered with `atexit` and `_crt_atexit`, most recently registered first, then ends the process with `status` |
| `_exit(status)` | Ends the process with `status` and calls no registered function |
| `abort()` | Ends the process with exit code 3 and calls no registered function |

`exit` takes one function at a time from the registered list. A function
registered while `exit` runs is therefore called next, before the older ones
that have not run yet, which is ISO C's rule. A registered function that calls
`exit` again is undefined in ISO C; here the functions that have not run yet
run once each and the process ends with the status of the later call.
Functions that `_cexit` has already run are not run again.

All three are partial. `exit` flushes no stream, because there are none, and
runs no thread-local destructor. It does not walk a module's own `_onexit`
table; that module's startup code runs it through `_execute_onexit_table`.
`abort` prints no message and does not call a `SIGABRT` handler, which the
documentation says it does when one is set. `_Exit` and `quick_exit` are not
provided.

The Universal CRT `_c_exit()` export and its runtime API set return to the
caller with exit callbacks still pending and open descriptors usable. The call
skips stream flushing. An original PE fixture exercises the API-set binding
locally on Apple Silicon.

A TLS callback may end the process too. Startup then reports the exit as its
outcome, with the status, and runs neither the remaining callbacks nor the
entry point; `StartupResult::tls_callbacks` counts the callbacks that finished.
Any other stop inside a TLS callback is still a startup error.

The executable's static TLS block follows the alignment in its PE TLS
directory, up to 8 KiB. Startup rounds the address again when the block must
move past the reserved thread environment block. An unspecified alignment
keeps the default layout, and the reserved encoding is rejected.

The engine recognises two return addresses, one under the entry point and one
under a guest callback, before it executes anything at them. Both are in the
4 KiB page at `imports::RETURN_SENTINEL_PAGE`, which startup reserves with no
access. An image or layout that covers that page is refused, and a guest
allocation there fails. The import trampolines above that page are intercepted
in the same way and are not reserved.

Loading an image maps its headers as well as its sections. The first
`SizeOfHeaders` bytes of the file are mapped read-only at the image base, in
whole 4 KiB pages. Everything in those pages past `SizeOfHeaders` is zero, even
where the file holds more bytes there. A guest can read its own DOS header,
section table and data directories; it cannot write or execute them.

When startup loads an image away from its preferred base, it writes the load
base into the mapped optional header's `ImageBase` field after the relocations
have been applied, so an entry aimed at that field cannot leave any other value
there. This is Xenora's policy: the PE specification defines `ImageBase` as the
preferred base, and the behaviour has not been compared with Windows.

The load is refused with `PeError::InvalidHeaderSize` when `SizeOfHeaders` is
zero, ends before the section table does, runs past the end of the file, or its
pages would reach into a section, and when the bytes given to the loader are not
the PE32+ headers that were parsed. The page rule is stricter than the loader
was before: an image whose section alignment is below 4 KiB, with a section
that starts inside the header page, used to load and is now refused. The header
pages count toward the 256 MiB mapping budget of one image, which is checked
before anything is mapped. `ParsedPe::parse` does not make these checks, so
static inspection of a file is unchanged.

The separate explicit-module loader infrastructure can plan and map a batch of
caller-supplied in-memory PE32+ images without host file search. Batch mapping
returns half-open reservation records and also retains those complete image
spans in `GuestMemory` as lightweight ownership records. Only headers and
sections are committed; holes remain unmapped. A batch is rejected before
mutation when memory already exists anywhere in a planned span, and later
unrelated mappings or dynamic allocations cannot reuse those holes. The records
do not implement unloading,
per-section ownership or host operating-system guard pages. Batch relocation
requires exactly one reservation per input image and validates its index,
64 KiB-aligned base, `SizeOfImage` extent, entry and preferred-base metadata
and overlap shape before mutation. It then applies the existing DIR64
relocation engine at each reserved base and writes each mapped optional-header
`ImageBase` field. A DIR64 target must be continuously backed by committed
image headers or sections; a target in a `SizeOfImage` hole is refused even
if inconsistent memory state contains unrelated bytes there. Any validation or
relocation failure restores the exact pre-relocation address space, including
fixups already applied to earlier images. The implementation uses a whole
`GuestMemory` snapshot for that transaction; this is correct but deliberately
expensive and is not the final memory-ownership design. Relocation itself
performs no import or IAT write. Ordinary-IAT binding is a separate implemented
step, while delayed imports, service registration, exception-directory
registration, TLS callbacks, unloading, reference counting and module execution
remain unsupported. Before ordinary-IAT writes, the binder also requires
fixed-base images to occupy their preferred reservations and each image/base
pair to satisfy the same nonmutating mapping validation that produces legitimate
reservations.
step, while delayed imports, service registration, TLS callbacks, unloading,
reference counting and module execution remain unsupported.

Batch exception-directory registration uses the same exact-one reservation
validation. For each image it reads PE data directory 3, requires whole aligned
`RUNTIME_FUNCTION` entries in ascending order inside `SizeOfImage`, and requires
the directory, function ranges and fixed unwind-data bytes to be backed by
committed image headers or sections. Valid tables are registered in input order
for the existing x64 exception lookup path, while an absent directory is an
honest no-op. Registration writes no guest bytes; if a later image fails, the
function-table list is truncated to its original length so earlier registrations
do not remain visible. Language-specific variable-sized handler data is not fully bounded here. This
does not execute module code, change unwind semantics, implement dynamic
function-table APIs or provide unloading.

Batch TLS preparation uses the same exact-one reservation validation. For
each image it reads PE data directory 9, rebases preferred-image virtual
addresses to the reservation base, and validates the complete declared
directory, the four-byte index location, the template bytes and the callback
array including its terminator against committed image backing. Callback
targets must be inside executable committed image code, but they are only
reported; this layer never executes them. An absent directory is an honest
no-op.

The caller selects one thread's TLS pointer array by its eight-byte-aligned
base. If that array is absent it is created as bounded thread-owned memory;
if it already exists it must be writable. Zero slots are Xenora's free-slot
markers for this batch layer. Preparation never overwrites a nonzero slot and
assigns the first free slots in input order to modules that have TLS
directories. It writes each module's index, copies its template in bounded
chunks into independently owned thread-dynamic storage and leaves the declared
zero-fill bytes zero. Reports therefore distinguish no directory, prepared
storage ownership and callbacks discovered without execution. The caller must
supply the batch in dependency order; this layer treats input order as the
initialization-order contract. Dependency sorting and module initialization
execution remain separate responsibilities.

All TLS metadata is validated before mutation. A later allocation, backing or
copy failure restores the exact pre-preparation memory through the same
deliberately expensive whole-memory snapshot used by the other batch seams.
This is not a general memory transaction API. TLS callbacks, `DllMain`, thread
creation policy, dynamic TLS APIs, unloading and reference counting remain
unsupported. A directory with no template bytes and no zero-fill receives a
batch-local index but has no storage pointer with which later independent
batches could retain that slot; that edge is part of the unresolved storage
ownership design rather than silent Windows-compatible behavior.

Module initialization-order planning is also non-executing metadata. The
planner requires positional agreement between logical package inputs, parsed
explicit images and reservations. It can run before TLS preparation; when TLS
reports are supplied it validates and carries them through the same image
indexes. It rebuilds the module dependency graph from the supplied bytes and
rejects a stale or mismatched caller-supplied graph before using it. The resulting components keep
the graph's provider-before-consumer condensation order and annotate each
module with its file name, actual reserved entry-point address and TLS callback
addresses. DLL entries are distinguished as potential `DllMain` work from
non-DLL process entries; neither kind is executed. Circular strongly connected
components remain grouped without an invented member order, and incomplete
import or export table inspection is reported as ordering uncertainty because
hidden dependencies could change the correct order. Loader-lock behavior,
thread policy, initialization execution, unloading and reference counting
remain unsupported.

Package startup composes those seams for one explicit set of images.
`run_package_startup` takes positional package modules, an entry index, a
layout arena, an import registry and a step budget. It builds the dependency
graph, plans and maps every image, applies relocations, registers exception
directories, classifies and binds each import, prepares TLS, then runs TLS
callbacks and `DllMain` in provider-before-consumer component order before
the entry point. Circular components execute their members in deterministic
package-index order once all import bindings are complete. Incomplete import
or export inspection still prevents execution. Detach runs in reverse order
only for modules whose attach completed.
An export from another package image takes precedence over a same-named host
registration; a missing module or export, an unresolved API set and an
explicit stub are refused with structured per-import diagnostics before any
guest code runs. The ordinary runner exposes this as
`xenora run --pe <entry> --package <module>...`, with one bounded regular-file
snapshot per supplied image, distinct file names and the existing mapped-image
budget as the arena limit. The tested package is an original no-CRT executable
with two dependent provider DLLs built by the native ARM64 toolchain; console
compatibility and game execution are not claimed.

In both standalone and package runs, the runner checks the PE header of the
admitted root snapshot. A DLL root fails admission before any guest startup,
regardless of its file suffix.

A separate closed-world provisioned module store admits immutable PE32+ images
under bounded, printable logical names. Host callers populate it before
execution; guest strings are never converted to host paths. Admission rejects
duplicate canonical names, any name owned by a registered service module,
malformed images and the store's aggregate byte and module limits. The ordinary
runner exposes this admission as `--module <name>=<path>`: each value must name
an existing regular file and is read as a bounded snapshot. Admission alone
does not load or execute the image.

`LoadLibraryA`/`LoadLibraryW` load provisioned modules at runtime. A name
already loaded — built-in service module or earlier dynamic load — only adds a
reference and answers the same handle. Otherwise the closed-world provisioned
store is the only source: the transitive in-store dependency closure is
collected, and previously resident providers of acyclic load closures
retain their existing bases and initialization state. The fresh members are
mapped, relocated, exception-registered, IAT-bound and TLS-prepared as one memory
transaction that restores the whole `GuestMemory` snapshot on failure.
Service imports resolve through a snapshot of the registry's resolution keys
captured before the registry moved into the engine, and bind through the
shared dynamic-trampoline table; explicit stubs and service data imports are
refused before mutation. After preparation, each image registers in the
kernel32 dynamic-module catalog with its incoming references, and then the
initializers run as a bounded
callback-task sequence on the calling thread: TLS callbacks first, then
`DllMain(DLL_PROCESS_ATTACH)`, in component dependency order. A circular
component initializes its members in deterministic package-index order,
with all import bindings complete before any initializer runs. A zero `DllMain` result
fails the load with `ERROR_DLL_INIT_FAILED` and unwinds the batch completely:
modules whose own attach already completed receive their detach sequences in
reverse initialization order. The refusing module receives
`DLL_PROCESS_DETACH` first, as documented for failure-to-load. Every fresh
module then leaves the catalog, its reference traces drop and its image memory
releases. Acquired references to pre-existing providers are released without
resetting providers still owned by another root. A later load of the same name maps and
initializes a fresh copy.
The extended forms `LoadLibraryExA/W` use the same callback-driven module
lifecycle when the flags are zero. The reserved file handle must be null.
For `LOAD_LIBRARY_SEARCH_APPLICATION_DIR`, `LOAD_LIBRARY_SEARCH_SYSTEM32`
and `LOAD_LIBRARY_SEARCH_DEFAULT_DIRS`, the host can place immutable
snapshots at the corresponding synthetic application or system location using
`ProvisionedModuleStore::insert_at`. Ordinary insertion places a snapshot
in the application location. Default directories include both provisioned
locations; dynamically added user directories are unsupported. The selected
locations restrict fresh roots and their fresh dependencies. Resident
acyclic providers remain eligible under the reference rules below. Built-ins remain
available through the service registry. A catalog-only built-in that has
no live references cannot be loaded as a data view, since its executable
identity has no provisioned file snapshot. No guest request searches a host
directory.

The data-file, exclusive data-file and image-resource flags
(`LOAD_LIBRARY_AS_DATAFILE`, `LOAD_LIBRARY_AS_DATAFILE_EXCLUSIVE`,
`LOAD_LIBRARY_AS_IMAGE_RESOURCE`) reuse a counted executable module if it
is resident. Nested loads of a module that is initializing or unloading
are refused, including data modes. Otherwise each call returns its own
opaque handle with an immutable, read-only and non-executable mapping of the
authorized snapshot.
File views retain file offsets and image views expand sections to their
virtual offsets with zero-filled gaps. A combination of the image-resource
flag and either data-file flag selects image layout. All snapshots are
immutable independently of the mode; Xenora owns no live host file to lock
exclusively. These mappings neither bind imports nor run initializers and
do not enter module-name, image-range or export lookup. They retain at most
64 MiB of mapped data over 1024 simultaneous handles, and `FreeLibrary`
releases exactly the selected mapping. Mapping handles are separate from the explicitly mounted `ResourceRuntime`
resource APIs. Host file-sharing semantics remain outside this contract. The legacy
`DONT_RESOLVE_DLL_REFERENCES`, dynamic-directory, alternate-search and
trust-control flags are explicitly unsupported, and the two data-file flags
cannot be combined. This bounded behavior follows the public
[LoadLibraryEx contract](https://learn.microsoft.com/windows/win32/api/libloaderapi/nf-libloaderapi-loadlibraryexa)
and [FreeLibrary contract](https://learn.microsoft.com/windows/win32/api/libloaderapi/nf-libloaderapi-freelibrary).
`CreateToolhelp32Snapshot` captures the process, thread, module and public-heap
lists the flags request at the instant of the call, and the `Process32`,
`Thread32`, `Module32` and `Heap32List` enumerations walk that frozen copy with
the exact x64 structure sizes. `Toolhelp32ReadProcessMemory`, `Heap32First` and
`Heap32Next` read live state instead, as documented. The typed `psapi.dll`
surface and its `kernel32.dll!K32` mirrors answer the same synthetic process:
process and module enumeration, module names and information, NT device paths
for images and live file views, derived memory and performance counters,
per-address working-set protection and the truthful empty kernel-driver and
page-file lists. See
[Toolhelp32 snapshots and PSAPI process inspection](runtime/psapi-toolhelp32.md).

`GetProcAddress` answers direct guest addresses for dynamic-module exports.
Every scheduled worker reserves a static TLS pointer array, even before the
process has loaded any TLS-bearing DLL. Runtime module preparation chooses
indexes free in all live arrays and initializes independent template storage
for the calling thread and every other live thread before process attach.
Workers created after publication replicate the same module templates.
An unload or failed attach withdraws the template and releases the module's
owned slot and storage on every remaining thread; thread exit releases that
thread's storage. A later load may reuse a released TLS index. Initial package
TLS preparation and the guest dynamic `TlsAlloc` service have separate
ownership contracts.
Scheduled provisioning sends DLL thread notifications in the actual guest
thread context. A worker created after a provisioned runtime DLL has
initialized is notified before its start routine (`DLL_THREAD_ATTACH`, reason
2). A normal return or `ExitThread` notifies every currently initialized
runtime DLL (`DLL_THREAD_DETACH`, reason 3), including a thread that existed
before the load. `TerminateThread` sends no detach; unloading sends only
process detach. TLS callbacks precede DllMain and callback return values
are ignored. Xenora visits modules in completed initialization order for attach
and the reverse for detach. A callback sequence retains its DLLs and runs
exclusively in scheduler turns with the normal instruction budget. New
LoadLibrary, LoadLibraryEx and FreeLibrary calls during this sequence fail with
`ERROR_NOT_SUPPORTED`; a sequence that would start during an unfinished
process initialization or unload stops with a service ABI fault. A callback
that blocks or recursively calls ExitThread likewise faults. A budget stop
during the main thread notification retains the callback frame and its
exclusive lifetime state for a matching CPU continuation. This bounded model covers
provisioned runtime DLLs. The startup package's thread notifications and
DisableThreadLibraryCalls are outside this path.
[Microsoft documents the reason codes and Windows lifecycle](https://learn.microsoft.com/en-us/windows/win32/dlls/dllmain).
`FreeLibrary` unloads a dynamically loaded module when its count reaches
zero and it is neither pinned nor resident. The module's detach sequence
runs first on the calling thread: its TLS callbacks and then its `DllMain`,
each with the detach reason, their return values ignored as on Windows. Only
when the sequence completes does the teardown run — the catalog entry is
removed and the image memory releases together with the retained reservation
span and the image's function table. Batch modules carry no
process-resident pin. An explicit load owns one reference and each fresh
consumer owns one reference to every direct provisioned dependency. Freeing
a consumer releases its outgoing references after its detach callbacks finish.
A provider shared by independent consumers stays resident until its last
reference is released, including any explicit load or pin. Its direct
providers retain their references until it unloads. An import through a
forwarded export retains both the forwarding module and the terminal
provider for the lifetime of the importing consumer. Nested service calls
from inside TLS callbacks and `DllMain` can execute an independent nested
load or unload to completion before the calling callback resumes. This is a
Xenora synthetic nesting contract. Microsoft advises against those calls
inside `DllMain`. A nested operation that tries to acquire or release an
owning reference to a module still initializing or unloading is refused.
True loader-lock serialization remains outside this bounded cooperative
executor. Circular load closures retain the root-owned batch model: all
members must be fresh; sharing a resident provider in such a closure, or
sharing any non-root member of an existing cyclic batch, is refused before
mutation. The root detaches and releases first, then its remaining batch
members in reverse registration order. Non-root members refuse `LoadLibrary`
and its Ex forms, counting or pinning via `GetModuleHandleEx`, and direct
`FreeLibrary`. Noncounting queries remain available. Reacquiring the root
holds the whole batch until its last reference is released. Cross-cycle
detach calls remain outside the verified scope.
`ExitProcess` and a returning executable entry stop other
scheduled threads and call the completed runtime images in reverse
initialization completion order. This deterministic Xenora order includes
pinned modules and shared providers. An image whose own initialization has not
completed or whose unload is already in progress receives no additional process
detach. A completed dependency still in an initializing batch remains eligible.
The TLS callbacks then `DllMain` order within each image is Xenora's deterministic
policy. Each receives `DLL_PROCESS_DETACH`. The TLS reserved argument is zero
as specified by PE/COFF, while `DllMain` receives a nonnull termination
argument. During detach, loaded modules remain visible and callable while all
new owning loads, pins and releases are refused. Completed shutdown releases
the runtime ownership set (including unfinished loads, references, pins and TLS
storage and nonexecuting module views), signals the calling thread with the first requested status and closes
process service state. The scheduler later reclaims an exiting worker's active
stack, while retaining main startup memory for inspection.
`TerminateProcess` on the current-process pseudo-handle and recursive calls to
these Win32 exit services during detach release that ownership without further
notifications. The first-status guarantee applies to these explicit Win32 paths
and a returning entry. Shutdown callbacks consume the existing guest instruction
budget. A callback fault or deadlock is reported by the execution engine and
can leave normal shutdown incomplete. In the explicit ExitProcess fixture,
an unhandled `RaiseException` inside detach reports `ProcessExit` with the
exception code, leaves `exit_status`
uncommitted and can retain handles and runtime ownership. CRT shutdown inside
detach can close the handles and commit the reserved status without completing
the runtime DLL cleanup. Static package and CRT shutdown remain separate.
Stock delay-load helper compatibility is partially verified. The Windows
resolver exports are implemented (see "Delay-load resolution" below), and
Xenora binds `DelayLoadFailureHook` from
`api-ms-win-core-delayload-l1-1-0.dll`, `api-ms-win-core-delayload-l1-1-1.dll`,
`kernel32.dll` and `kernelbase.dll`, and raises the documented `VcppException`
when it is called. An original image linked with `/delayload` now starts, a
guest `__except` filter receives and validates the documented code and
`DelayLoadInfo`, and an unhandled raise ends the process with `0xC06D007E`.
The MSVC `__delayLoadHelper2` from `delayimp.lib` itself has not been run; the
fixture links its own helper with the documented calling convention.
`DONT_RESOLVE_DLL_REFERENCES` remains unsupported. `prepare_runtime_load` remains the crate-internal
non-executing preparation seam the service builds on. It takes logical roots, collects
their in-package transitive dependencies, including circular components. It uses the existing layout planner with caller-supplied
occupied ranges, then composes batch mapping, relocation, exception-directory
registration, transactional IAT writing and TLS preparation. Service registry
keys are resolved first; provisioned images cannot claim a service module name,
and package exports resolve forwarded requests inside the selected dependency
closure. All imports are inspected before the first write, an explicit stub is
refused, and any failure after mapping restores the caller's whole
`GuestMemory` snapshot. Success returns reservations, per-stage reports and
IAT diagnostics but runs no guest code: TLS callbacks are discovered only, and
initialization, unloading and reference counting remain later lifecycle work.
Preparation does not itself admit the images to the kernel32 dynamic-module
catalog; that metadata registration is a separate crate-internal hook for the
later guest-visible load integration.

The original fixture in `fixtures/pe/loadlib` verifies this path end to end. Its no-CRT consumer
imports only `LoadLibraryA`, `GetProcAddress`, `FreeLibrary` and `ExitProcess`,
loads logical module `xenora_loadlib.dll`, resolves one function and three
initialization-evidence exports by name, calls the function indirectly and exits
with status 70 only when the expected values are present. The provider's TLS
callback and `DllMain` write distinct markers. Two control images keep the same
embedded logical module name: one omits the function export and one refuses
`DLL_PROCESS_ATTACH`. The fixture build is reproducible with the native ARM64
LLVM toolchain. No initializer execution, registry publication, reference
counting, unloading or end-to-end dynamic loading is implied.

### Delay-load resolution (#2871)

`kernel32.dll` exports `ResolveDelayLoadedAPI` and `ResolveDelayLoadsFromDll`,
also reachable through `kernelbase.dll` and
`api-ms-win-core-delayload-l1-1-1.dll`. Microsoft's API-set data lists both as
exports of the l1-1-1 set; the `api-ms-win-core-delayload-l1-1-0.dll` contract
lists `DelayLoadFailureHook` and neither resolve function, so Xenora does not
register the resolve functions there. The resolver reads the importing image's
mapped headers back from guest memory, accepts only descriptors inside the
declared delay-load directory with the documented `RvaBased` attribute, and
binds only thunks that fall on an eight-byte slot of the descriptor's delayed
import address table and have a nonzero name-table entry.

`ResolveDelayLoadedAPI` reads its fifth argument (`ThunkAddress`) and the
reserved sixth (`Flags`) from the caller's Win64 stack slots, as the documented
six-argument signature requires; a nonzero `Flags` answers null with
`ERROR_INVALID_PARAMETER`. Resolution follows the same path as
`GetProcAddress`: host services and their API-set aliases produce service
trampolines, including a registered service DLL that has no image handle
(`xaudio2_9.dll` and `advapi32.dll`, for example, resolve to the same
trampoline a static import would use; such a DLL has no `GetModuleHandle`
image handle); loaded guest modules resolve directly;
guest forwarders are followed, including one that names a handle-less host
service DLL; and an unloaded module named by the closed-world provisioned
store is loaded through the `LoadLibrary` sequence (mapping, relocation,
import binding, static TLS preparation, TLS callbacks, `DllMain`) before the
first export lookup. The resolved address is written into the
delayed import address table slot and returned.

A load or procedure failure records the loader error it observed
(`ERROR_MOD_NOT_FOUND`, `ERROR_DLL_INIT_FAILED`, `ERROR_NOT_SUPPORTED` or
`ERROR_PROC_NOT_FOUND`), then calls the caller's DLL failure hook with the
documented `dliFailLoadLib` or `dliFailGetProc` notification and a 72-byte
`DELAYLOAD_INFO` allocated from the guest process heap: size, descriptor,
thunk address, target DLL name, name-or-ordinal descriptor, module base and
last error. A hook that returns a module handle continues resolution; a hook
that returns zero, or an invocation without a hook, falls through to the
caller's system failure routine with the DLL name and procedure name. When
neither hook answers, the resolver returns zero and leaves the slot unchanged.
The resolver itself never raises: the documented helper raises through
`DelayLoadFailureHook`, which Xenora exports separately. A caller may pass that
export as the system failure hook, as the Microsoft helper does; the raise then
starts inside the resolver's service callback and unwinds to the guest scope
that called the delay-loaded procedure. The raise uses flags zero; the public pages do not
state the Microsoft helper's own flags, so this is Xenora's choice rather than
a documented parity claim. A filter that answers `EXCEPTION_CONTINUE_EXECUTION`
therefore resumes at the callback sentinel and is not a supported continuation;
the documented uses answer `EXCEPTION_EXECUTE_HANDLER` or continue the search.
A host-service data cell is refused rather than bound to its cell provider; a
guest image's data export is not distinguished from code and would be bound to
its address.

`DelayLoadFailureHook` is registered for `kernel32.dll` and aliased from
`kernelbase.dll`, `api-ms-win-core-delayload-l1-1-0.dll` and
`api-ms-win-core-delayload-l1-1-1.dll`. Microsoft's export list also names
the OneCore `mincoredload.dll` and `minkernelbase.dll`, which Xenora does not
register for any API. The hook never returns: it raises
`VcppException(ERROR_SEVERITY_ERROR, ERROR_MOD_NOT_FOUND)` (`0xC06D007E`) with
a 72-byte `DelayLoadInfo` in `ExceptionInformation[0]`. The record's DLL and
procedure names are the two arguments the hook received, `fImportByName` is
true and the last error is `ERROR_MOD_NOT_FOUND`; the descriptor, thunk,
module base and resolved procedure are zero because the documented hook
signature carries none of them. The record occupies the exception record's
unused parameter slots, so it stays valid for the whole handler search and
unwind and needs no guest allocation. Xenora does not distinguish a failed
`GetProcAddress` here: Microsoft assigns `ERROR_PROC_NOT_FOUND` to the helper,
and a by-ordinal thunk's ordinal travels through the same procedure-name
argument.

`ResolveDelayLoadsFromDll` resolves every delayed import the parent image lists
for one DLL. It answers `STATUS_SUCCESS`, `STATUS_DLL_NOT_FOUND` when no
descriptor names the DLL or the module cannot be loaded, and
`STATUS_PROCEDURE_NOT_FOUND` when a listed export is missing, and
`STATUS_DLL_INIT_FAILED` when a loaded initializer refuses. A batch whose
export lookup fails leaves every slot unchanged; a guest write fault stops at
the faulting slot after the earlier slots were written. The reserved `Flags`
argument must be zero (`STATUS_INVALID_PARAMETER` otherwise).

Local evidence: `cargo test -p xenora-loader` drives both exports against the
original `fixtures/pe/delay-imports.exe` image for a named host service, a
host service DLL outside `kernel32`, an API-set alias, a `GetProcAddress`
forwarder to a handle-less host service DLL (the shared resolution path), the
generated six-argument adapter with stack arguments 5 and 6, two-entry
batches, both failure notifications, the system routine, a hook-supplied
module, an ordinal failure, a fresh load of the compiler-linked
`fixtures/pe/delay-runtime/xenora_delay.dll` driven through its initializer
callback, a batch fresh load, a refusing initializer reported as a load
failure for both entries, a batch with a missing export and no partial writes,
a malformed short optional header, malformed parameters, and the documented
export placement. `crates/cli/tests/delay_failure_hook.rs` runs the original
`fixtures/pe/delay-failure-hook` images through the CLI: the caught variant
checks the exception code, its single information slot and every
`DelayLoadInfo` field in a guest `__except` filter, and the unhandled variant
ends the guest with `0xC06D007E`. Not covered: the
stock MSVC `__delayLoadHelper2` path end to end, guest execution of the newly
loaded image's initializer by this resolver (the unit tests answer the
callback directly; the CLI delay-runtime fixture executes the same provider's
`DllMain` through `LoadLibraryA`), the notify notifications the image's own
helper raises around the call, unloading a delay-loaded DLL, and any Windows
or Xbox comparison. Independent acceptance is pending.

`xenora probe --mode static` inventories ordinary and delay-loaded PE imports
without guest execution. Without `--report` it writes to `diagnostics/probe`,
where `xenora imports sync` also looks. `missing_imports.csv` lists unresolved ordinary keys
with their import address table relative virtual addresses. The full inventory,
`imports.csv`, marks each entry `ordinary` or `delayed` in its `import_table`
column and records whether each key is registered, its implementation
status, and the canonical module behind API-set aliases. Modules and services
loaded by other means at run time require separate analysis. The coverage matrix
groups unresolved ordinary imports by shared startup prerequisites. Static
imports do not reveal call order. The JSON report counts import slots, DLL and
symbol keys, distinct names with DLL-scoped ordinals, and canonical registered
handlers separately. The unresolved total includes explicitly tracked
unsupported APIs and other missing handlers. Existing stubs remain visible in
the full inventory.

Delay-loaded imports come from the PE32+ delay-load directory, data directory
13 in Microsoft's PE format. The probe reports each one with its DLL, symbol or
ordinal, and slot in the delay import address table, after the ordinary rows.
Static inspection does not resolve them: the PE format leaves that to a
delay-load helper, and the probe stays read-only even though the runtime now
supplies the Windows resolver exports. The totals above and
`missing_imports.csv` therefore cover ordinary imports only, and the JSON
report counts delayed slots and DLLs in
`delayed_imports` and `delayed_imported_dlls_count`. `xenora imports sync`
leaves delayed rows out of its backlog for the same reason.

The probe reads only descriptors that lie wholly inside the directory's
declared size, and expects that size to hold the empty descriptor that ends the
table. It reads descriptors whose `RvaBased` attribute is set, and requires each
one's DLL name, import address table and import name table to be present and to
start in section data. A table that breaks one of these rules, sets a reserved
attribute bit, is truncated, or uses the earlier virtual-address descriptor form
is reported in `delay_import_error` and in the Markdown report, together with
the entries read before it.

### Static compatibility reports (#410)

`xenora inspect <path> --format compat-json` and the additive C function
`xenora_compat_report_executable` produce one versioned JSON object with
`schema_version: 1`. The interface is versioned additively: it reuses the
existing `ProbeReport`, `ParsedPe`, import table and coverage labels, starts no
second PE parser, and changes neither the text `xenora inspect` output nor the
existing Swift ABI. The native app decodes the same JSON, presents the same
counts and findings, and can copy or export the object. No output includes the
supplied absolute path by default.

The accepted record carries the file size and SHA-256, PE metadata, sections,
strict `ParsedPe::parse` validation, independent ordinary and delayed import
counts, import-table truncation flags, relocation types, TLS callback count and
bounded decoder counts. Ordinary and delayed totals stay apart; name and
ordinal counts and the `implemented`, `partial`, `stub`, `missing` and
`unsupported` coverage labels are distinct. A strict-loader veto is a blocking
finding even while the read-only inventory remains available. Every finding is
labelled a static potential blocker, including the first unsupported decode
record: that record is not an observed execution order or the first runtime
failure. A rejected file produces a schema-v1 JSON record with status
`rejected`, not a bare error string.

The golden files `fixtures/golden/compat-report-delay-imports.json` and
`fixtures/golden/compat-report-rejected.json` pin the schema. The original
`fixtures/pe/delay-imports.exe` witness checks AMD64 metadata, strict rejection
of a truncated image, two ordinary and three delayed slots, named and ordinal
imports and missing coverage. An original compiler-built fixture checks a
static first-unsupported decode finding; a coverage record checks the five
status labels. These are read-only static facts, not compatibility percentages,
game execution or independent acceptance.

### Runtime-observed session compatibility reports (#1569)

`xenora run ... --startup-report` also writes one line prefixed
`xenora-session-compat ` immediately before the existing final
`xenora-startup ` record. `xenora_xtre::StartupReport::compatibility_report_json`
uses the same schema from milestones the host already recorded. The additive
schema is version 1 and carries `status` (`completed`, `failed` or `partial`),
`scope: runtime_observed`, the originating `source`, `protocol`, nine ordered
stage categories, an outcome and the open runtime-handle count. The categories
are runtime initialization, image admission, image mapping, relocation, import
binding, CPU execution, graphics submission, frame presentation and session
shutdown. Stage states are `observed_completed`, `observed_incomplete`,
`not_observed` and `unsupported`; `not_observed` is not success. The CLI worker
marks its absent graphics and presentation paths unsupported, while XTRE marks
frame presentation unsupported even when a graphics backend was prepared,
because preparing a backend is not evidence of a presented frame.

The native app decodes the session line only after it has consumed and validated
the following startup record. It accepts a record only when the schema, source
scope, complete protocol, worker exit status and guest exit status agree with
that startup record; an invalid or guest-written line stays in the visible
standard-error text and is not displayed as a compatibility report. The app
presents a bounded, selectable text summary with no host path. The public C
header declares `XENORA_SESSION_COMPAT_REPORT_SCHEMA_VERSION` so native callers
can check the same version.

The goldens `fixtures/golden/session-compat-cli-guest-exit.json`,
`fixtures/golden/session-compat-partial.json` and
`fixtures/golden/session-compat-rejected.json` pin accepted, partial and
rejected records. Focused CLI, loader, XTRE and app tests cover emission order,
stage classification and rejection of altered schema, worker status, guest
status and stage names. These are observations from synthetic sessions only. A
report does not inspect or execute a supplied file, does not use an external
binary as an oracle, and makes no Xbox hardware, commercial-title, window
presentation or independent-acceptance claim.

### Microsoft atomic-wait deadlines (#1163)

`msvcp140_atomic_wait.dll` exposes deadline creation and remaining-time
helpers backed by the guest monotonic clock. Infinite deadlines retain their
sentinel, elapsed deadlines return zero, and finite wait intervals are capped
at ten days. The behavior is derived from the public [Microsoft STL source](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/src/atomic_wait.cpp)
(copyright Microsoft Corporation, Apache-2.0 WITH LLVM-exception). Atomic
waiting, notification and scheduling are not provided by these helpers.

### Microsoft codecvt locale-ID data (#1163)

The four `msvcp140_codecvt_ids.dll` UTF conversion facet ID exports each
bind to a distinct, zero-initialized eight-byte guest cell. This supports the
initial data objects only: lazy locale ID assignment, facet construction and
character conversion remain unsupported. The layout and initial value come
from the public Microsoft STL [locale header](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/xlocale)
and [codecvt ID definitions](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/src/ulocale.cpp),
copyright Microsoft Corporation, Apache-2.0 WITH LLVM-exception. The
independently authored PE verifies storage identity and initialization only.

### Microsoft runtime memory exports (#1163)

`vcruntime140.dll` resolves `memcpy`, `memmove`, `memset`, `memcmp` and
`memchr` to the existing UCRT guest-memory services. They retain the same
bounds and fault behavior. The original MSVC-ABI guest fixture exercises
copying, overlap, filling, comparison, searching and zero-length comparison;
it is not evidence for the rest of VCRUNTIME or for Xbox execution.

### Microsoft x64 nonlocal C jumps (#1409)

`vcruntime140.dll` resolves `__intrinsic_setjmp` and `longjmp` for callers
using the AMD64 null-frame mode. The first return saves the 256-byte jump
buffer and returns zero. `longjmp` restores the resume stack and instruction
pointers, the nonvolatile general and XMM registers, and the floating-point
control words. It returns to the saved call with the requested integer,
using one for a requested zero. Both entry points stop with the guest
unwind failure if given a nonzero frame. Unwind handlers, C++ destructors
and `__finally` callbacks remain outside this subset.
[Microsoft x64 calling convention](https://learn.microsoft.com/en-us/cpp/build/x64-calling-convention?view=msvc-170#setjmplongjmp),
[MinGW-w64 AMD64 declaration and null-frame caller](https://github.com/mingw-w64/mingw-w64/blob/7dceb7d776de714a76e7b45d66cb916a8aa8b85f/mingw-w64-headers/crt/setjmp.h#L134-L175),
and [pinned VCRUNTIME140 exports](https://github.com/mingw-w64/mingw-w64/blob/7dceb7d776de714a76e7b45d66cb916a8aa8b85f/mingw-w64-crt/lib-common/vcruntime140-common.def.in).

### UCRT standard-stream buffer fields (#1163)

`_get_stream_buffer_pointers` resolves for the three standard UCRT streams.
It returns guest addresses of their current pointer, base pointer and count
fields in the requested output order; null output arguments are allowed.
A null stream returns `EINVAL`, and unknown or nonstandard streams stop with
the runtime-limit fault. Standard streams are modeled as unbuffered: their
base and current pointer reference their own two-byte guest storage and their
available count is zero. `fputc` and `fflush` retain the existing immediate
output behavior. Guest-controlled buffering, streams opened by `fopen`, and a
complete UCRT `FILE` implementation are not supported by this interface.

The declaration is in the public Windows SDK `stdio.h`; Microsoft classifies
this as an [internal CRT function](https://learn.microsoft.com/en-us/cpp/c-runtime-library/internal-crt-globals-and-functions).
The initial unbuffered pointer arrangement was checked against Windows SDK
10.0.22621.0 UCRT source. Original guest fixtures cover stable field addresses,
ordinary output, optional parameters, null input and invalid addresses.

### Microsoft-header iostream workload (#1163)

`fixtures/pe/msvc-iostream.cpp` is an original program that uses the actual
Microsoft STL headers and calls `std::cout.write`, `flush`, and `good` before
leaving its `ios_base::Init` scope. `fixtures/pe/build-msvc-iostream.sh` builds
it using local header paths supplied in `MS_STL_INCLUDE`, `MSVC_INCLUDE` and
`WINDOWS_SDK_INCLUDE`, and writes the executable under ignored `artifacts/`.
One local build used Microsoft STL commit `0cabaf3c7e0a73fe3040aabce40cd8833e80392b`,
VC headers 14.44.35207 and Windows SDK 10.0.22621.0. The Microsoft STL headers
are copyright Microsoft Corporation and licensed Apache-2.0 WITH LLVM-exception;
no vendor headers or redistributable binaries are included in this fixture.

In that local build, six of seven imports resolve to standard services; the `cout` object remains
unresolved. This is import resolution only, not successful execution. A
separate local run with Microsoft redistributable DLLs supplied as guest
modules stopped before execution with 76 required imports unresolved. A
separate original freestanding guest uses the same decorated exports, including
the `cout` data import, and executes the bounded slice described below. It does
not make the Microsoft-header fixture executable. No complete C++ stream
execution or cleanup is claimed.

### Static import census scope (#1163)

The historical probe input `artifacts/msvc-dll-probe/imports.csv` records the
static imports of one original Microsoft-header guest module, not a whole
redistributable package. Re-running the classifier against fresh `origin/main`
revision `bdedc62d309b0ee78ad0619c6eaad9f192d1ac94` found 198 distinct wanted
imports: 27 implemented, 95 partial and 76 missing. The missing set has 51
C/C++ CRT Runtime names and 25 `KERNEL32.dll` names. The latter cover
threadpool objects, pointer encoding, processor and stack diagnostics, file
information, locale and string conversion, temporary paths, callback
lifetime, and one unhandled-exception filter.

The number 76 is a single-module static census. It is not a reproduction of,
nor directly comparable with, the historical multi-module package preflight
counts of 75, 76, 77 or 83 recorded in separate local notes. No authorized
Microsoft redistributable DLLs or original package executable were available
for a fresh package preflight, so that question remains unresolved; no
Microsoft binary was added to the repository. Reports regenerated from the
CSV are import-classification evidence only. They do not show that any
redistributable DLL loads or executes, and they do not validate the fidelity
of any service.

### Microsoft ostream write and flush (#1163)

The narrow `basic_ostream::write` and `flush` exports support a guest-provided
x64 stream object with a guest stream buffer. They call the buffer lock,
`xsputn` or `sync`, and unlock virtual functions through the guest callback
boundary. Short writes and sync failure set `badbit`. A tied stream,
unit-buffered sentry, or exception requiring C++ unwinding stops explicitly;
these paths are not silently reported as successful. The documented method
behavior follows the public [Microsoft STL ostream implementation](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/__msvc_ostream.hpp)
and [stream buffer header](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/streambuf),
copyright Microsoft Corporation, Apache-2.0 WITH LLVM-exception. The vtable
slots and virtual-base layout were inspected using Clang with those headers.
The original synthetic-layout guests test callbacks, failure state and refusal
paths with a guest-provided stream object. The bounded `std::cout` object below
uses the CRT stream directly; neither validates general iostream ABI.

### Microsoft wide formatted ostream insertion (#2036)

The standard registry also binds the thirteen public Microsoft x64
`basic_ostream<wchar_t, char_traits<wchar_t>>` formatted `operator<<` exports
for the integral, floating-point and pointer value families. They share the
narrow formatting implementation's guest `ios_base` flags, precision, width,
fill and stream-buffer put area. The wide specialization reads the two-byte
fill member and writes every fill, sign, prefix and digit unit as UTF-16 code
units. Formatting follows the public Microsoft STL
[ostream](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/__msvc_ostream.hpp)
and [ios](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/ios)
sources at the pinned commit, copyright Microsoft Corporation, Apache-2.0 WITH
LLVM-exception.

These entries remain `Partial`: they format directly into the guest put area
and set `badbit` on a short write, but they do not implement sentry or
unit-buffer construction, virtual overflow through `sputc`, tied-stream
flushing, locale-dependent grouping or C++ exception unwinding. Those cases
are not silently reported as successful. An original compiled guest declares
the stream layout without vendor headers or binaries and checks the exact
decorated imports, two-byte fill and digits, width reset and UTF-16 output;
service unit tests cover both specializations, buffer exhaustion and the
reported status. This is local Apple Silicon evidence only: no Microsoft
headers or binaries, Windows or Xbox execution, game execution or independent
acceptance is claimed.

### Microsoft locale facet primitives (#1163)

The Microsoft x64 `locale::facet` increment and decrement exports update the
32-bit guest reference count at offset 8; decrement returns the facet when
the new count is zero, leaving destruction to its caller. The narrow
`ctype<char>::do_widen` scalar export preserves the input byte. These partial
primitives do not construct locale or facet objects or run destructors. Their
semantics follow the public [Microsoft STL locale header](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/xlocale),
copyright Microsoft Corporation, Apache-2.0 WITH LLVM-exception. A locally
compiled synthetic-layout guest tests the primitives; independent acceptance
and a Microsoft-header locale lifecycle fixture remain outstanding.

### Microsoft stream state queries (#1163)

The x64 `ios_base` exports `rdstate`, `good`, `eof`, `fail` and `bad` read
the 32-bit state field at offset 16 of the guest `ios_base` subobject. Bit
meanings follow the public Microsoft STL [xiosbase header](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/xiosbase);
its x64 layout was inspected using Clang with Microsoft headers. Synthetic
guest tests exercise the bits and an overflowing pointer. The accessors read
the bounded synthetic `std::cout` object below as well as guest-provided state;
they do not construct general streams, validate object type, or provide C++
unwinding.

 ### Microsoft `basic_ios<char>` lifecycle (#1294)

 `msvcp140.dll` now resolves the exact protected x64 `basic_ios<char>`
 constructor, `init(streambuf*, bool)` and virtual destructor, plus the
 `ios_base` constructor and destructor. The supported contract follows the
 pinned public [Microsoft STL ios](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/ios)
 and [xiosbase](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/xiosbase)
 sources. The constructor applies the public member initializers to every field
 after the guest-owned virtual-table word. `init` sets format flags to
 `skipws | dec`, precision to six, width and exception mask to zero, fill to the
 synthetic C-locale space, stores the caller's stream buffer, allocates the
 public one-pointer `std::locale` object, and sets `badbit` for a null buffer.
 Destruction frees that locale object and releases the runtime-owned sparse
 `iword`/`pword` nodes of the object; a standard-stream slot, a foreign or
 corrupted array chain or a callback list is refused instead of silently
 skipped. Standard-stream registration remains the separate `ios_base::Init`
 and synthetic `std::cout`/`std::clog` boundary.

 The `_Ploc` member holds an opaque nonzero token; it is not a claimed
 Microsoft `_Locimp` layout and no service dereferences it. Every handler
 reads only its Microsoft x64 argument registers and guest memory, leaving CPU
 registers unchanged. Original freestanding guests build with local ARM64
 Clang and `lld-link`, declare only these imports and check construction, both
 buffer forms, state queries, destruction, locale release and storage reuse.
 Controls cover an invalid object pointer, `init(..., true)` and a nonempty
 callback list. A separate compiler-built package constructs and initializes
 in one DLL, then reads state and destroys in another. This is local evidence
 for the narrow nonstandard lifecycle only: no Microsoft headers or binaries,
 wide streams, `cerr`, callback invocation, full locale semantics, C++
 exception unwinding, Xbox execution or independent acceptance is claimed.
 Sparse array access and release are the separate boundary below.

### Microsoft `basic_istream<char>` construction (#1582)

`msvcp140.dll` resolves the exact public x64 standalone narrow
[`basic_istream<char>(basic_streambuf<char>*, bool)`](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/istream)
constructor and virtual destructor. The pinned public Microsoft STL source
defines the constructor as a zeroed `_Chcount` followed by one
`basic_ios::init(buffer, isstd)` call through the single virtual base. The
standalone layout places `_Chcount` at 8 and that virtual `basic_ios` base at
16, unlike `basic_iostream`, whose second base and vtordisp word live before
offset 32. Xenora zeroes only `_Chcount`, initializes the virtual base through
the existing bounded `basic_ios::init`, and leaves the guest-owned vbtable and
virtual-base vtable words unchanged. Destruction releases the synthetic locale
allocated by `init` and the runtime-owned sparse nodes; a standard-stream
slot, a foreign or corrupted array chain or a callback list is refused rather
than silently skipped.

Original freestanding guests compiled for the Microsoft x64 ABI verify both a
present and a null stream buffer, `_Chcount`, every initialized field, storage
reuse, locale ownership, invalid object pointers and the two refusal paths.
The service-level witness checks Win64 nonvolatile-register preservation. This
is local evidence for the standalone narrow constructor and destructor only:
no Microsoft headers or binaries, wide streams, stream operations, full locale
semantics, C++ unwinding, Xbox execution or independent acceptance is claimed.

### Microsoft `basic_iostream<char>` construction (#1533)

`msvcp140.dll` resolves the exact public x64 `basic_iostream<char>` constructor
taking a `basic_streambuf<char>*` and its virtual destructor. The pinned public
[Microsoft STL istream header](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/istream)
defines the constructor as `basic_istream(buffer, false)` followed by an
uninitialized `basic_ostream` base. Xenora therefore zeroes `_Chcount`, calls
the already bounded `basic_ios::init(buffer, false)` once through the single
virtual base, and leaves the guest-owned virtual-table, vbtable and vtordisp
words unchanged. Destruction releases the synthetic locale allocated by
`init` and the runtime-owned sparse nodes; a standard-stream slot, a foreign
or corrupted array chain or a callback list is refused.

Original freestanding guests compiled for the Microsoft x64 ABI verify both a
present and a null stream buffer, `_Chcount`, every initialized field, storage
reuse, locale ownership, invalid object pointers and the two refusal paths.
The service-level witness checks Win64 nonvolatile-register preservation. This
is local evidence for the narrow constructor and destructor only: no Microsoft
headers or binaries, wide streams, stream operations, full locale semantics,
C++ unwinding, Xbox execution or independent acceptance is claimed.

### Microsoft `basic_iostream<wchar_t>` construction (#1539)

`msvcp140.dll` also resolves the exact public x64 `basic_iostream<wchar_t>`
constructor taking a `basic_streambuf<wchar_t>*` and its virtual destructor.
The element type changes the decorated symbols and the two-byte Windows
`wchar_t` fill member, not the documented x64 offsets shared with the narrow
form. Xenora zeroes the character count, initializes the single virtual
`basic_ios` subobject once, leaves guest-owned virtual-table, vbtable and
vtordisp words unchanged, and releases the synthetic locale and runtime-owned
sparse nodes on destruction. Standard-stream slots, callbacks and foreign or
corrupted array chains stay explicit refusals.

Original ARM64-built guests compiled for the Microsoft x64 ABI verify both a
present and a null stream buffer, every initialized field, storage reuse,
locale ownership, invalid object pointers and the two refusal paths. The
service-level witness checks Win64 nonvolatile-register preservation and that
only the two-byte fill member is written; its six trailing padding bytes remain
guest owned. This is local evidence for the wide constructor and destructor
only: no wide stream insertion or extraction, Microsoft headers or binaries,
locale facets, C++ unwinding, Xbox execution or independent acceptance is
claimed.

### Microsoft `basic_ostream<char>` construction and destruction (#1377)

`msvcp140.dll` resolves the exact public x64 narrow
[`basic_ostream<char>(basic_streambuf<char>*, bool)`](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/__msvc_ostream.hpp)
constructor, its virtual destructor, the compiler-generated virtual-base
destructor (`??_D`) and the class's vbtable data import (`??_8`). The pinned
public source declares `basic_ostream` with a virtual `basic_ios` base and no
data members of its own, defines the constructor as one
`basic_ios::init(buffer, isstd)` call, and defines the destructor as empty.
The complete x64 object is therefore a vbtable pointer at 0 and the virtual
base at 8, 104 bytes in all.

Unlike the guest-owned table words of the input-stream services above, these
services follow what a compiled caller expects, as clang's
`x86_64-pc-windows-msvc` target emits it for original callers:

- The constructor receives a hidden fourth argument (R9D). When it is nonzero
  the constructor builds the most derived object, so it stores the shared
  vbtable `{0, 8}` and the virtual base's virtual-table pointer itself. When it
  is zero, a derived class has already built the virtual base; the base is
  found through the derived class's vbtable and only its virtual-table word is
  set, before the derived constructor replaces it. Only the low byte of the
  `bool` and the low 32 bits of the hidden flag are read.
- `~basic_ostream` receives `this` at the virtual base, as every virtual
  destructor of this class does, and only restores its virtual-table word.
  `??_D` takes the complete object and destroys the virtual base, which releases
  the locale `init` allocated.
- The synthesized virtual table has one slot, the deleting destructor reached
  by `delete` and by explicit destructor calls. Flag 0 destroys in place and
  flag 1 also releases the CRT heap block, as the runtime's own `operator
  delete` would. The slot lives in the Xenora-private
  `xenora_msvcp140_vtables.dll` module because callers never import it by name.

Standard-stream registration (`isstd == true`), array deletion and other
deleting-destructor flags, callbacks and foreign or corrupted sparse chains
stop the guest before any mutation. The tables live in guest heap memory, and the type-information
word before the virtual table is zero, so `typeid` and `dynamic_cast` on these
objects are unsupported.

Original C++ guests declare the stream classes without member bodies, so the
compiler itself chooses every runtime call. Builds at -O1 and -O0 cover the
locally emitted and the imported virtual-base destructor. They check every
initialized word, the vbtable data import, `write` and `flush` through the
stream-buffer services, automatic, heap, placement and derived objects, virtual
deletion through `basic_ostream*` and `ios_base*`, storage reuse, locale and
storage release, and a package where one DLL constructs the stream and another
writes through it and deletes it. Raw controls cover memory faults and each
refusal, and the service-level witness checks Win64 nonvolatile-register
preservation. This is local evidence on Apple Silicon for the narrow
constructor and destructors only: no Microsoft headers or binaries, MSVC-built
callers, wide output streams, formatted insertion, C++ unwinding, Xbox
execution or independent acceptance is claimed.

### Microsoft `ios_base` `xalloc` and sparse `iword`/`pword` storage (#1670)

`msvcp140.dll` resolves the exact Microsoft x64 `ios_base::xalloc`, `iword`
and `pword` entries, the private `_Findarr` entry and the exported `_Index`
data cell for initialized tracked streams. The pinned public Microsoft STL
[xiosbase header](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/xiosbase)
and [ios.cpp](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/src/ios.cpp)
define the contract: `xalloc` post-increments the static `_Index` cell, which
starts at zero in every fresh guest process, and the exported data cell is
the same storage the function entry reads, so callers that inline the small
documented body and callers that import the function observe one monotonic
index source. `_Findarr` walks the object's open-ended `_Iosarray` chain,
answers the node whose signed 32-bit index matches, retitles the first walked
node whose long and pointer fields are both zero to the requested index, and
otherwise links a fresh zeroed node at the head. `iword` answers the node's
32-bit long field and `pword` its pointer field. The Microsoft x64 node is 24
bytes with the next link at 0, the signed index at 8, the long at 12 and the
pointer at 16; the chain head word lives at offset 48 of the `ios_base`
subobject, as clang's `x86_64-pc-windows-msvc` target emits it for original
callers.

Nodes are runtime-owned heap records. Access or destruction that meets a
record the runtime never allocated, a cycle or a corrupted chain stops
explicitly instead of interpreting foreign memory, and destruction releases
only the runtime-owned nodes exactly as the pinned `_Tidy` does. Pointees
stored through `pword` are borrowed and never released. Copyfmt, callback
registration and invocation, custom locales and standard streams remain
separate boundaries.

The original compiled guests declare the class with the small documented
member bodies and no `_Findarr` body, so the compiler itself chooses the
import shape an ordinary caller produces: at -O0 the member functions are
imported, while at -O1 they are inlined and the guest imports the `_Index`
data cell and the `_Findarr` entry. Both shapes pass the same checks: the
fresh-process zero start across two independent executions, monotonic
consecutive indices, data-cell agreement, address identity for repeated
access, corresponding long and pointer fields, negative keys, zero-value
slot reuse, per-stream isolation, borrowed pointees surviving destruction,
and release of every runtime-owned node and the locale at destruction. Raw
controls cover foreign and corrupted chains, callback lists and memory
faults, and the service-level witness checks Win64 nonvolatile-register
preservation and refusal-before-mutation ordering. This is local Apple
Silicon evidence only: no Microsoft headers or binaries, MSVC-built callers,
Xbox execution or independent acceptance is claimed.

### Microsoft STL initialization count (#1163)

`msvcp140.dll` exposes the Microsoft x64 decorated `ios_base::Init` count,
count accessor, public constructor and destructor, and their helpers. The data import and
accessor share one guest-memory cell, initialized to -1. Construction changes a
negative count to 1 and otherwise increments it; destruction decrements it. On
the final destruction Xenora checks and flushes the bounded `std::cout` object
below, then returns. Count overflow and a flush failure still stop the guest.
This is a partial initialization boundary: it does not initialize other
standard streams or establish general Microsoft STL support.

The count behavior is independently implemented from the publicly available
[Microsoft STL source at commit 0cabaf3](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/src/iostream.cpp)
and its [header declarations](https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/xiosbase).
These files are copyright Microsoft Corporation, Apache-2.0 WITH LLVM-exception;
no source text was copied. The original freestanding fixture declares just the
ABI under test, imports the public constructor and destructor, and does not include
the Microsoft headers or prove a complete MSVC iostream program. Its output uses UCRT `puts`, not a C++ stream.

### Bounded standard output object (#1163)

The decorated `std::cout` data import is bound to one 128-byte writable guest
object. Its 32-bit state word at offset 16 and exception mask at offset 20 are
the same fields used by the `ios_base` accessors. `ostream::write` through that
object sends up to one mebibyte directly to the CRT standard output; a short or
failed transfer sets `badbit`, and a state bit already present in the exception
mask stops the guest instead of unwinding C++ exceptions. `ostream::flush`
checks the object state and the CRT descriptor; the stream holds no buffered
bytes. The final `ios_base::Init` destructor performs that flush before
returning.

`fixtures/pe/msvc-standard-stream.cpp` declares only these x64 exports. The
original guest writes `hello from std::cout`, flushes, checks `good`, and exits
with code 0; variants cover a forged object, a bad stream whose exception mask
includes `badbit`, and a transfer above the one-mebibyte bound. `fixtures/pe/build-msvc-standard-stream.sh` builds them
with native ARM64 Clang and `lld-link` without Microsoft headers or binaries.
This is one synthetic narrow stream: it supplies no stream buffer vtable,
locale, wide stream, `cerr`, `clog`, Microsoft DLL, complete iostream program or
independent acceptance.

### Import name diagnostics

`xenora_import_gen::demangle` decodes Microsoft Visual C++ decorated names
for diagnostics, in the style of Microsoft's `undname`. It covers functions,
data, member access and storage, `this` qualifiers, calling conventions,
constructors, destructors, common operators, `vftable` names, classes,
structs, unions, enums, pointers, references, primitive types, templates
with type and integer arguments, and name and type back-references. Function
pointer types, RTTI descriptors, nested function scopes and other constructs
return `None`, so callers show the decorated name instead of a guess. The
generator manifest's list of imports that need manual engineering shows the
undecorated form beside each decorated C++ import. Tests check names mangled
by clang for `x86_64-pc-windows-msvc` against their source declarations.

The synthetic process registry supports the current-process pseudo handle and
its process ID. The priority boost setter and getter record and query a guest
policy. They are partial until a guest scheduler applies the policy. The process
ID lookup is limited to the current-process pseudo handle. An unsupported
handle reports `ERROR_INVALID_HANDLE` through the guest error slot. The getter
rejects invalid guest output addresses with `ERROR_NOACCESS`.

Win32 references include Microsoft's documentation for
[GetCurrentProcess](https://learn.microsoft.com/windows/win32/api/processthreadsapi/nf-processthreadsapi-getcurrentprocess),
[GetProcessId](https://learn.microsoft.com/windows/win32/api/processthreadsapi/nf-processthreadsapi-getprocessid),
[SetProcessPriorityBoost](https://learn.microsoft.com/windows/win32/api/processthreadsapi/nf-processthreadsapi-setprocesspriorityboost),
and [GetProcessPriorityBoost](https://learn.microsoft.com/windows/win32/api/processthreadsapi/nf-processthreadsapi-getprocesspriorityboost).

### Generated report paths and future caches

Probe exports can write to `artifacts/` or `diagnostics/probe/` within a
Xenora Git checkout. Explicit `--report` destinations outside checkouts are
allowed. Relative paths use the process's current directory. A symlink in
the directory path is resolved before applying the policy, and dangling
links or links at individual output filenames are refused. The guard checks
every filename before creating any directories or files.

Future persistent caches default to
`~/Library/Caches/local.xenora.Xenora/` on macOS and must be outside
checkouts, including ignored development output directories. This policy
does not enable a persistent cache.

The macOS application's library is user data rather than a disposable cache.
Its schema-versioned snapshot and bounded artwork live under
`~/Library/Application Support/local.xenora.Xenora/Library/`. The snapshot
contains local file references, including bookmark data and fallback local
paths, user metadata, per-application settings, scan results and evidence
records. It is not a report-export format and is not transferred to the guest
or runtime. Security-scoped bookmark resolution uses no UI and no mounting;
external and network volumes can therefore be absent without blocking the
main window. Schema version 1 is current. Unknown future versions fail closed
instead of being silently truncated.

The probe stages reports on the destination filesystem and publishes each
complete file by rename. An I/O failure during publication can leave a mix of
old and new reports. Use an output directory controlled by the caller.
Preflight assumes the directory tree stays stable. A writer exposed to
concurrent untrusted changes needs directory-descriptor-relative operations
that reject links during traversal and publication.

### Performance timing

The guest can import `QueryPerformanceCounter` and `QueryPerformanceFrequency`
from Kernel32 or the profile API set. The counter measures monotonic elapsed
time at a fixed 10 MHz, independently of wall-clock time. Synthetic fixtures
can advance it deterministically. A failed guest output write returns false
and records `ERROR_NOACCESS`. `GetTickCount` and `GetTickCount64` return
whole milliseconds since the synthetic runtime was created. The 32-bit value
wraps at 2³² milliseconds. Both use the monotonic clock and are available
through Kernel32 and the system-information API set.

RDTSC and RDTSCP do not read this clock. They read a separate guest time-stamp
counter that counts their executions and does not advance with time. The
[instruction registry](cpu/instruction-registry.md#guest-time-stamp-counter-rdtsc-and-rdtscp)
specifies that counter.

See Microsoft's documentation for
[QueryPerformanceCounter](https://learn.microsoft.com/windows/win32/api/profileapi/nf-profileapi-queryperformancecounter)
[QueryPerformanceFrequency](https://learn.microsoft.com/windows/win32/api/profileapi/nf-profileapi-queryperformancefrequency),
[GetTickCount](https://learn.microsoft.com/windows/win32/api/sysinfoapi/nf-sysinfoapi-gettickcount),
and [GetTickCount64](https://learn.microsoft.com/windows/win32/api/sysinfoapi/nf-sysinfoapi-gettickcount64).

### Thread handles and virtual memory

The thread object model exposes one guest thread with a stable synthetic ID.
`OpenThread` issues rights-checked handles to that thread, and `CloseHandle`
invalidates real handles. A thread pseudo handle refers to the current synthetic
thread. `GetThreadId` accepts the pseudo handle and live thread handles with
query rights. The priority APIs store and query the thread's base-priority setting.
Thread creation, inheritance, debugger exceptions, and scheduling remain outside
this model. Within the synthetic process, `DuplicateHandle` can convert the
thread pseudo handle to a real handle or copy a live thread handle. The new
handle can keep or reduce the source's rights. The original and duplicate can
be closed independently. Cross-process duplication, inheritable handles,
process-handle duplication, and closing the source during duplication are
outside this subset. A failed output write leaves the handle table unchanged.

`VirtualAlloc` supports combined reserve and commit for data-only pages.
`VirtualFree` supports `MEM_RELEASE` with the exact allocation base and a
zero size. The guest memory map tracks allocation ownership and bounds live
virtual allocations to 64 MiB. Decommit, executable pages, and console-specific
allocation lifecycle remain unsupported.

`xmem.dll!XMemAlloc` uses the same bounded backing store for its narrow
data-only allocation subset, while `XMemFree` releases only the exact base of
a live XMem-owned allocation. XMem and VirtualAlloc ownership are distinct in
the memory map, so one API cannot release the other's allocation. Because the
public free routine returns void, a null, interior, foreign or already-freed
address stops with Xenora's explicit runtime-limit fault instead of inventing
an error channel or silently accepting ownership corruption. Allocator IDs,
graphics memory types, page-size selection, alignment attributes and physical
Xbox memory behavior remain unsupported; attribute bits are currently not
interpreted.

References include Microsoft's public
[XMemAlloc](https://docs.xbox.com/reference/system/xmem/functions/xmemalloc_routine)
and [XMemFree](https://docs.xbox.com/reference/system/xmem/functions/xmemfree_routine)
routine signatures. The behavior above is Xenora's bounded ownership model,
not GDK or Xbox-hardware comparison evidence.

References include Microsoft's
[thread handle](https://learn.microsoft.com/windows/win32/api/processthreadsapi/nf-processthreadsapi-openthread),
[thread ID](https://learn.microsoft.com/windows/win32/api/processthreadsapi/nf-processthreadsapi-getthreadid),
[thread priority](https://learn.microsoft.com/windows/win32/api/processthreadsapi/nf-processthreadsapi-setthreadpriority),
[handle duplication](https://learn.microsoft.com/windows/win32/api/handleapi/nf-handleapi-duplicatehandle),
[handle close](https://learn.microsoft.com/windows/win32/api/handleapi/nf-handleapi-closehandle),
[virtual allocation](https://learn.microsoft.com/windows/win32/api/memoryapi/nf-memoryapi-virtualalloc),
[virtual release](https://learn.microsoft.com/windows/win32/api/memoryapi/nf-memoryapi-virtualfree),
[virtual protection](https://learn.microsoft.com/windows/win32/api/memoryapi/nf-memoryapi-virtualprotect),
and [virtual query](https://learn.microsoft.com/windows/win32/api/memoryapi/nf-memoryapi-virtualquery) contracts.

### Virtual-memory query and protection

`VirtualQuery` reports the 48-byte x64 `MEMORY_BASIC_INFORMATION` layout for
a committed region of Xenora's guest memory. The answer uses the region's
current permissions, `MEM_COMMIT` state, private/image type inference and the
allocation base Xenora actually tracks. A hole, including an uncommitted hole
inside a retained module image span, fails with `ERROR_INVALID_ADDRESS` rather
than inventing reserve or free-state bookkeeping the memory model does not
record. A short output buffer receives only the requested prefix and the
return value is the number of bytes copied.

`VirtualQueryEx` uses the same committed-region result for the
`GetCurrentProcess` pseudo-handle. The process handle is validated before
writing the output. Invalid, closed or non-process handles return
`ERROR_INVALID_HANDLE`. Ordinary process handles return
`ERROR_NOT_SUPPORTED` because the runtime does not track their granted
query rights or retain a child's address space. The canonical Win32 entry
and the `api-ms-win-core-memory-l1-1-0.dll` binding share this implementation.
[Microsoft VirtualQueryEx](https://learn.microsoft.com/windows/win32/api/memoryapi/nf-memoryapi-virtualqueryex)

`VirtualProtect` supports the base protections Xenora models:
`PAGE_NOACCESS`, `PAGE_READONLY`, `PAGE_READWRITE`, `PAGE_EXECUTE`,
`PAGE_EXECUTE_READ` and `PAGE_EXECUTE_READWRITE`, together with the documented
`PAGE_GUARD` modifier on accessible pages. `PAGE_GUARD` combined
with `PAGE_NOACCESS` is refused with `ERROR_INVALID_PARAMETER`; applying it to
a supported committed range records one guard bit per 4 KiB page. The affected
range is rounded to whole pages as documented, including a two-byte range
straddling a page boundary. Complete committed coverage and one allocation
ownership domain are validated before mutation; an invalid range leaves all
pages and the old-protection output unchanged. The old protection of the first
page is written before the change, so the output variable may itself lie in a
range being made inaccessible. Split regions preserve the original allocation
identity, keeping adjacent independent allocations distinct.

`PAGE_EXECUTE_WRITECOPY` and mapped-file access modes remain unsupported
because copy-on-write execution ownership is outside the current slice; the
DBT validates cached translations against current execute permission before
reusing them. Heap, thread and Xmem-owned allocations are
likewise refused rather than confused with `VirtualAlloc` ownership. The
registrations remain partial; no Windows comparison, independent acceptance
or game execution is claimed.

### Win64 process environment and NTDLL services

Each synthetic process owns a bounded PEB, loader list and normalized
process-parameter record in guest memory. Main and worker x64 TEBs publish
`GS:[0x30]` (self), `GS:[0x40]`/`GS:[0x48]` (client IDs), `GS:[0x58]`
(static TLS array) and `GS:[0x60]` (PEB). The supported Windows 10 22H2
layout presents the real rebased image, heap identity, version 10.0.19045,
loaded image lists and process strings. Native queries and loader services
share the existing guest memory/module lifecycle. The same metadata is
visible in interpreter and DBT execution. See [Win64 process environment
and native runtime ABI](runtime/peb-ntdll-abi.md) for fields, classes,
references and bounds. These are synthetic desktop interfaces; Windows and
Xbox runtime comparison remain unestablished.

### Structured exceptions and CPU faults

`__C_specific_handler` is registered as a partial service for `ucrtbase.dll`,
`msvcrt.dll`, `vcruntime140.dll` and the CRT private API set. It is the
language handler of MSVC-style C structured exception handling (`__try`,
`__except`, `__finally`) and of the mingw-w64 C runtime's startup frames
(#453). It reads the function's scope table, calls `__except` filters in the
search phase and `__finally` termination handlers in the unwind phase as
guest code, and starts the unwind to an accepting `__except` body with the
exception code in EAX. The scope-table layout is derived from compiled
programs, not from a public specification; `docs/research/exception-handling.md`
records it.

An exception raised while a host service runs guest code in a callback frame
can leave that callback. When the walk reaches the callback's return sentinel
it continues at the service call's return address, with the stack the call
returns to and the nonvolatile registers the call preserves; the service is
never resumed, and a handler installed below the boundary prunes the callback
frame. This is the path `ResolveDelayLoadedAPI`'s system failure hook takes to
a guest `__except` scope, and `fixtures/pe/delay-failure-hook` exercises it.

A fault raised by a guest instruction enters exception dispatch. Frame-based
SEH lookup still requires an exception directory, but process-wide vectored
handlers are not frame-based and run even when no function table exists:

| CPU fault (`ExitReason`) | Exception |
| --- | --- |
| `DivideError` | `STATUS_INTEGER_DIVIDE_BY_ZERO` (`0xC0000094`), also for a quotient overflow |
| `MemoryFault` with an address | `STATUS_ACCESS_VIOLATION` (`0xC0000005`), parameters 0 read / 1 write / 8 instruction fetch, then the address |
| `IllegalInstruction` at UD2 | `STATUS_ILLEGAL_INSTRUCTION` (`0xC000001D`) |
| verified INT3 fetch | `STATUS_BREAKPOINT` (`0x80000003`) |
| first access to a `PAGE_GUARD` page | `STATUS_GUARD_PAGE_VIOLATION` (`0x80000001`), parameters 0 read / 1 write / 8 execute, then the exact faulting address |

The first guarded access does not retire: the page's one-shot guard bit is
cleared before the exception dispatch starts, so a continuation re-executes
the faulting instruction against the now unguarded page unless a handler
re-arms the protection. Adjacent pages in one allocation retain their guard
bits. Executable virtual allocations can therefore demonstrate the execute
form directly.

Before frame-based SEH, the process-wide vectored exception chain is invoked
in registration order. `First != 0` inserts at the head and `First == 0` at
the tail for `AddVectoredExceptionHandler`; `AddVectoredContinueHandler` uses
the same ordering. Each chain is process-local to the guest address space and
bounded at 64 entries. The kernel32 exports and documented ntdll `Rtl*`
entry points are registered. A vectored exception handler receives a guest
`EXCEPTION_POINTERS`; `EXCEPTION_CONTINUE_SEARCH` advances the chain and
`EXCEPTION_CONTINUE_EXECUTION` enters the vectored continue chain and then
resumes with the possibly mutated x64 `CONTEXT` (integer registers, RIP,
flags and XMM state) under both the ARM64 DBT and the interpreter. Removal is
handle based, including removal while another handler is dispatching; no host
lock is held across guest handler execution. A mutated RIP outside executable
guest memory is refused. References include Microsoft's public
[vectored exception handling](https://learn.microsoft.com/windows/win32/debug/vectored-exception-handling),
[`AddVectoredExceptionHandler`](https://learn.microsoft.com/windows/win32/api/errhandlingapi/nf-errhandlingapi-addvectoredexceptionhandler),
[`AddVectoredContinueHandler`](https://learn.microsoft.com/windows/win32/api/errhandlingapi/nf-errhandlingapi-addvectoredcontinuehandler),
[handler return contract](https://learn.microsoft.com/windows/win32/api/winnt/nc-winnt-pvectored_exception_handler)
and [memory protection constants](https://learn.microsoft.com/windows/win32/memory/memory-protection-constants).

Every other fault still stops the guest: `GeneralProtection`, `SimdException`,
`IllegalInstruction` at any other opcode (it may be a valid instruction Xenora
does not implement) including the runtime-limit marker `0xFE`, faults inside
host services, and faults whose stack has no room for the dispatcher.

When a search for a fault or a raised exception reaches the end of the stack
with no frame accepting it, the filter stored by `SetUnhandledExceptionFilter`
is called as guest code with an `EXCEPTION_POINTERS` (#476). Its result
`EXCEPTION_CONTINUE_EXECUTION` (-1) continues from the exception context,
with any change the filter made to it; `EXCEPTION_CONTINUE_SEARCH` (0) and
`EXCEPTION_EXECUTE_HANDLER` (1) take the default action, as does an exception
with no filter set. Xenora's default action, a policy since the pages read
give no exit status, is `ExitReason::ProcessExit(code)` with the exception
code as the status and the registers of the raise or fault. Any other filter
result, continuing a noncontinuable exception, an exit unwind (`RtlUnwindEx`
with a NULL target frame) and the `ExceptionNestedException` and
`ExceptionCollidedUnwind` dispositions stop the guest with
`ExitReason::InvalidUnwind`. Nothing here was compared with Windows or with an
Xbox console.

### CaptureStackBackTrace

`RtlCaptureStackBackTrace` is a Partial service under `kernel32.dll` and the
[Microsoft-documented RTL support API sets](https://learn.microsoft.com/en-us/windows/win32/api/winnt/nf-winnt-rtlcapturestackbacktrace),
including `ntdll.dll`. The guest passes the number of frames to skip, the
number to capture, an output array of pointers and an optional hash output.
Xenora records the return address at the service call first, then follows saved
return addresses in mapped guest memory. It stops at a sentinel dispatcher
return, a zero pointer, or a pointer that is not readable. At most 64 frames are
examined, including skipped ones. The returned count is the number of pointers
written; a zero count writes no pointers. The optional hash is a stable FNV-1a
over the captured pointer bytes. Microsoft documents that the hash is derived
from those pointers but does not publish its algorithm, so Xenora's value is a
synthetic diagnostic and is not Windows-compatible. Unwind codes, frame-pointer
chains, chained unwind data and host stacks are not interpreted. A null hash
pointer suppresses the hash, and an unwritable output address faults before any
pointer is stored.

### Guest DbgHelp diagnostics

The standard service registry provides partial `dbghelp.dll` exports for
current-process symbol sessions, PE module metadata, reentrant enumeration,
ANSI/wide named export lookups and MSVC demangling. `StackWalk64` and
`SymFunctionTableAccess64` use the existing registered AMD64 PE exception
metadata and checked guest stack reads. `MiniDumpWriteDump` serializes a
bounded current-thread `MiniDumpNormal` file into a writable synthetic VFS
handle. The record layouts, option effects, callback restrictions, error
boundaries and reproduction commands are described in
[Guest DbgHelp diagnostics](runtime/dbghelp.md). PDB/DWARF, host inspection,
Windows comparison and Xbox execution remain outside the supported scope.

### CRT strings and byte memory

The standard registry provides `strlen` and `strnlen` under UCRT and the CRT
string API set. They count bytes using checked guest memory. The scan stops at
a null byte or the requested bound for `strnlen`. A scan that would continue
past 1 MiB reports an unsupported-service fault. See the
[Microsoft CRT string-length contract](https://learn.microsoft.com/en-us/cpp/c-runtime-library/reference/strnlen-strnlen-s).

The same modules expose `strcmp` and `strncmp`. These compare unsigned bytes
and stop at the first difference, null byte, or supplied comparison bound.
They share the 1 MiB scan budget. `wcslen`, `wcsnlen`, `wcscmp`, and
`wcsncmp` apply the same rules to unsigned 16-bit Windows code units.
Counts and bounds for the wide variants are in code units.

The same modules expose `memset`, `memcpy`, `memmove`, and `memcmp` for spans
up to 1 MiB. Each nonempty span must be fully mapped with the required permissions.
A span may cross adjacent guest regions. Writes validate the full destination before changing
bytes, and moves preserve the original source bytes when ranges overlap.

The registry also provides the small CRT utilities of the survey under UCRT,
the CRT string, convert and environment API sets and - for the copying forms
and `strrchr` - the private API set mingw imports them through: `strcpy`,
`strncpy`, `strcat` and `strncat` copy and concatenate with the documented
zero padding and termination of the bounded forms. `strrchr` scans to the
terminator included. `_strdup` copies into process-heap memory the caller
owns. `_strlwr`, `_strupr` and `_strrev` convert or reverse in place with
the ASCII semantics of the C locale. The C-locale collation forms compare
in code-unit order: `strcoll` over bytes and `wcscoll` over unsigned 16-bit
Windows code units. `strxfrm` and `wcsxfrm` use the identity copy, answer
the untruncated length without the terminator and never write outside the
supplied character count; wide counts are in code units. Named locales
remain separate, unsupported evidence. `memcpy_s` and `memmove_s` enforce
the Annex K constraints: a null pointer is invalid, a count over the
destination size zeroes the destination and answers ERANGE, and `memcpy_s`
also rejects overlapping ranges. The
integer formatting family `_itoa`, `_ltoa`, `_i64toa`, `_ultoa`, `_ui64toa`
and `_itoa_s` formats radix 2 through 36 with lowercase digits; negative
numbers in radix ten carry a minus sign, in every other radix the value is
its unsigned width. The `_s` form answers EINVAL when the buffer cannot hold
the digits. `getenv_s` answers the documented empty over the empty
environment: length zero, no error. All of this is implemented behaviour
verified through the unit tests, the hosted `crt_crtutils` fixture and
original compiled collation guests. Nothing here was compared with Windows
or with an Xbox console.

### Program arguments and environment

A hosted C program's startup code gets `argc`, `argv` and `envp` for `main`
from five C runtime services. A host supplies the arguments with
`ServicesState::set_program_arguments(&["program", "first", ...])`, program
name first, before it runs the guest.

| Service | Behaviour |
| --- | --- |
| `__p___argc()`, `__p___argv()`, `__p__environ()` | The address of the guest variable `__argc`, `__argv` or `_environ`. All three start as zero or null |
| `_configure_narrow_argv(mode)` | For mode 1 or 2, sets `__argc` to the number of arguments and `__argv` to a table of pointers to their NUL-terminated strings, with a null pointer after the last, and returns 0. It builds the table once; later calls return 0 and change nothing. Mode 0 returns 0 and builds nothing. Any other mode returns `EINVAL` |
| `_initialize_narrow_environment()` | Points `_environ` at a table holding one null pointer, once, and returns 0 |

`set_program_arguments` refuses an argument containing a NUL byte, arguments
whose bytes and terminators exceed 32,767 (`MAX_PROGRAM_ARGUMENT_BYTES`, the
documented Windows command-line limit), and a call after the guest has built
its table or read its command line. A host that never calls it gives the program one argument, the
empty string, which is what ISO C specifies when no program name is
available. An empty list gives it none.

What is documented, inferred and chosen:

- **Documented:** the three global variables and what they hold, and ISO C's
  rules for `argv` (a null pointer after the last argument, strings the
  program may modify).
- **Inferred:** that each `__p_` function returns the address of its
  variable, as the documented `__p__fmode` does. Microsoft lists these five
  functions only by name.
- **Xenora's choice:** what the two initialization functions do. Arguments
  reach the guest as the bytes of the host's strings, with no code page.
  Mode 2 asks for wildcard expansion and none is performed. The environment
  is empty. The variables and tables are blocks from the process heap.

The wide-character counterparts and environment variables do not exist.
`GetCommandLineA` and `GetCommandLineW` are in the next section. All five services are `partial`. None of
this has been compared with Windows.

### Startup information and command line

`GetStartupInfoA` and `GetStartupInfoW` return the `STARTUPINFO` structure the
process was started with. The host takes the place of the creating process and
passes it with `ServicesState::set_startup_info` before the guest runs; once the
guest has read it, a change is refused. Strings with a NUL, strings of 32,767
UTF-16 units or more, undocumented flags, flags documented as not combinable and
`SW_SHOWDEFAULT` as the initial show state are refused. Without host input there
are no flags and no strings. `cb` is 104, and the reserved members are zero. The
desktop and title pointers stay the same for the life of the process. The
functions document no failure, so a structure that cannot be written stops the
guest. Nothing acts on the information: there are no windows, consoles or
standard handles, and handle values reach the guest as the host gave them.

`GetCommandLineA` and `GetCommandLineW` return one string each, at a fixed
address. It is built from the program arguments on first use, and the arguments
cannot change after that. Arguments are quoted so that the rules in Microsoft's
"Parsing C command-line arguments" give them back. The program name takes no
escapes there, so a quote in it is left out. No arguments give an empty string.
The process code page is UTF-8, which is Xenora's choice, so the narrow strings
are UTF-8.

Both resolve through `kernel32.dll` and the API sets Microsoft's pages list.
Those pages list one set of locations for a function and its A and W names
together, so both names resolve in each.
`crates/loader/tests/startup_info.rs` runs original C and C++ programs through
them. Nothing was compared with Windows.

The UCRT and `api-ms-win-crt-runtime-l1-1-0.dll` provide
`_get_narrow_winmain_command_line` and `_get_wide_winmain_command_line`.
Each returns a pointer into the corresponding `GetCommandLineA` or
`GetCommandLineW` allocation after the executable name and its separator.
The tails preserve the serialized quoting and the original UTF-8 bytes or
UTF-16 code units. The pointer addresses the terminating NUL when there
are no arguments. The helpers have partial status for the synthetic
startup environment.

### XInput controller state

`XInputGetState` resolves through the legacy DirectX redistributable
`xinput1_3.dll` name as well as `xinput1_4.dll`, `xinput9_1_0.dll` and
`xinputuap.dll`. Undocumented ordinal 100 (`XInputGetStateEx` in public
reverse-engineering literature) resolves only on `xinput1_3.dll` and
`xinput1_4.dll`; it uses the same evidenced 16-byte output layout but preserves
the guide-button bit `0x0400`, while named `XInputGetState` masks that bit.
This ordinal behavior is compatibility evidence from public reverse-engineering
reports, not a Microsoft-documented contract or Xbox-hardware observation. The public structure layout is 16 bytes: a 32-bit packet
number followed by the packed 12-byte gamepad state. A host may install one explicit snapshot per slot through
`ServicesState::set_xinput_controller`. The runtime applies no deadzones and
stores the documented units directly: the XInput button bitmask, triggers from
0 through 255 and signed thumb axes from -32768 through 32767. A connected
snapshot returns `ERROR_SUCCESS` and writes the exact 16-byte layout: packet
number, buttons, triggers, then left X/Y and right X/Y in little-endian order.
The packet number starts at one for a newly connected snapshot and increments
only when a supplied snapshot changes or a disconnected slot reconnects.
Supplying the same snapshot repeatedly leaves it unchanged. Disconnecting a
slot makes later calls return `ERROR_DEVICE_NOT_CONNECTED` without mutating
output. Slots start disconnected, so the honest default is that error.

Indexes outside zero through three return `ERROR_BAD_ARGUMENTS`. Null,
unwritable or truncated output ranges also return `ERROR_BAD_ARGUMENTS` before
any mutation; Microsoft does not document that pointer-validation case, so
this is Xenora's memory-safety boundary rather than Windows comparison
evidence.

The native application interface carries one explicit host snapshot through
`xenora_session_send_xinput_state`: a 16-byte wire structure with public XInput
button bits, triggers already scaled to 0 through 255, both thumbstick axes, a
connected flag constrained to 0 or 1, a feature byte and two zeroed reserved
bytes. Bit zero of the feature byte is host-reported vibration support; all
other feature bits must be zero. The interface
accepts user slots zero through three and validates session state, null
pointers, indexes, the connected flag and reserved bytes. The frame-loop
session owns its `ServicesState`, so a snapshot accepted there is what a guest
later reads through `XInputGetState`. The legacy fixture input structure stays
separate: it is not reinterpreted as XInput and its mouse fields are not
overloaded as stick axes.

The macOS app's existing GameController polling maps extended and micro
gamepads into those XInput units. Menu and options map to start and back where
available; the documented face, shoulder, thumbstick-button and directional-pad
bits map directly; an extended gamepad's home button maps to the ordinal-100
guide bit even though named `XInputGetState` masks it. Thumbsticks are scaled
without applying the legacy fixture deadzone, with -1 reaching -32768 and +1 reaching 32767. Triggers scale to 0
through 255.

The app discovers up to four playable GameController devices for the XInput
bridge. Discovery orders extended gamepads before micro gamepads, preferring
the current controller within each class and otherwise following the order
returned by GameController. The frame loop then keeps session-local slot
assignments by controller object identity: an assigned controller keeps its
slot while it remains present, a disconnected controller vacates its slot, and
a newly discovered controller uses the lowest empty slot. This stable
session-local policy is Xenora host behavior, not Windows or Xbox assignment
evidence.
Slot zero remains the primary controller for the legacy fixture input, the
on-screen virtual input and vibration output. If slot zero is empty, the
lowest occupied slot supplies legacy input, but vibration remains tied to the
controller actually assigned to slot zero. The on-screen directional control
can act as a virtual host input on slot zero and replace only the horizontal
directional bits, mirroring the legacy fixture control. No physical
multiplayer hardware verification has been performed.

`XInputSetState` accepts the exact four-byte public vibration layout for a
connected virtual slot and records the latest motor command with a sequence
number. Disconnected slots, invalid indexes and invalid input memory fail
before mutation. Disconnecting a slot clears the motors and sequence. The
native interface exposes the latest command through
`xenora_session_poll_xinput_vibration`: a 12-byte structure containing the
sequence, left and right motor speeds, a connected byte, an enabled byte and
two zeroed reserved bytes. Polling is non-consuming. A disconnected slot succeeds with a zeroed
command so the host can stop output; invalid indexes, null output, invalid
sessions and sessions without a running loop are rejected before writing.

The macOS frame-loop fixture polls each XInput slot that has an assigned
physical controller, plus a previously connected slot once after removal so its
actuator can stop. Changed sequences for each slot pass to an independent
GameController/Core Haptics output sink. When the selected controller exposes
left- and right-handle localities, the XInput left and right motor speeds map
to continuous haptic intensity on those respective actuators. When it does
not, Xenora uses the guaranteed default locality once with the stronger motor
intensity; this is an explicit approximation, not independent motor emulation.
Motor speed maps to intensity only. Xenora does not claim the XInput low- and
high-frequency motor characters, trigger actuators, exact force response or a
hardware-verified effect. Engine or player failures are surfaced in the app;
commands are best-effort host output evidence only. When the host input
snapshot reports vibration support, the runtime advertises the force-feedback
capability bit and 16-bit motor resolution for that slot. That is host
capability metadata and best-effort output plumbing, not evidence that a
physical pulse was observed. Without that host bit, motor resolutions remain
zero.

`XInputEnable` is available on `xinput1_3.dll`, `xinput1_4.dll` and
`xinputuap.dll`, matching the public export sets, and is absent from reduced `xinput9_1_0.dll`. It tracks
one global reporting state, initially enabled. While disabled,
`XInputGetState` still reports connected slots but returns neutral gamepad
data. Public documentation does not define the packet number in this mode;
Xenora explicitly chooses zero because the visible neutral state is constant,
and this is not Windows comparison evidence. `XInputSetState` commands remain
registered and sequence-numbered while disabled, but the FFI vibration poll
reports `enabled = 0`, so host actuators must stop. When reporting is
re-enabled, the same stored command is exposed with `enabled = 1`, implementing
the documented replay of the latest vibration request. The macOS frame-loop
fixture applies that enabled bit through its haptic sink. This is only the
guest API state machine; the app does not yet integrate physical window-focus
policy with it.

`XInputGetKeystroke` is available on `xinput1_3.dll`, `xinput1_4.dll` and
`xinputuap.dll`, matching the public export sets; it is deliberately absent from the reduced
`xinput9_1_0.dll` surface. The implementation validates indexes zero through
three or `XUSER_INDEX_ANY`, requires the reserved parameter to be zero and
checks the full eight-byte output range before looking at device state. A
specific disconnected slot, or `XUSER_INDEX_ANY` with no connected slots,
returns `ERROR_DEVICE_NOT_CONNECTED`. Connected slots currently return the
documented `ERROR_EMPTY` result because Xenora has no host keystroke-event
source yet. No key press, repeat, release, Unicode value or HID code is
fabricated and the output buffer is not mutated for an empty result.

`XInputGetBatteryInformation` is available on `xinput1_3.dll`,
`xinput1_4.dll` and `xinputuap.dll`, matching the public export metadata, and is absent from
reduced `xinput9_1_0.dll`. It validates the two-byte output range and accepts
only the documented gamepad/headset device-type values. A disconnected slot or
the unsupported headset reports `BATTERY_TYPE_DISCONNECTED` with empty level.
A connected gamepad always reports `BATTERY_TYPE_UNKNOWN`: Apple
GameController exposes charge state and an approximate fraction but no battery
chemistry or wired/wireless XInput class, so Xenora must not invent
`ALKALINE`, `NIMH` or `WIRED`. Public XInput documentation says the level is
meaningful only for wireless devices with a known battery type. Xenora makes
an explicit compatibility policy rather than claiming Windows behavior: when
the host supplies a real percentage, it is published beside the unknown type
using Xenora's coarse quantization (`0...10` empty, `11...40` low, `41...70`
medium and `71...100` full). A missing battery object or an object with no
trustworthy level leaves the level empty, where empty means no valid evidence
rather than a measured drained pack. Charging/discharging/full evidence is
transported through the additive host FFI and retained internally; it is not
misrepresented as XInput chemistry.

`XInputGetAudioDeviceIds` is available only on `xinput1_4.dll` and
`xinputuap.dll`; it is absent from `xinput1_3.dll` and reduced
`xinput9_1_0.dll`. The implementation extracts the fifth Win64 argument from
the guest stack, validates the slot and every supplied count pointer before
mutation, and treats a supplied nonzero count as requiring a writable buffer
of at least one wide character. Public documentation does not define those
malformed-pointer cases, so they are Xenora's memory-safety boundary rather
than Windows comparison evidence. A connected virtual controller succeeds with
zero counts and empty strings where capacity exists because Xenora exposes no
headset endpoint. A disconnected slot returns `ERROR_DEVICE_NOT_CONNECTED`.
Omitted optional count pointers leave the corresponding buffers untouched.
These XInput calls expose no controller-specific WASAPI endpoint identifiers or
headset audio paths. The default guest render endpoint is documented in the
[guest audio runtime](runtime/xaudio2.md).

`XInputGetDSoundAudioDeviceGuids` is available only on the legacy
`xinput1_3.dll` and `xinput9_1_0.dll` surfaces, matching public documentation;
it is absent from `xinput1_4.dll` and `xinputuap.dll`. Both GUID output ranges
are validated before mutation. A connected virtual controller succeeds with
two `GUID_NULL` values because Xenora exposes no headset endpoint, while a
disconnected slot returns `ERROR_DEVICE_NOT_CONNECTED`. This is only the
legacy controller identifier boundary: the guest exposes no controller-specific
DirectSound render or capture endpoint or headset. The standalone synthetic
DirectSound device is documented under [guest waveform audio](runtime/dsound-winmm.md). The ordinal-only xinput1_3 exports remain
unsupported because their public contracts are undocumented.

`XInputGetCapabilities` is available on the same four library names for a
connected virtual slot. It accepts flags zero or `XINPUT_FLAG_GAMEPAD` and
writes the exact 20-byte public structure. Xenora reports the virtual surface
as `XINPUT_DEVTYPE_GAMEPAD`/`XINPUT_DEVSUBTYPE_GAMEPAD`, every standard input
button bit, trigger resolution 255 and thumbstick resolution 32767. Motor
resolution and the force-feedback feature flag reflect only host-reported
haptic support as described above; the runtime does not pretend that wireless,
voice, plug-in module or physical force-feedback properties are known.
Disconnected slots return `ERROR_DEVICE_NOT_CONNECTED`, and invalid slots,
flags or output ranges return `ERROR_BAD_ARGUMENTS` before mutation.

Hardware-verified vibration output, keystroke event capture,
hardware-verified physical battery behavior, actual headset/audio endpoints and audio render/capture,
physical-controller hotplug policy beyond the app's existing
polling, ordinal 101/102/103 guide-wait/poweroff functions,
arbitrary game execution and real-game compatibility remain unsupported. This chain proves conversion and delivery
into runtime services; it does not prove physical Xbox controller behavior and
was not compared with Windows or Xbox hardware.

### GameInput v0 guest interface

`gameinput.dll` and `xenora_gameinput_v0.dll` expose `GameInputCreate` plus ordinal 1 to guest callers. The factory returns a bounded in-process COM-shaped `IGameInput` object implemented by Xenora from the public MIT `microsoftconnect/GameInput` v0 interface metadata. `QueryInterface` recognizes the public v0 `IGameInput`, `IGameInputReading`, `IGameInputDevice` and `IGameInputDispatcher` interface identifiers only on their corresponding object kinds; unknown identifiers return `E_NOINTERFACE` with null output.

The objects are backed by the deterministic host `xenora_gameinput` model rather than direct physical HID interception. XInput slot updates mirror one synthetic gamepad per slot. The session input router additionally mirrors a raw keyboard bitmap and accumulated mouse position/buttons into the same host model when the application publishes input. Keyboard scan codes are Xenora synthetic key positions, not translated Windows scan codes; because no keyboard-layout translation occurs, `GameInputKeyState::codePoint` remains zero. Mouse wheel Y is zero until the host ABI supplies wheel evidence. This is deterministic synthetic input plumbing, not Windows comparison evidence.

`GetCurrentReading`, `GetNextReading`, `GetPreviousReading` and `GetTemporalReading` retain immutable reading objects and use the public v0 gamepad, key and mouse layouts. Within one live reference lifetime, repeated retrieval of the same host reading or device returns the same nano-COM object address with an added reference, so guests can use the documented pointer-identity comparison. Gamepad buttons use the public GameInput bit assignments independently of the XInput bit order, triggers are floats in the inclusive zero-to-one range and sticks use signed normalized floats. Null outputs return `E_POINTER`, malformed object references return `E_INVALIDARG`, disconnected explicit devices return `GAMEINPUT_E_DEVICE_DISCONNECTED`, and absent readings return `GAMEINPUT_E_READING_NOT_FOUND` after the output is cleared. Keyboard output copies at most the caller's array length and reports the copied count; a null array copies nothing.

Reading objects can return a device object, and `FindDeviceFromId` accepts the app-local identifier embedded in `GameInputDeviceInfo`. Although the public v0 platform-object lookup was deprecated and documented as unimplemented, Xenora additionally accepts one of its own live device objects in `FindDeviceFromObject` as a bounded synthetic round trip; foreign platform objects still return device-not-found. Device info is a bounded synthetic HID-style description carrying vendor `0x045e`, product `0x0b12`, input-kind bits, keyboard/mouse/gamepad detail blocks and a printable display-name object. Device status reports connected and input-enabled, plus output-enabled for gamepads. `SetRumbleState` forwards low- and high-frequency float levels to the same XInput vibration path after saturating conversion to 16-bit motor units. Reading objects expose no raw HID report (`GetRawReport` returns false with a null report). Touch, motion, arcade-stick, flight-stick, racing-wheel and UI-navigation counts are zero in the host-only device model. Haptic playback, raw report creation/features/output, force-feedback effects, aggregate devices, platform handles/strings and OEM filtering return explicit unsupported or not-found results rather than pretending side effects occurred.

`CreateDispatcher` creates an `IGameInputDispatcher` whose `Dispatch` method pumps callbacks only while guest code reenters the dispatcher. Reading callbacks and device callbacks are registered with bounded capacity (64 total callbacks), support per-device and input-kind filters, generate initial blocking-enumeration connection events, receive Win64 arguments in registers and on the stack as required, and are skipped once `StopCallback` or `UnregisterCallback` takes effect. The v0 reading callback ABI is accepted exactly, including its floating-point `analogThreshold` position, but Xenora currently delivers every matching state-change reading and does not coalesce analog changes below that threshold. Callback readings are released after the callback returns, so retaining one requires an explicit `AddRef` as in normal COM. `OpenWaitHandle` is explicitly unsupported. Dispatch treats the public microsecond quota as the documented best-effort hint rather than a hard slicing contract: even a zero quota flushes the currently collected callback queue synchronously, and the method returns false once that queue is empty. There is no spontaneous host-thread callback and no reentrancy outside the interpreter/ARM64-DBT scheduler-controlled guest call path.

### Host input router

Each native application session owns one host input router, from the `xenora-input` crate (Campaign F, [#942](https://github.com/ranveersoni98/Xenora/issues/942)). The router is described in [the input campaign document](coordination/input-campaign.md). The app feeds it through the `xenora_session_input_*` functions:

- physical macOS key codes, up to `0x7F`, as presses and releases;
- relative mouse deltas and mouse buttons;
- focus changes;
- controller connections, each with a family number;
- optional profile text for a controller;
- raw GameController values (`xenora_controller_raw`): positional element bits, sticks from -1 to 1, triggers from 0 to 1, a vibration feature bit, and zeroed reserved bytes. These can come with battery evidence in the existing `xenora_xinput_battery` form.

`xenora_controller_recognize` turns a GameController product category and the presence of paddle and Share buttons into a family number. It uses the crate's exact-match rule, so the app does not carry its own copy of that rule.

`xenora_session_input_snapshot` writes the router's four slots in the `xenora_xinput_state` form without touching the guest, so a settings or test screen reads the same router that guest execution uses. `xenora_session_input_publish` installs those four slots into the running frame loop's XInput slots through the existing snapshot-and-battery path and mirrors the raw keyboard bitmap and accumulated mouse state into the GameInput host model in the same publish operation. Without a running loop it returns `XENORA_INVALID_STATE`.

Every argument is validated before any state changes. Unknown devices, out-of-range modes, families, key codes and buttons, non-finite deltas, malformed raw structures, malformed batteries and malformed profile text return `XENORA_INVALID_ARGUMENT`. A fifth controller returns `XENORA_LIMIT_EXCEEDED`.

A slot reports the vibration bit and battery evidence only in automatic and physical-only modes, and only when a controller owns that slot. A merged or keyboard-only slot reports neither. This is Xenora host policy.

The frame loop consumes this router when the native application publishes input. Physical-device authorization, macOS HID interception outside the application event path and independent hardware verification remain outside this contract.

### Guest heaps

`GetProcessHeap`, `HeapAlloc`, `HeapSize`, and `HeapFree` expose the
default synthetic heap. Allocations are at least 16-byte aligned and zero initialized.
A zero-size request allocates one byte. All heaps in an address space share a 64 MiB budget and a limit of
4096 live allocations. Heap and virtual allocations have distinct ownership.
`HeapReAlloc` preserves the retained bytes and zeroes newly added bytes.
It can move a block unless `HEAP_REALLOC_IN_PLACE_ONLY` is set. Failed
resizes preserve the original block. `HeapCreate` supports up to 256 growable private heaps with default flags.
The initial size is checked against the budget and backing is allocated on
demand. `HeapDestroy` frees all blocks owned by that private heap and
invalidates its handle. The default heap cannot be destroyed. See the [Windows heap API reference](https://learn.microsoft.com/windows/win32/api/heapapi/).

UCRT and the CRT heap API set expose `malloc`, `calloc`, `realloc`, and
`free` on the bounded default guest heap. `calloc` checks for size overflow.
`realloc(NULL, size)` allocates a new block, and resizing a nonnull block to
zero frees it. Allocation failures return null and preserve existing blocks.
Allocation failures also set the synthetic main thread's CRT `errno` to
`ENOMEM`. The runtime API set and UCRT expose `_errno`, `_get_errno`, and
`_set_errno` through a stable guest memory slot. Additional guest threads
and CRT parameter or new-handler callbacks remain unsupported. See
[Microsoft CRT allocation documentation](https://learn.microsoft.com/cpp/c-runtime-library/memory-allocation).

### Standard output and formatted printing

A hosted C program prints through the C runtime. Six services give it the
standard streams, and what it writes to `stdout` and to `stderr` is captured
where a host or a test can read it: `ServicesState::standard_output()` and
`ServicesState::standard_error()`.

| Service | Behaviour |
| --- | --- |
| `__acrt_iob_func(index)` | The `FILE` object of `stdin` (0), `stdout` (1) or `stderr` (2) |
| `__stdio_common_vfprintf(options, stream, format, locale, arguments)` | Formats with the arguments in the guest's `va_list`, writes to `stdout` or `stderr`, and returns the number of characters written. This is what `printf` and `fprintf` call |
| `fwrite(buffer, size, count, stream)` | Writes `size * count` bytes and returns `count` |
| `fputs(string, stream)` | Writes the string without its terminator and returns 0 |
| `fflush(stream)` | Returns 0. A null stream means every stream |
| `setvbuf(stream, buffer, mode, size)` | Checks the mode and size and returns 0 |

The standard streams are text-mode streams, so each line feed a program
writes is captured as a carriage return and a line feed, as the Windows
documentation of text mode describes. Function results count the characters
before that replacement. Output is never held back: `fflush` has nothing to
do and `setvbuf` only validates. Each captured stream keeps at most 16 MiB
(`MAX_CAPTURED_OUTPUT`).

The formatting engine (`crates/loader/src/services/crt_format.rs`) follows
Microsoft's "Format specification syntax: printf and wprintf functions" and
ISO C:

- Flags `-`, `+`, blank, `#` and `0`; a width and a precision as digits or
  `*`; size prefixes `hh`, `h`, `l`, `ll`, `j`, `z`, `t`, `I`, `I32`, `I64`.
- Types `d`, `i`, `u`, `o`, `x`, `X`, `c`, `s`, `p` and `%%`. An integer
  without a size prefix, and a `long`, is 32 bits. A null string prints
  `(null)`.
- Its output is compared with the host C library's `snprintf` on 2,600
  generated cases whose result ISO C defines
  (`crates/loader/tests/printf/reference.py`).

Documented failures return their documented result and set `errno` to
`EINVAL`: a null stream, format, buffer or string, and an invalid `setvbuf`
mode or size. An invalid format, which includes `%n` because Windows
disables it by default, also returns -1 with `EINVAL` and writes nothing;
on Windows the invalid parameter handler runs first.

The standard input is the bytes the host supplies before the run, read in
full by `xenora run` up to 1 MiB; more is a command-line error before
anything executes, never a silent truncation. A terminal, or fd 0 already
serving the diagnostic channel, means no input. Text mode applies when the
input is stored: a CR LF pair becomes one line feed, a CR alone stays. The
end-of-file indicator follows ISO C: a read that meets the end sets it, so
a last line without a newline sets it while one that ends at a line feed
does not. `scanf` is not provided. Wide input and output in the C locale are in the wide stream io section below.

Everything else that is not modelled stops the guest with the runtime-limit
fault and writes nothing, so that nothing is printed wrongly: the
floating-point types (`e`, `f`, `g`, `a`), wide characters and strings (`C`,
`S`, `lc`, `ls`), a locale object, option bits other than the three that do
not affect these conversions, a pointer that is no stream, writing `stdin`,
an index above 2, more than 1 MiB in one call, and output past the 16 MiB
bound.

Choices where the documentation leaves room, each marked in the source:
`%p` prints sixteen upper-case hexadecimal digits; `0` pads a character and
a string as it pads a number; a precision also limits `(null)`; `%#.0o` of
zero prints `0`, which is ISO C's rule. All six services are `partial`. None
of this has been compared with Windows.

### Wide stream io in the C runtime

`fputws`, `fgetws`, `fputwc`, `putwchar` and `getwchar` read and write wide
characters in the C locale: every byte is the wide character of the same
value, and a wide character above 255 cannot convert, so the write fails with
`WEOF` and `EILSEQ`. Streams carry the C orientation: the first io operation
on a stream fixes it byte or wide, and the other kind then fails — byte io on
a wide-oriented stream answers `EOF` or `WEOF`, wide io on a byte-oriented
one answers `WEOF` or null. This holds for the files and for the three
standard streams alike; mixing `printf` and `putwchar` on stdout is a
conflict, as it is in the CRT. The text-mode translations are the byte
streams' own. All five services are `partial`: there is one locale, the C
locale, and no multi-byte encoding. None of this has been compared with
Windows.

### Wide buffer formatting in the C runtime

`__stdio_common_vswprintf` formats into wide buffers: the syntax and the
conversions are the narrow engine's, with the wide family's turned-around
character and string types — `%c` and `%s` are wide, `%C` and `%S` narrow,
`h` forces narrow and `l` wide. Everything is counted in wide units. The
default behavior is the CRT's legacy one, measured against a mingw-w64
binary: truncation writes the count characters without a terminator and
answers -1, a null buffer answers -1 with `EINVAL` — there is no size query.
A program that sets the standard-snprintf option bit gets the standard rules
instead, as the narrow buffer forms implement them. The service is `partial`:
the wide printf forms for streams (`wprintf`, `fwprintf`) do not exist yet.
None of this has been compared with Windows.

### Files through the C runtime

`fopen`, `fclose` and `fgets` give a hosted C program files, and the output
services above (`__stdio_common_vfprintf`, `fwrite`, `fputs`, `fflush`,
`setvbuf`) accept a stream `fopen` returned as well as `stdout` and `stderr`.
The files are the ones on the in-memory `C:` drive described under
"Synthetic guest files": a file written through a C stream is the file
`ReadFile` reads, and the reverse.

| Service | Behaviour |
| --- | --- |
| `fopen(name, mode)` | Opens a file and returns its `FILE*`, or null with `errno` set. `r` needs the file to exist; `w` creates it or destroys its contents; `a` creates it and makes every write go to its end; `+` adds the other direction; `b` or `t` selects binary or text |
| `fclose(stream)` | Closes the stream and returns 0; `EOF` with `EINVAL` for a null stream |
| `fgets(buffer, count, stream)` | Reads up to `count - 1` characters, stopping after a newline, which it keeps, and adds a terminator. Returns the buffer, or null at end of file or on an error |
| `perror(message)` | Writes the message, `: `, the text for `errno` and a newline to `stderr`; only the text when the message is null or empty |

A stream is in text mode unless its mode has `b`: a line feed is stored as a
carriage return and a line feed, the pair is read back as a line feed, and
`CTRL+Z` ends the input. Names are ASCII, with either slash, in any case,
with or without `C:\`, as the drive accepts them.

`errno` after a failed `fopen`: `EINVAL` for a null or empty name or mode, a
mode this runtime does not open, and a name the drive rejects; `ENOENT` when
the file or its directory does not exist; `EACCES` for a directory; `EMFILE`
when 64 streams are already open; `ENOSPC` when the drive holds its 256
files; `ENOMEM` when the `FILE` object cannot be allocated. Output to a
stream that was not opened for writing, and reading one not opened for
reading, fail with `EBADF`; output the drive has no room for fails with
`ENOSPC`. A failed write writes nothing.

What is not provided, and what is Xenora's choice:

- **Not provided:** the mode characters `x`, `c`, `n`, `N`, `S`, `R`, `T`,
  `D` and `ccs=`, which are refused; `fread`, `fseek`, `ftell`, `rewind`,
  `ferror`, `fscanf`, and closing a standard stream, which stop the
  guest.
- **No buffering.** A write reaches the drive at once, so the rule that a
  `+` stream needs `fflush` or a seek between writing and reading does not
  apply.
- **No sharing.** A C stream is not a Win32 handle. It does not stop
  `DeleteFileW` or `MoveFileW`, and ignores a handle's sharing mode. After
  its file is deleted a stream's reads and writes fail with `EBADF`.
- **Choices:** the `errno` values above other than `EINVAL` for a null or
  empty argument, which is documented; an `a+` stream reads from the start;
  every `perror` text except "No such file or directory", which is the one
  Microsoft's page shows.

All four services are `partial`. None of this has been compared with
Windows.

**Positions and file operations (#493).** `_ftelli64`, `_fseeki64`,
`fgetpos` and `fsetpos` work on a stream `fopen` returned. A position is the
byte offset in the file on the drive, in text mode too, where each line feed
written is two bytes; `fpos_t` is the Universal CRT's `__int64`. `_fseeki64`
takes `SEEK_SET`, `SEEK_CUR` and `SEEK_END`; a position before the start, an
unknown origin and a null argument fail with -1 and `EINVAL`, and the
position is unchanged. A position past the end is allowed, and a write there
fills the gap with zero bytes. A text-mode seek to any offset is allowed,
where Microsoft guarantees only offsets `ftell` returned. Positions of the
standard streams are not modelled and stop the guest. `remove` deletes a
file: `ENOENT` when it is missing or the name is rejected, `EACCES` for a
directory or a file a kernel handle holds. `rename` moves a file's bytes to a
new name: `ENOENT` when the old name holds nothing, `EACCES` when a kernel
handle holds the old name or the new name exists or its directory does not,
`EINVAL` for a null or rejected name; renaming a directory is not modelled and
stops the guest. Neither is stopped by an open stream, whose later operations
fail with `EBADF`. `fseek`, `ftell` and `rewind` remain
unprovided here; #312 holds them. `remove` is `implemented`, the other five
`partial`.

**Temporary files (#493, last part).** `tmpfile` opens a stream for
reading and writing in binary on a file no other stream uses; closing the
stream deletes the file, as the Microsoft page says. `tmpnam` writes a
name no file on the drive holds, `tmp` and a decimal counter, into the
caller's buffer, or into a static buffer allocated once when the argument
is null, as the CRT keeps one. The counter never rewinds, so a name a
closed temporary file freed can come back — the page documents the same
for its names. Both are `implemented`. `freopen` is not served: its close
semantics on failure are unspecified beyond what the drive model can
answer honestly, and no fixture demanded it.

**The descriptor layer (#493, third part).** `_open`, `_read`, `_write`,
`_lseek`, `_close`, `_fileno`, `_isatty`, `_access` and `_unlink` serve the
POSIX-shaped half of the CRT. A descriptor is either a file `_open` made,
with its own state, or one `_fileno` gave out for a stream, in which case
it shares the stream's state as the CRT does: a write through the
descriptor moves where `fgets` reads, and closing it closes the underlying
file, leaving the stream dangling — undefined behaviour in C, a guest stop
here. The standard descriptors are 0, 1 and 2: `_read` consumes what the
host supplied, `_write` appends to the captured output, and neither can be
sought. Descriptors are the lowest free number, at most 8192: a standard
number the guest closed is free exactly as the CRT models, so the
close-then-open redirection idiom lands the open on the number just freed,
while an undisturbed one stays the standard stream's own. Text
mode translates CR LF both ways as the streams do. `_O_TEMPORARY` deletes
the file when the descriptor closes; the wide text modes are not modelled
and stop the guest; the hint bits change nothing. `_lseek` positions are
32-bit `long`s: a position no `long` holds is `EINVAL`. `_isatty` is always
0, as nothing here is a character device. `_access` treats the drive's
files as readable and writable, so only existence decides. `_unlink` is
`remove` by another name. All nine services are `implemented` except
`_open`, which is `partial` for the wide modes.

**The secure open and the stream indicators (#493, second part).**
`fopen_s` is `fopen` through a pointer: the error number is the result and
`errno` at once, and the pointer holds null whenever the call does not
succeed, as Microsoft's page says. A null or empty argument is `EINVAL`,
and the invalid parameter handler is not modelled. A file stream keeps the
end-of-file indicator ISO C defines: a read that meets the end (or the
CTRL+Z of a text stream) sets it, and `feof` reports it for file streams as
it already did for the standard input. `clearerr` clears the end-of-file
and error indicators. Nothing raises the error indicator yet, as a failed
read or write reports its `errno` at the call. `clearerr` is `implemented`;
`fopen_s` is `partial` for the unmodelled handler.

**The C time services (#459, package 5).** `_gmtime64`/`gmtime`,
`_localtime64`/`localtime`, `_mktime64`/`mktime`, `asctime`, `_ctime64`/
`ctime`, `asctime_s`, `_ctime64_s`/`ctime_s`, `clock`, `_difftime64`/
`difftime` and `strftime` come in through `api-ms-win-crt-time-l1-1-0.dll`.
The calendar arithmetic is exact (Hinnant's public-domain civil
conversions). The machine's clock is UTC throughout: Xenora has no answer
for what zone it stands in, so local time is UTC, `tm_isdst` is 0, and
`mktime` composes what `gmtime` breaks down. The CRT's shared static
buffers are reproduced: one `struct tm` for `gmtime`/`localtime`, one
string for `asctime`/`ctime`. `clock` reads the injected clock's
performance count in milliseconds. `strftime` covers the documented C
locale conversions and copies unknown ones verbatim. Times before 1970 or
after 3000 are `EINVAL`, as the Microsoft pages say. All `implemented`.
`FileTimeToLocalFileTime` is the identity under the UTC clock (`partial`).
`GetDateFormatW` and `GetTimeFormatW` belong to the locale package and are
not served.

**UCRT random numbers and wall-clock seconds (#1393).** The utility API set
`api-ms-win-crt-utility-l1-1-0.dll` and `ucrtbase.dll` share the same `rand`
and `srand` state per guest thread. Each thread starts with seed 1 and
reseeding makes it repeat the same sequence of values from 0 through 32767.
The legacy `msvcrt.dll` generator has its own state. These are deterministic
pseudorandom sequences for C compatibility. [Microsoft `rand`](https://learn.microsoft.com/en-us/cpp/c-runtime-library/reference/rand) and [Microsoft `srand`](https://learn.microsoft.com/en-us/cpp/c-runtime-library/reference/srand).

`_time64` through the time API set and `ucrtbase.dll` returns signed UTC
seconds since the Unix epoch from the injected wall clock. A non-null
destination receives the same eight-byte value. The conversion truncates
subseconds toward zero and follows the Windows SDK 10.0.22621 UCRT
cutoff of 32,536,799,999 seconds. Beyond the cutoff it returns and stores
`-1`. Microsoft Learn documents calendar support through December 3000.
The original AMD64 guest tests check both module routes and compare the
guest's full-width output against explicit clock vectors.
[Microsoft `_time64`](https://learn.microsoft.com/en-us/cpp/c-runtime-library/reference/time-time32-time64),
[SDK time calculation](https://github.com/reactos/reactos/blob/04e0dc4a7a18bb1ab69f7ae9720259786025c530/sdk/lib/ucrt/time/time.cpp#L28-L91), and
[SDK bound](https://github.com/reactos/reactos/blob/04e0dc4a7a18bb1ab69f7ae9720259786025c530/sdk/lib/ucrt/inc/corecrt_internal_time.h#L90-L103).

**The wide conversions and classification (#459, package 6, first
part).** `mbtowc`/`wctomb`/`mblen`/`mbstowcs`/`wcstombs`/`mbsrtowcs`/
`wcsrtombs` through `api-ms-win-crt-convert-l1-1-0.dll`, and `iswctype`,
`iswalpha` and its siblings, `towlower`/`towupper`, `wcsncat` and
`_wcsdup` through `api-ms-win-crt-string-l1-1-0.dll`. The C locale is the
only one the emulator has, and its multibyte encoding is documented as
the answer: every byte is the wide character of the same value,
zero-extended, and a wide character above 255 fails the conversion with
`EILSEQ`. The restartable forms have no shift state to keep and say so.
They check output capacity before reading the next source unit: exact
capacity leaves the next unit unconsumed, copying the terminator clears the
source pointer, sizing queries make no source progress, and an
unrepresentable wide unit is left as the next input unit. These progress
rules follow [WG14 N2310 section 7.29.6.4](https://www.open-std.org/jtc1/sc22/wg14/www/docs/n2310.pdf).
The classification is the ASCII table, through `iswctype`'s bits — the
form mingw-w64 actually imports, as the `isw*` macros inline to it. All
`implemented`. The wide stream operations and the wide printf forms are
the rest of package 6 and are not served yet: they need the stream
orientation machinery, which is their own work.

### CRT integer conversion

UCRT and the CRT conversion API set expose strtol, strtoul, wcstol, and
wcstoul with 32-bit Windows long results. The parser supports C-locale
whitespace, explicit bases 2–36 and automatic base selection, and writes
the first unparsed guest address to a supplied end pointer. Overflow
clamps the result and sets ERANGE. Scans have a 1 MiB input budget. The long-long variants and
Microsoft's _strtoi64, _strtoui64, _wcstoi64, and _wcstoui64 apply the
same rules with 64-bit results.

### The narrow file services

The narrow forms of the directory, move, copy and find services read UTF-8
paths, coherent with the process code page, and share one implementation
and one drive with the wide forms: a file written through one width is the
file read through the other. `CopyFile` onto itself is a sharing violation,
`GetFullPathName` resolves relative names against the synthetic root -
there is no current directory yet - `SetFileAttributes` accepts only the
normal and archive bits because the drive keeps no attribute state, and
`GetTempFileName` answers unique names within a run. Nothing was compared
with Windows.

### The legacy memory services

The legacy `GlobalAlloc` compatibility path returns a process-heap pointer
for the supported flags. Fixed `LocalAlloc` allocations are also process-heap
pointers. `LocalFree` accepts these pointers, including buffers returned by
`FormatMessage` in allocate mode.

`LocalAlloc(LMEM_MOVEABLE)` returns a distinct handle. A zero-size
allocation creates a discarded object with no backing block. `LocalLock`
returns the current backing address and increments the lock count.
`LocalUnlock` clears last error when the last lock is released.
`LocalHandle`, `LocalSize` and `LocalFlags` expose the pointer mapping, size
and lock or discard state.

`LocalReAlloc` keeps a movable handle across resizing, discard and
rehydration. A locked block cannot be discarded. Resizing without
`LMEM_MOVEABLE` keeps a locked block in place. A failed resize preserves
the original contents and handle. Attribute-only reallocation with
`LMEM_MODIFY` remains unsupported.

`LocalFree` also releases locked or discarded movable objects. Freeing
null succeeds. Invalid or stale handles are returned unchanged with
`ERROR_INVALID_HANDLE`. The movable table holds up to 1,024 objects with up
to 255 locks each. [Microsoft global and local memory functions](https://learn.microsoft.com/windows/win32/memory/global-and-local-functions)

### Error reporting

`FormatMessage` reads the system table for the error codes the synthetic
services produce, in en-US, with the trailing newline real messages carry.
Insert sequences expand string and numeric specifiers; the arguments are
read as a flat array of machine words, so floating point inserts are not
formatted. The allocate form allocates from the process heap and the memory
is released with `LocalFree`, as documented. Unknown identifiers fail with
the missing-message error; module tables do not exist yet and
`FORMAT_MESSAGE_FROM_HMODULE` is refused as unsupported. `SetErrorMode`
stores and exchanges the mode even though no error dialogs exist. Nothing
was compared with Windows.

### The environment block

The environment is empty, so expansion is the identity - the documented
result when no variable is defined. `ExpandEnvironmentStrings` counts the
terminator in both its success return and its required-size answer.
`GetEnvironmentStringsW` hands each caller its own copy of the empty block
from the process heap, because the documentation requires the caller to
free it.

### The simulated machine

`GetVersionEx` reports a Windows 10 era NT workstation, coherent with the
GDK-era programs the runtime hosts; it is simulated, not measured.
`GetWindowsDirectory` and `GetSystemDirectory` answer the synthetic drive's
layout, the computer name is XENORA, and the processor topology is one core
in one package in one group, coherent with the count `GetSystemInfo`
reports. Numa, cache and group relationships are not modeled yet:
enumerating them alone answers zero entries.

`GetLogicalProcessorInformation` returns the legacy topology array for the
same simulated one-processor machine: one NUMA node, one core and one package,
each with a processor mask containing only processor zero. It writes the
required 96-byte array length before reporting `ERROR_INSUFFICIENT_BUFFER`
when the caller's buffer is too small. Cache records are absent because the
fixed guest CPUID table publishes no cache data.

`IsProcessorFeaturePresent` answers from that fixed guest CPUID table, never
from the Apple host. The documented compare-exchange-double, time-stamp
counter and compare-exchange128 values answer true when their CPUID bits are
present. SSE, SSE2, AVX, AVX2 and unrecognized feature values answer false
because the synthetic CPUID does not advertise them as complete features.
Nothing was compared with Windows.

`FlushProcessWriteBuffers` is a partial synthetic barrier. Microsoft asks for
the write queues of the processors running the current process and promises
visibility between them. The guest runs on a deterministic cooperative
scheduler with no simultaneous processors, and the host has no processor queue
for Xenora to flush, so the service orders host-visible guest memory accesses
with a sequential-consistency fence and increments a process-local generation
counter. It does not issue an interprocessor interrupt or claim hardware memory
ordering. Nothing was compared with Windows.

### Threadpool work objects

The Win32 threadpool object family is registered as a bounded partial
synthetic service through `kernel32.dll` and the documented threadpool API
sets. The kernel32 threadpool surface is declared in the typed runtime-service
registry, while object membership, instances, deadlines and callback scheduling
remain in the handwritten scheduler-coupled implementation behind those thin
adapters. Xenora models pool handles and their minimum/maximum metadata,
`TP_CALLBACK_ENVIRON_V3` (`Size == 72`, version 3), cleanup groups,
`TrySubmitThreadpoolCallback`, work/timer/wait objects, `SetThreadpoolTimerEx`,
`IsThreadpoolTimerSet`, `SetThreadpoolWaitEx`, transient callback instances and
the documented return finalizers for events, mutexes, semaphores, critical
sections and runtime-loaded libraries. `CallbackMayRunLong` and
`DisassociateCurrentThreadFromCallback` update bounded instance metadata.
`CloseThreadpoolCleanupGroupMembers` remains blocked until running member
callbacks finish; without cancellation it also waits for outstanding members,
while cancellation removes callbacks that have not started. Closing prevents
member timers from rearming, invokes cleanup callbacks as per-object destructors
for current explicit members (and for still-pending simple submissions that were
canceled), and releases member objects before returning. The `Ex` timer/wait forms return
whether a still-pending callback was recalled. `DisassociateCurrentThreadFromCallback`
completes the object's wait accounting before the callback's return finalizers,
while the callback remains associated with its cleanup group until it returns.
The environment manipulation operations remain inline guest-side helpers as on
Windows; they are not invented kernel32 exports.

Callbacks still execute cooperatively on a guest scheduler thread rather than
on a host worker pool. In addition to explicit `WaitForThreadpool*Callbacks`,
the cooperative scheduler offers ready work when a guest thread reaches or
resumes a service wait/yield boundary, and timer deadlines participate in the
idle wake deadline. Therefore the common pattern of registering
`SetEventWhenCallbackReturns` and then waiting on that event completes in the
synthetic model. High/normal/low priority metadata orders ready callbacks within
the simple, work and timer classes, but there is no preemption, no host worker
concurrency, no parallel callback execution and no Windows-compatible pool load
balancing. The original PE32+ witness covers environments, finalizers,
cooperative event waits, timer/wait extension forms, cleanup drain/cancellation,
wait-timeout handling, runtime-library unload and negative cases on the ARM64 DBT
and interpreter.
No Windows comparison, game execution, or independent acceptance is claimed.

### Guest modules

The program's module handle is the base address its image was loaded at.
`GetModuleHandleA` and `GetModuleHandleW` return it for a null name, and
otherwise recognize the built-in Kernel32, KernelBase, UCRT and NTDLL
identities, registered API sets, the program name, static package images and
prepared guest modules admitted to the in-memory dynamic catalog. Names
compare without case; `.dll` is appended to a name without a dot, while a
trailing dot means exactly that extensionless name. Built-in handles are
identities without an image and are absent from PEB loader lists.

`GetModuleHandleExA` and `GetModuleHandleExW` also count a reference, pin the
module, leave the count alone, or find the module by an address. Pinning cannot
be combined with an unchanged count. The address may lie anywhere in the program's
image or in a registered guest module's half-open image range; a built-in module
contains only its handle. The program, static package images, Kernel32,
KernelBase and NTDLL stay loaded for their owning process; the UCRT is unloaded with its last reference unless it was
pinned. `FreeLibrary` releases only references that were counted.

`K32GetModuleInformation`, and `GetModuleInformation` of `psapi.dll`, give the
program's base, `SizeOfImage` and entry point. They refuse built-in modules with
`ERROR_NOT_SUPPORTED` and any process but the current one. Microsoft documents no
error codes for these functions; the ones used are Xenora's choice.

`GetProcAddress` resolves case-sensitive names and ordinals of built-in modules to
guest service trampolines. The catalog is built after every other standard service
is registered and leaves out stubs. The program's own export table is not read.
KernelBase exports only what Microsoft lists for it here. The services resolve
through the API sets on Microsoft's pages. No host library is ever loaded.

A crate-internal registration hook can admit an already prepared guest PE image
to the same catalog under its closed-world logical file name, base address,
half-open image size and retained export table. The hook performs no host file
search, loading, relocation, initialization or execution; the caller must already
have prepared the image. A registered module's handle is its base. Direct named
and ordinal exports resolve to `base + RVA` guest image addresses, never service
trampolines. Forwarder strings follow the package loader's documented last-dot
grammar, are limited to eight edges, and may terminate in another registered
guest module or in a captured built-in service export; only the service terminal
produces a service trampoline. `GetModuleFileName` answers the logical module
name, never a host path.

`RtlPcToFileHeader` searches the same loaded image ranges. A PC inside the
program image or a registered guest module's half-open image range answers that
image's base in both the return value and the output pointer; an address outside
those ranges answers null and clears the output pointer. A null output pointer
asks only for the return value, and an unwritable output pointer faults rather
than being ignored. Built-in service handles are identities without images and
are deliberately not PC containers. The API sets listed for the function on
Microsoft's page resolve to the same partial service.

Dynamic modules are process-resident in the current lifecycle model. Registration
adds one loader-owned reference and pins the image because unloading, unmapping
and reference-count teardown do not exist yet. A guest `FreeLibrary` can release
counted references, but it never unmaps the image or makes its exports invalid.
This is a documented deviation from Windows loader teardown, not a claim of full
`LoadLibrary` support: converting a guest load request into preparation and
registration remains later work. Original byte-built synthetic modules cover
handle identity, range containment, direct and ordinal exports, guest and
kernel32 forwarder terminals, the eight-hop bound, logical file names, collision
refusal and process-resident bookkeeping. `crates/loader/tests/modules.rs` runs
original C and C++ programs through the built-in service surface; nothing was
compared with Windows.

### Synthetic guest files

The runtime exposes an in-memory C: drive through CreateFileW, ReadFile,
WriteFile, GetFileSizeEx, and CloseHandle. It supports UTF-16 file and
directory names, ASCII case folding, synchronous I/O, per-open file positions, and
read/write sharing. SetFilePointerEx supports seeking from the beginning,
current position, and end. SetEndOfFile truncates or zero-extends writable
files at the current position. Seeks alone do not change file length.
SetFilePointer without a high pointer takes a signed 32-bit distance and fails
with `ERROR_INVALID_PARAMETER` when the new position does not fit in 32 bits.
A directory handle, the `NUL` device and a link opened as itself have no
content: size queries and end-relative seeks answer zero, SetEndOfFile refuses
them and a link refuses transfers. A handle whose file a temporary C runtime
stream or descriptor removed fails content operations with
`ERROR_FILE_NOT_FOUND`. These refusal codes are Xenora's choices, not compared
with Windows.
Paths cannot access host files. The drive supports
256 files and 16 MiB of data, with a 1 MiB limit per transfer.
CreateDirectoryW and RemoveDirectoryW manage up to 256 directories. Parents
must exist, and directories must be empty before removal. DeleteFileW
deletes closed files. MoveFileW moves closed files to an unused name under
an existing directory. GetFileAttributesW distinguishes files and directories.
Traversal components and device names are rejected.
FindFirstFileW, FindNextFileW, and FindClose enumerate a sorted snapshot of
direct children. The final path component accepts literal names, * and ?
wildcards, and *.* matches every name. Results include attributes, byte size,
and a UTF-16 name. Times and alternate names are zero. Up to 32 searches
can be open. Same-process file handle duplicates share the file position and keep the
original sharing reservation until the last duplicate closes. Access can
be reduced per handle. DOS wildcard edge cases, persistence, and
asynchronous I/O remain outside this subset.

### Event and semaphore signaling

The synthetic runtime supports unnamed manual-reset and auto-reset events
created with default security attributes. `SetEvent` signals an event,
`ResetEvent` clears it, and `CloseHandle` invalidates the handle.
`WaitForSingleObject` consumes an auto-reset signal once, leaves a manual-reset
signal set, and reports `WAIT_TIMEOUT` when a zero-timeout poll finds no signal.
Without an attached thread scheduler, a wait that would block returns `WAIT_FAILED` with `ERROR_NOT_SUPPORTED`; with one it blocks the calling guest thread ([guest threads](runtime/threads.md)).
Thread and event handles are distinct types in the same bounded table.
Event duplicates share signal state and keep the event alive independently.
A duplicate can retain or reduce its rights. Waiting requires synchronize
access, and setting or resetting requires modify-state access.

`WaitForMultipleObjects` supports immediate waits on up to 64 events or semaphores.
Wait-any selects the first signaled handle. Wait-all consumes auto-reset
signals only when every object is ready. Repeated handles and wait-all
aliases to the same event are rejected. The extended single- and multiple-
object wait APIs support the same immediate behavior when alerting is
disabled. Alertable calls and waits that would block return an unsupported
error.

`CreateSemaphoreA`, `CreateSemaphoreW` and their `Ex` forms support unnamed
semaphores and case-sensitive names within the guest process. Named creation
of an existing semaphore preserves its original count and maximum and sets
`ERROR_ALREADY_EXISTS`. `OpenSemaphoreA` and `OpenSemaphoreW` return a new
handle with the requested supported access mask or fail with
`ERROR_FILE_NOT_FOUND` when the name has no live handle. Closing the last
handle retires the name. Narrow names use the guest UTF-8 code page, and names
are limited to 260 UTF-16 code units.
`CreateSemaphoreW` also resolves through `api-ms-win-core-synch-l1-2-1.dll`.

A successful wait consumes one permit and requires synchronize access.
`ReleaseSemaphore` requires modify-state access, can return the previous
count and rejects a release above the maximum without changing the count.
All handles to the same semaphore, including duplicates, share the count.
Security attributes and handle inheritance remain unsupported. Names are
shared across the processes of the guest session. The explicit `Local\`
prefix aliases the unqualified session namespace, and a `Global\` prefix
names the machine-wide namespace as a distinct key in the same modeled
session; nested separators beyond the prefix are not modeled.
A spawned guest should close its own handles explicitly because its exit
does not sweep the shared backing object table.

See Microsoft's [semaphore creation](https://learn.microsoft.com/windows/win32/api/synchapi/nf-synchapi-createsemaphorew)
and [reopening](https://learn.microsoft.com/windows/win32/api/synchapi/nf-synchapi-opensemaphorew) documentation.

`CreateMutexA`, `CreateMutexW` and their `Ex` forms create unnamed mutexes,
optionally owned by the caller. Ownership belongs to the calling guest
thread, identified by its TEB. The owner can acquire the mutex again, and
each acquisition needs a matching `ReleaseMutex`. Another thread sees the
mutex as unsignaled. A release by a thread that is not the owner fails with
`ERROR_NOT_OWNER`. Waits, duplicates and wait-all treat mutexes like the
other waitable objects. A mutex whose owner thread ended
is reported once as abandoned.

See Microsoft's [event object documentation](https://learn.microsoft.com/windows/win32/sync/event-objects).

### Locks, one-time initialization and thread-local storage

These services keep their state in the runtime and key ownership by guest
TEB. With an attached scheduler a call that has to wait blocks only the calling
guest thread ([guest threads](runtime/threads.md)). Without one it stops the
guest with the runtime-limit fault (`IllegalInstruction(0xFE)`) rather than
reporting success. Guest code reaches that fault by entering a critical
section owned by another thread, acquiring a held SRW lock, or beginning a
one-time initialization that another thread has pending.

- Critical sections use the x64 `RTL_CRITICAL_SECTION` layout from
  `winnt.h`. Initialization writes the 40-byte structure. `LockCount` is -1
  when free and -2 when held, also while threads wait; the runtime also updates `RecursionCount` and
  `OwningThread`. The owner may enter recursively. `TryEnterCriticalSection`
  returns FALSE when another thread owns it. Leaving a section the caller
  does not own, or using one that was never initialized, stops the guest.
  The runtime holds up to 4,096 sections.
- SRW locks allow any number of shared holders or one exclusive holder. The
  try forms return FALSE instead of waiting. Exclusive acquisition is not
  recursive. Releasing a mode the caller does not hold stops the guest.
- Condition variables check that the caller holds the named lock. A
  zero-timeout sleep returns FALSE with `ERROR_TIMEOUT` and leaves the lock
  held in its original mode. With a scheduler, longer sleeps release the lock,
  block and return with it held again: TRUE when woken, FALSE with
  `ERROR_TIMEOUT` otherwise. `WakeConditionVariable` wakes the thread that has
  slept longest, and `WakeAllConditionVariable` wakes all. A wake-up with no
  sleeper is not remembered. Sleeping with a section entered more than once
  stops the guest. Without a scheduler longer sleeps return
  `ERROR_NOT_SUPPORTED`.
- `InitOnceBeginInitialize` and `InitOnceComplete` support the synchronous
  mode, `INIT_ONCE_CHECK_ONLY` and `INIT_ONCE_INIT_FAILED`. The completed
  context is stored in the `INIT_ONCE` word, so later calls read it back.
  Asynchronous mode returns `ERROR_NOT_SUPPORTED`. `InitOnceExecuteOnce`
  calls the guest initializer once with the object, the parameter and a
  context pointer. A FALSE result, or a context that uses the two reserved
  low bits, leaves the object uninitialized so a later call can retry.
- Interlocked SLists use the x64 `SLIST_HEADER` layout. The low 16 bits hold
  the depth, and bits 4 to 63 of the second quadword hold the first entry.
  Headers and entries must be 16-byte aligned. Updates are atomic with
  respect to other services. They are not atomic with respect to guest
  instructions that modify the header directly on another host thread.
- TLS provides the documented 1,088 indexes and remains thread-local. FLS
  provides the 128 `FLS_MAXIMUM_AVAILABLE` slots defined in the MinGW-w64
  headers. New indexes read as zero everywhere, and successful `TlsGetValue`
  calls clear the last error; `TlsGetValue2` leaves it unchanged. Values live
  in the runtime, not in the TEB `TlsSlots` array, so guest code that reads
  the TEB directly does not see them. On a thread that has not converted to a
  fiber, FLS values keep the existing thread owner key; after conversion they
  are isolated per fiber. `FlsFree` releases the slot, then calls its cleanup
  callback on the calling thread for each fiber or unconverted thread's
  nonnull value, in owner-key order.

### Win32 fibers

`ConvertThreadToFiber`, `ConvertThreadToFiberEx`, `CreateFiber`,
`CreateFiberEx`, `SwitchToFiber`, `DeleteFiber`, `ConvertFiberToThread` and
`IsThreadAFiber` implement a bounded user-mode fiber subset. At most 128
fiber objects exist in one guest process. Created fiber stacks are committed
whole, capped at 8 MiB and bracketed by inaccessible guard pages; the commit
size is validated but incremental stack growth is not modelled. `CreateFiber`
requires the calling thread to be converted first and reports
`ERROR_NOT_FIBER` otherwise. Repeating thread conversion reports
`ERROR_ALREADY_FIBER`; converting back when the current thread is not a fiber
reports `ERROR_NOT_FIBER`.

`SwitchToFiber` saves the suspended fiber at the documented service-return
continuation and restores the target in both the ARM64 DBT and the x86-64
interpreter. It preserves the Win64 nonvolatile integer registers and flags;
when `FIBER_FLAG_FLOAT_SWITCH` is set for a fiber it also preserves that
fiber's XMM6-XMM15, MXCSR and x87 state. Without the flag the floating-point
state deliberately remains the thread's current state, matching the documented
corruption hazard rather than inventing isolation. Fibers may be resumed by a
different guest thread; the runtime retargets the thread's TEB while keeping
the fiber context. `NT_TIB.StackBase`, `StackLimit` and `FiberData` (`teb +
0x08/0x10/0x20`) are updated on every conversion and switch, so
`GetCurrentThreadStackLimits`, the `GetCurrentFiber`/`GetFiberData` macros and
SEH stack walking observe the active fiber. Those two macros are header
macros, not extra exported kernel32 services; the witness reads the public
`gs:0x20` layout directly.

Deleting an inactive fiber releases its stack and runs nonnull FLS callbacks
for that fiber through the guest callback machinery. `ConvertFiberToThread`
does the same for the converted thread fiber. Deleting the currently running
fiber enters the existing thread-exit path, as Microsoft documents; deleting a
fiber active on another thread is refused explicitly instead of corrupting
that thread. A fiber start routine that returns reaches a sentinel and is a
guest ABI violation. Fiber state is process-local and no preemptive fiber
scheduling, APC, fiber-local storage in the TEB, sparse/commit-on-demand fiber
stack growth, Windows comparison or Xbox execution is implemented or claimed.

### System information, calendar time and sleeping

The guest sees a simulated machine described by `GuestSystemProfile` on
`ServicesState`, and never the host's hardware. `HostCapabilities::detect`
reports the Mac's logical processors, physical memory and page size
separately, for diagnostics.

- `GetCurrentProcessorNumber` reports virtual processor zero, consistent with the guest scheduler and affinity model (#1201).
- `GetSystemInfo` and `GetNativeSystemInfo` report an AMD64 processor
  (`PROCESSOR_ARCHITECTURE_AMD64`, `PROCESSOR_AMD_X8664`), 4 KiB pages,
  64 KiB allocation granularity and the x64 user address range
  `0x10000`–`0x7FFFFFFEFFFF`. The processor count comes from the profile and
  defaults to one, because guest code runs on one thread at a time. The
  processor level and revision are zero, because no CPU model is simulated.
- `GlobalMemoryStatusEx` requires `dwLength` to be 64. Guest physical memory is
  the virtual-allocation and heap budgets together, 128 MiB. Available memory
  and `dwMemoryLoad` reflect current guest allocations. There is no paging
  file, and the virtual totals cover the x64 user range.
- `GetSystemTime`, `GetLocalTime` and `GetSystemTimePreciseAsFileTime` read
  the injected clock. The guest time zone is UTC, so local time equals system
  time. `FileTimeToSystemTime` and `SystemTimeToFileTime` convert using the
  proleptic Gregorian calendar. They reject FILETIME values with the top bit
  set and invalid dates (years outside 1601–30827), ignore the day of week on
  input, and return `ERROR_INVALID_PARAMETER` without writing output.
- `QueryUnbiasedInterruptTime` reports 100 ns ticks since the service state
  was created.
- `Sleep` and `SleepEx` suspend the calling thread through the clock, so the
  mock clock advances instead of waiting. With a scheduler other guest threads
  run meanwhile, zero gives up the rest of the turn, and any duration is
  accepted. No APCs exist, so an alertable sleep always returns zero. Without a
  scheduler, `INFINITE` and sleeps longer than 10 seconds stop the guest with
  the runtime-limit fault, because a single guest thread could not be woken.

### Pointer encoding

`EncodePointer` and `DecodePointer` are exact inverses over a synthetic
per-process cookie derived from the guest process id. Public Windows
documentation does not specify a stable cookie algorithm, so Xenora chooses
XOR with a mixed process id followed by a 13-bit rotation and marks both
exports partial. Encoded pointers are stable within one guest process, differ
between process ids, and are not Windows-compatible values or cryptographic
protection. An original generated PE image imports both exports and round-trips
a pointer through the translated service path. Local Apple Silicon verification
only; no Windows comparison is claimed.

### Guest Windows Runtime system classes

The standard guest WinRT activation path admits explicitly registered
Foundation, Storage, Streams, JSON and Gamepad classes. Their Win64
interface views share a process-local reference count, weak reference
generation and owned HSTRING/task-memory outputs. The original Buffer
provider is retained. Generic interface IDs follow the documented WinRT
parameterized-interface signatures. IAsyncInfo, collection views and
iterators are separate queried interfaces. Async completion, observable
map notifications and cooperative Gamepad events use the existing
callback tasks. Storage uses only the existing synthetic drive and
authorized package mount, with live path-component validation.
See [Guest WinRT system classes](runtime/winrt-system.md).

### Services that call guest code

A service registered as a callback task can call guest functions before it
returns. The dispatcher reserves a base 72 bytes of guest stack below the
caller's return address. That space holds the callback's return address,
its 32-byte home area and 16 bytes of service scratch. Tasks can request
up to 32 additional integer argument slots, with the service scratch address
preserved. Alignment remains RSP at 8 modulo 16 on entry, as after a CALL.
The callback receives the four Win64 integer register arguments followed
by any declared stack arguments. It must preserve the Win64 nonvolatile
registers, or the guest stops with `ServiceAbiViolation`. The callback's RAX
is passed to the task, which either calls guest code again or returns a value
to the original caller with its RSP restored. Up to 32 callback frames may be
active. Callback entry points must be executable. The earlier one-shot
dispatch used by the GDK task queue is unchanged.

The CRT uses this for:

- `qsort` and `qsort_s`, which sort up to 1 MiB in place with a guest
  comparator. Elements stay in place while the comparator runs and are
  permuted once at the end. `qsort_s` passes its context as the first
  comparator argument.
- `bsearch` and `bsearch_s`, which return a pointer to a matching element
  or null.
- `_initterm` and `_initterm_e`, which call each nonnull entry of an
  initializer table in order. `_initterm_e` stops at the first nonzero
  result and returns it. Tables hold at most 65,536 entries.

- `_initialize_onexit_table`, `_register_onexit_function` and
  `_execute_onexit_table` manage `_onexit_table_t` tables. Their storage is
  on the default guest heap, and they hold at most 65,536 entries. Execution
  resets the table first, then calls the functions in reverse order of
  registration. `atexit` and `_crt_atexit` record process exit functions,
  which `_cexit` runs in reverse order and returns. `exit` runs them and
  then ends the process; see "PE32+ fixture startup" above.

Null comparators, null arrays with a nonzero count, and reversed or
misaligned tables would reach the CRT invalid-parameter handler. That
handler is not modeled, so these inputs stop the guest with the
runtime-limit fault.

API-set aliases follow Microsoft's
[Win32 APIs for UWP apps](https://learn.microsoft.com/uwp/win32-and-com/win32-apis)
listing: critical sections, SRW locks and mutexes use
`api-ms-win-core-synch-l1-1-0`; condition variables and one-time
initialization use `api-ms-win-core-synch-l1-2-0`; SLists use
`api-ms-win-core-interlocked-l1-1-0`; TLS uses
`api-ms-win-core-processthreads-l1-1-0`, with `TlsGetValue2` also in
`api-ms-win-core-processthreads-l1-1-8`; and FLS uses
`api-ms-win-core-fibers-l1-1-0`.

### Headless USER32 windows, messages and timers

The synthetic USER32 surface creates process-local ANSI and Unicode windows
with a bounded class table (`WNDCLASSEXA/W`), per-window private data
(`GWLP_USERDATA`, `GWLP_WNDPROC`, the styles and up to 256 `cbWndExtra`
bytes), window and client rectangles derived from fixed 96-DPI metrics, a
1920x1080 primary monitor, synchronous same-thread `SendMessageA/W`, and a
blocking `GetMessageA/W` loop fed by posted records, `PostQuitMessage` and
clock-driven `SetTimer`/`KillTimer` records. `DispatchMessageA/W` invokes a
validated `TIMERPROC` for timer records and the window procedure otherwise.
Cross-thread blocking `SendMessage` is refused with `ERROR_NOT_SUPPORTED`
rather than calling another thread's stack. Native window surfaces,
activation, hardware input, z-order, menus and cross-thread callback
return are unsupported. The exact entry points, synthetic geometry constants,
layouts and error codes are in
[USER32 windows, messages and timers](runtime/thread-messages.md). An
original PE witness runs through the ARM64 DBT and the x86-64 interpreter
on Apple Silicon; Windows comparison and independent acceptance are
pending.

The GDI32 portion of `ServicesState` owns process-local GDI objects, mapped
bitmap memory and headless RGBA8 window backing stores. USER32 owns
invalidation, device-context leases and paint callbacks. `BeginPaint`
receives a clipped context and Win64 `PAINTSTRUCT`, and `EndPaint` releases
the matching lease. Host-side `services::gdi32::window_frame` and
`window_frames` copy logical pixels for readback. `register_session_font`
admits supported TrueType data to the process-local font registry.
See [Guest GDI32 device contexts and USER32 painting](runtime/gdi32.md).

### C runtime startup configuration

A C program's startup code configures the C runtime before `main`. Ten
services record what it sets and return what their public documentation says.
The startup settings are declared in the typed registry
(`docs/runtime/services.md`). Each has the scope shown below.

| Service | Returns | Not provided |
| --- | --- | --- |
| `_set_app_type(type)` | nothing | Nothing depends on the type |
| `_set_new_mode(mode)` | the previous mode; -1 and `errno` `EINVAL` unless the mode is 0 or 1 | `malloc` never calls a new handler |
| `_configthreadlocale(request)` | the setting before the call (1 enabled, 2 disabled; a program starts disabled); -1 and `errno` `EINVAL` unless the request is 0, 1 or 2 | There is no locale |
| `__setusermatherr(handler)` | nothing | The handler is never called |
| `_set_invalid_parameter_handler(handler)` | the previous global handler, null at first | The two explicit invalid-parameter entry points use the global handler. Thread-local overrides are unavailable |
| `_set_fmode(mode)` | zero after writing the guest `_fmode` cell for `_O_TEXT`, `_O_BINARY` or `_O_WTEXT`; `EINVAL` with `errno` `EINVAL` for any other mode | The invalid-parameter callback and Unicode translation behavior are not modelled |
| `__p__fmode()`, `__p__commode()` | the address of the guest `int` `_fmode` (initially `_O_TEXT`, `0x4000`, as documented) or `_commode` (initially 0; its documentation gives no initial value) | Nothing reads either until stdio exists |
| `signal(sig, handler)` | the previous handler, `SIG_DFL` at first. Unsupported signal numbers return `SIG_ERR` and set `errno` to `EINVAL` | One table serves the process. The executable SEH filter delivers the two signals below |
| `SetUnhandledExceptionFilter(filter)` | the previous filter, null at first | Called at the end of an unhandled search (see "Structured exceptions and CPU faults"); no debugger or error-mode handling |

The UCRT and `api-ms-win-crt-runtime-l1-1-0.dll` provide
`_invalid_parameter_noinfo` and `_invalid_parameter_noinfo_noreturn`. They
call the installed global handler with five zero arguments. A returning
handler lets the ordinary call return. The nonreturning entry point
terminates even if its handler returns. Both terminate when no handler is
installed. Xenora models termination with `STATUS_INVALID_CRUNTIME_PARAMETER`
(`0xC0000417`). Existing CRT validations keep their service-specific error
paths. Fast-fail exceptions, debugger dispatch and Watson reporting are
outside this model.

The same runtime API set exposes `_seh_filter_exe` for compiled executable
`__except` filters. The default disposition and unrecognized exception codes
continue the SEH search. The handler table maps access violations to `SIGSEGV`
and both illegal and privileged instructions to `SIGILL`. `SIG_IGN` asks SEH
to resume and stays installed. A callable handler resets to `SIG_DFL` before
guest code runs and asks SEH to resume when it returns. Compiled AMD64
controls verify continuation and outer-handler paths on Apple Silicon.

The enclosing SEH dispatcher retains the exception context. Signal handlers
receive the signal number as their sole argument. Nondefault `SIGFPE` dispositions,
including `SIG_IGN`, stop with `InvalidUnwind`. The callback boundary supports
handlers that return to the filter. Process-wide signal state is shared by
guest threads.

`_fmode` and `_commode` share one 8-byte block allocated from the process heap
on the first call to either. `ServicesState::crt_app_type` and
`ServicesState::crt_user_math_error` let a host read the two values no service
returns. `signal.h` also defines `SIGBREAK` and `SIGABRT_COMPAT`, which the
documentation of `signal` does not list; they are refused, and whether Windows
accepts them was not checked. `memcpy` also resolves through
`api-ms-win-crt-private-l1-1-0.dll`, the API set the mingw-w64 runtime imports
it from. None of this has been compared with Windows.

## Guest audio path

`xaudio2_9.dll` exposes bounded XAudio2 engine and voice objects, deferred
operation sets, source/submix routing, validated linear PCM, Microsoft
RIFF ADPCM and IMA-ADPCM (`0x0011`, mono and stereo block decoding with
strict validation and bounded corruption behaviour). XMA2 (`0x0166`)
source voices accept a bounded mono, stereo, quad and 5.1 profile, with
incremental packet decoding, sample regions and loops, and grouped ownership
of fragmented submissions. The standalone WMA Pro decoder consumes configured
raw frames. See the [XMA2 playback contract](runtime/xaudio2.md#xma2-source-format-and-packet-decoding)
for its supported profile and synthetic verification limits. Voices and sends have
the documented state variable filters, and voice effect chains accept a
built-in volume meter, a built-in reverb and the XAPOFX equalizer, echo and
mastering limiter created through `xapofx1_5.dll!CreateFX`, all original
Xenora implementations; XAPOs implemented by a guest are refused.
`x3daudio1_7.dll` exposes `X3DAudioInitialize` and `X3DAudioCalculate`:
spatial matrices, distance curves, cones, Doppler and low-pass coefficients
for mono through 7.1 speaker masks, validated and oracle-checked; invalid
input is refused silently because the public calculate contract returns
void.
The scheduled loader reads guest audio through its memory
controller, renders 48 kHz stereo, and dispatches guest voice callbacks
at playback boundaries. The limited WASAPI default render endpoint uses
local COM activation and joins the same mix. The default render device also
offers loopback capture of the final mix, and a synthetic default capture
device which never opens the host microphone supplies silence or a bounded
signal loaded by a host harness. The native `xenora-audio` crate
uses an opt-in CoreAudio AudioUnit and a bounded atomic pull ring.

The scheduled 10 ms audio period is the only clock behind these streams. It
consumes render queues, records capture packets, advances the `IAudioClock`
positions and then sets the events of event-driven streams. In the host API,
`xenora_audio` owns the hardware-free `StreamClock`, `CaptureQueue` and
`SyntheticSource` types, and `ServicesState` exposes
`set_wasapi_capture_signal` and `run_wasapi_period` for harnesses.
The headless PCM capture and guest audio diagnostics remain available
through `ServicesState`. See the [guest audio contract](runtime/xaudio2.md)
for supported formats, guest ABI, reproducible tests and limits. Commercial
Xbox execution is unsupported.

## DirectSound and waveform audio

The [DirectSound and WinMM contract](runtime/dsound-winmm.md) admits bounded
COM render and capture objects, shared circular PCM buffers with independent
playback controls, fractional source-frame advancement, software spatial
controls and effect parameters. The cooperative guest scheduler advances a
separate 48 kHz stereo legacy mix, signals guest notifications and runs WinMM
function callbacks through callback tasks. `waveOutGetNumDevs` and
`waveInGetNumDevs` each expose one synthetic device; memory and guest-VFS
MMIO streams provide bounded RIFF chunk navigation. Host harnesses observe
retained PCM through `ServicesState::take_legacy_audio_samples`. DirectSound
capture receives synthetic loopback, while waveform capture supplies silence.
These are headless synthetic desktop API contracts with no physical audio
or Xbox compatibility claim.

## Host media synchronization and guest source reader

`xenora-media` provides a host-only synchronization primitive for decoded
video frames. Media time uses 100-nanosecond integer units. The master clock
is an audio sample clock between 8,000 and 384,000 Hz, converted with exact
non-accumulating integer arithmetic. Streams are bounded to twenty-four hours,
the clock clamps at the declared duration, and each audio-clock advance call is
bounded to ten minutes at the stream rate.

Decoded frames carry an opaque caller identifier, a nonnegative presentation
timestamp and a positive duration. The queue is bounded to at most 32 frames.
Validation rejects zero-duration or overlong frames, timestamp overflow, frames
outside the stream duration, regressed or overlapping timestamps, input after
end-of-stream and a full queue. `AvSynchronizer::evaluate` deterministically
returns waiting, paused, hold, present, drop, loop-restart or end-of-stream
states. A frame may be presented up to the configured lateness tolerance after
its nominal end and is dropped beyond it; a queued newer frame that is already
due supersedes a stale frame even inside that tolerance. The default tolerance
is 20 ms and the maximum is ten seconds.

Seeking is bounded to the declared duration, clears queued frames and requires
the caller to feed replacement frames. Finite and infinite looping restart the
clock at zero after end of input; zero-duration streams cannot loop. The type is
internally synchronized, cloneable, closeable and performs bounded work per
call. The crate additionally exposes a
canonical PCM16 WAV reader and native AVFoundation/VideoToolbox container
input. `NativeAvDecoder` returns hardware-decoded BGRA video in presentation
order and AAC/PCM audio as PCM16 on the edited container timeline; its bounded
seek resets both reader outputs and trims straddling PCM chunks with rational
arithmetic. File, index, reorder and sample bounds are documented below.

Guest `mfplat.dll` and `mfreadwrite.dll` services expose bounded Win64 COM
buffers, samples, media types, byte streams and source readers. The factories
read only synthetic `C:` or mounted `P:` VFS data, then synchronously decode
into a process-local bounded cache. Media-type negotiation supports RGB32,
ARGB32, PCM16 and normalized FP32; unsupported major/subtype combinations
fail explicitly. The reader exposes stream selection, timestamped samples,
container duration, flush and seek. An original PE32+ witness renders the
PCM through guest WASAPI and submits the video through DXGI, with local CPU
and headless native Metal validation. See [Host media synchronization and
guest Media Foundation](runtime/media-sync.md) for verification, limits and
supported public interface methods. Windows, Xbox and commercial-title
behavior remain unverified.

## Synthetic tiled textures

The texture crate reads original fixtures in an array-layer-major layout. Each
layer stores a consecutive mip chain. Within each mip, row-major 2×2 tiles store
four row-major Block Compression 1 (BC1) blocks, including slots beyond the
logical edge. The reader validates the full byte length, rejects padding
coordinates and can decode each logical block to sixteen RGBA8 texels.
The decoder uses bit replication to expand 5:6:5 endpoints and rounds integer
palette interpolation down. This layout is specific to Xenora fixtures. The block encoding follows the
[Direct3D BC1 description](https://learn.microsoft.com/en-us/windows/win32/direct3d10/d3d10-graphics-programming-guide-resources-block-compression).

`TiledBc1::linearize` strips the tile padding from one selected subresource
while retaining complete compressed blocks at logical image edges.
`cargo run --release -p xenora-texture --example bc1_linearize_bench` is the
bounded CPU benchmark for this path: it first re-derives the documented 2x2
tile layout independently and checks sampled blocks of a deterministic
2048x2048-texel payload plus an odd 20x12-texel footprint, verifies
`decode_bc1` against hand-worked Direct3D palette arithmetic, and only then
times seven fixed `linearize` and decode samples after two warm-ups, printing
per-run medians, minima and maxima. The payload, dimensions and sample count
are fixed so runs are comparable on one machine; the printed numbers are
host observations, not formal benchmark results and not GPU measurements.
`NativeCompute::read_tiled_bc1` checks the pixel budget and the Metal device's
BC texture capability, then uploads the selected blocks as a single
BC1 RGBA texture. A fixed Metal compute kernel reads each texel and returns
row-major RGBA8 words. The texture path uses authored MSL and takes its
input from the host fixture.

### Bounded RDNA 2 2D surface tiling (`xenora_texture::tiling`)

`SwizzleMode` (`Linear`, `Micro256BS`, `Block4KBS`, `Block64KBS`, `Block64KBZ`),
`ElementLayout` (`1`, `2`, `4`, `8`, or `16` bytes per element, including
compressed BC1/BC4 and BC2/BC3/BC5/BC6H/BC7 block sizes), and
`TiledSurfaceLayout` model single-subresource 2D software swizzle addressing:

- Tile extents partition the log2 tile byte size (`8`, `12`, or `16`) minus
  `log2(element_bytes)` into `x_bits = ceil(elem_bits / 2)` and
  `y_bits = floor(elem_bits / 2)`, with macro-tiles laid out row-major and
  intra-tile offsets using bit-interleaved Morton order (`x` LSB first for
  `*_S`, `y` LSB first for `Block64KBZ`).
- `detile_to_linear` and `tile_from_linear` validate non-zero dimensions,
  checked byte-count arithmetic, and exact backing slice lengths, and zero edge
  padding when packing partial macro-tiles.
- `TiledSurfaceDesc::pipe_bank_xor` requires `0`: hardware pipe/bank XOR seeds
  and `GB_ADDR_CONFIG` fuse permutations remain unimplemented and fail
  explicitly with `TextureError::InvalidLayout`.

### Bounded RDNA 2 tiled BC arrays and Metal GPU detiling

`TiledBcTextureLayout` composes the single-surface tiling model into a bounded
BC texture array. Layers are contiguous, mip levels are contiguous inside each
layer, and every mip is tiled independently as compressed blocks. This covers
BC1/BC4 (8-byte blocks) and BC2/BC3/BC5/BC6H/BC7 (16-byte blocks). Hardware
mip-tail packing, non-zero pipe/bank XOR seeds, depth/stencil tiling, and other
swizzle forms remain outside the contract. `TiledBcUpload::linearize_cpu` is
the separate CPU comparison path for one subresource.

### BC6H CPU block decoding

`xenora_texture::decode_bc6h_ufloat` and `decode_bc6h_sfloat` expand one
16-byte BC6H block to 16 row-major half-float RGB texels. All fourteen
defined modes decode: the four single-subset modes, the ten two-subset
(Microsoft modes 1 to 10) modes with their per-mode endpoint bit layouts,
32-pattern partition table and two anchor texels that store two index bits,
and the four reserved modes return zero as the specification requires.
Two-subset endpoints follow the transform, sign-extension and unquantization
rules of the Khronos Data Format specification, three-bit indices use the
3-bit weight row, and signed data keeps the documented negative-zero and
-infinity edge behaviour. Expectations come from hand-worked arithmetic and
from a known-answer file produced by a separate clean-room Python reference
decoder written from the same public specification, not by this crate; the
error type retains its `UnsupportedMode` variant for source compatibility
but the decoder is total over the defined modes. Agreement with the
specification is not agreement with console hardware.

`NativeCompute::detile_tiled_bc` performs the transform in Metal compute. One
command buffer contains one bounded dispatch per mip/layer. The trusted MSL
kernel reconstructs the same macro-tile and Morton element address for each
compressed block and copies its 8 or 16 bytes into a tightly packed linear
output. Tile padding is never copied. The pipeline accepts base dimensions up
to 4096 texels per axis, at most 64 subresources, 16,384 compressed blocks in
total and 64 MiB in either the tiled or linear payload. Values outside those
bounds fail before encoding.

`NativeCompute::upload_tiled_bc` allocates a native compressed 2D texture or
2D texture array with the same logical dimensions, mip count and layer count,
then uploads every GPU-detiled subresource. The upload currently uses Metal's
validated compressed-texture `replaceRegion` path from the shared compute
output after the detile command has completed; it is not a private-storage,
blit-only or zero-copy upload pipeline. This interface is a synthetic host
resource bridge. It does not define or interpret a console texture resource
format.

## Native Metal ray tracing (`xenora_metal::raytracing`)

A host interface for authored triangle geometry that builds Metal acceleration
structures and traces bounded ray batches from compute. The persistent
`PersistentRaytracingBackend` implements the same bounded tracing contract as
`xenora_ref::raytracing::SoftwareBackend` and backs the synthetic
[guest triangle ray tracing ABI](runtime/guest-raytracing.md) in
`xenora_graphics.dll`. These are Xenora layouts.

Persistent BLAS and TLAS handles remain live until destroyed. A TLAS retains
its listed BLAS objects and a rebuild replaces only the TLAS after success.
The persistent context limits live BLAS to 64, live TLAS to 16 and aggregate
Metal acceleration structure storage to 64 MiB. The software backend builds
median-split AABB hierarchies at both levels and uses binary64 ray and
triangle mathematics. Both backends reject exactly singular binary32 affine
transforms using an error-free determinant expansion. The guest ABI requires
finite interval endpoints. The persistent native adapter reports capability
at installation and compiles its intersection pipeline on the first valid
BLAS creation; the host context retains eager compile and validation.

### Capability

`NativeCompute::supports_raytracing` reports `MTLDevice.supportsRaytracing`.
`RaytracingContext::new` returns `RaytracingError::UnsupportedHardware` when it
is false; there is no CPU fallback. The property describes use of the Metal ray
tracing API. It does not say whether a GPU has dedicated ray tracing units, and
Xenora makes no claim about them.

### Inputs

Every request is validated in full before any Metal resource is created for it
and refused with a typed error. `TriangleGeometry::validate`, `validate_instances` and `validate_rays`
run these checks without a device.

| Request | Contract |
| --- | --- |
| Vertices | Three little-endian binary32 positions at the start of each stride; stride a multiple of 4 from 12 to 256; the last vertex may end after its position. 1 to 196,608 vertices. |
| Indices | 16- or 32-bit triangle list, 1 to 65,536 triangles, every index below the vertex count. Degenerate triangles are accepted. |
| Instances | 1 to 1,024, over 1 to 64 bottom-level structures. Row-major 3×4 object-to-world transform whose linear determinant has magnitude at least 1e-12; 8-bit visibility mask; opaque and disable-triangle-culling options. The list position is the reported instance id. |
| Rays | 1 to 65,536. Non-zero direction of any length; `0 <= t_min <= t_max`; `t_max` may be infinite; 8-bit mask. |
| Numbers | Positions, transform elements, origins and directions are finite with magnitude at most 1e18. |
| Allocations | A structure or build scratch size above 64 MiB reported by Metal is refused. |

### Builds and traces

`build_bottom_level` builds a primitive structure and can replace it with its
compacted copy. `build_top_level` builds an instance structure that keeps its
bottom-level structures alive. `trace` returns, for each ray in input order,
either no hit or the closest hit: the ray parameter `distance`
(`origin + distance * direction`), `primitive_id`, `instance_id` and the
barycentric weights of triangle vertices 1 and 2.

`TraceOptions` can cull front or back faces, following the Metal intersector's
default winding, and can skip triangles that are not effectively opaque;
otherwise every triangle is treated as opaque. No intersection functions are
bound. Persistent guest traces define facing in world space, including
a winding override for negative-determinant instance transforms. The original
host trace keeps Metal's default facing convention.

Each build, compaction step and trace commits its own command buffer and waits
for completion, so bottom-level builds have finished before a top-level build
starts, as the public `MTLAccelerationStructureCommandEncoder.h` requires.
Traces declare each bottom-level structure with `useResource`. A result record
that the kernel did not write, or that names a missing instance or primitive,
is an error.

### Evidence and limits

The reference in `crates/metal/tests/support/raytracing_oracle.rs` shares no
code or types with the module. It moves triangles into world space and applies
Möller–Trumbore in binary64. Rays within 1e-4 of a triangle edge, an interval
limit or a second hit, and grazing candidates, are counted as ambiguous and not
compared. On the other rays hit or miss, instance and primitive must match
exactly; distance (relative to `max(1, |t|)`) and barycentric weights within
1e-4.

Local synthetic evidence on one Apple M1 Max (macOS 27.2.1, Xcode 27.2) with
Metal API and shader validation: eight native tests passed. They cover a
hand-worked four-instance scene over three buffer layouts, a repeatable batch of
8,192 rays against 24 instances (2,347 hits and 5,840 misses compared, 5 rays
ambiguous, largest observed distance error 4.0e-6 and barycentric error
3.2e-5), compaction (90,880 to 34,816 bytes for 512 triangles, same results),
instance masks, interval limits, culling and opacity options, the triangle,
instance and ray limits, and recovery after refused requests. CPU-only tests
cover the input contracts and hand-worked answers of the reference.

The persistent adapter adds three focused native tests with class A local
evidence on the same Apple M1 Max, covering software/oracle trace parity
and replacement, world-space culling of reflected instances, count and
allocation budget refusal and recovery. The allocation test measured
11,535,104 bytes for each 65,536-triangle BLAS and admitted five under the
64 MiB cap; a sixth was refused, then destruction allowed a new build.
The PE witness tests also passed under the interpreter and the ARM64 DBT
with both backends (`CLAIM-GUEST-RAYTRACING-METAL`).
The [guest contract](runtime/guest-raytracing.md) specifies the record layouts
and evidence boundaries.

Not covered: an actual device without ray tracing support (the refusal is tested
through the capability check or absent adapter), any other Apple GPU, behaviour
exactly on a shared edge or interval limit, refit, motion,
curve or bounding-box geometry, intersection functions, ray tracing from render
stages, performance and Xbox behaviour. Independent acceptance is pending
(#2868).

## Persistent guest graphics resources (X9)

A separate fixed-base PE32+ test profile exposes `xenora_resource`. RCX
points to a readable, four-byte-aligned request of five little-endian
32-bit words (operation, handle, offset, length and kind). RDX carries a
guest data address for uploads and readback. Other operations require it
to be zero. Handle values encode a slot and generation. Every guest run
owns a separate eight-slot table. Slots can be reused only with a new
generation. Guest addresses and handles never expose host pointers.

| Operation | Request data |
| --- | --- |
| 1, create buffer | Length in bytes and kind 1 (compute words) or 2 (draw vertices). RDX points to initial data. |
| 2, update buffer | Handle, byte offset and length. RDX points to source bytes. |
| 3, destroy resource | Handle. A queued snapshot retains its bytes after destruction. |
| 4, queue compute | Handle, byte offset and length. The selected view binds the original translated XOR compute fixture. |
| 5, complete and read back | Exact result length and a writable RDX destination. |
| 6, queue draw | Handle, byte offset, length 96 and program ID 1 (constant color) or 2 (interpolated color). The input contains three float4 clip positions followed by three float4 colors. Readback is 4×3 row-major RGBA8. |
| 7, create texture | Length of compressed data in bytes. RDX points to eight descriptor words followed immediately by the compressed data. |
| 8, queue texture read | Handle, array layer in the offset field and mip index in the length field. Completion returns row-major RGBA8. |

The texture descriptor contains width, height, mip count, layer count,
format (1 for BC1), usage (1 for sampling), row pitch and slice pitch.
The row pitch is aligned to the eight-byte BC1 block size. Each mip
occupies one slice and uses the same pitches. Slices appear in mip order
within each layer. The whole descriptor and payload must occupy one
readable guest span. Textures are immutable. This is an original linear
upload contract for the test profile. Opcode 8 uploads the selected
subresource and uses an authored Metal texel reader.

Buffers and compressed texture payloads are limited to 4096 bytes.
Queueing captures one immutable view. Completion validates the guest
destination before submitting GPU work and waits for Metal before writing
the result. An update or destruction after queueing cannot change the
captured bytes. Guest exit drops resources and any queued view. Data persists
across guest calls in host memory and is uploaded to Metal for execution.
Persistent device allocations and GPU work in flight across guest calls
are outside this interface.

### Translated offscreen stages

`compile_graphics` decodes two original gfx1030 byte streams and links
one vertex position export, up to eight independent four-component parameter
exports PARAM0-7, and up to four contiguous pixel color exports MRT0-3, optionally with one MRTZ depth export whose X component is written to a Depth32Float attachment. A terminal null export permits a depth-only stage.
Buffer 0 supplies positions to
vertex vector registers 0–3 and buffer 1 supplies colors to registers 4–7.
The pixel stage can consume exactly the exported parameter slots attr0-7
through matching, adjacent interpolation phase pairs; unused or unexported
slots are rejected at link time. Every bounded MRT export carries VM; DONE
must be set only on the final pixel export in program order, matching AMD
RDNA 2 ISA guide Table 56. Color exports map to contiguous Metal
`[[color(0)]]` through `[[color(3)]]` fields. Parameter interpolation maps to
center-perspective interpolation in Metal.
The vertex stage supports a bounded set of 32-bit floating-point add and
multiply forms. Both stages support the VOP1 unary operations whose semantics
the compute path implements (the bitwise complement, bit reverse, bit scans,
binary32 rounding to an integral value, the binary32/integer and half-precision
conversions) and the VOP2 integer and bitwise operations. Both stages also
accept the declared default-field VOP3 `_e64` encodings of the 32-bit rounding,
bitwise, integer-to-binary32 and binary16 conversion forms, binary16 rounding,
fract and frexp, and FLR/RPI binary32-to-integer conversions. These forms lower through
the same expression builders as the compute path with values kept in dword SSA
slots and reinterpreted with `as_type`. Both stages also support the
default-field packed binary16 forms `V_PK_ADD_F16`, `V_PK_MUL_F16`,
`V_PK_MIN_F16`, `V_PK_MAX_F16` and `V_PK_FMA_F16`, plus the default-field
packed integer forms and the six integer dot products, all lowered through the
compute path's packed expression builders and dot helper kernels. The graphics
ABI also supports register and finite literal moves. Non-default selection, clamp or
negate fields, binary32 arithmetic in the pixel stage and unsupported stage
instructions or export combinations fail explicitly. The
Xbox graphics ABI, hardware-specific floating-point modes, unimplemented image instructions,
more than eight varyings, MRT4-7, compressed exports, stencil/sample-mask exports,
other export targets and non-centered/non-perspective interpolation remain
unsupported.

The linked compiler result reports the contiguous color attachment count,
whether the pixel stage exports depth or samples a texture, and the exact
required byte end for each of the four logical constant-buffer slots in each
stage. Vertex constant slots b0–b3 map to Metal buffers 2–5 and fragment
slots map to buffers 0–3. The merged four-slot byte extent remains available
for callers with a common stage binding. A sampled pixel fixture explicitly
waits for its image load before exporting. Both translated execution models
handle that operation synchronously under the bounded fixture ABI.
### Explicit graphics ABI

`xenora_shader::GraphicsAbi` names every input the translated stages may read:
vertex buffers with a slot, stride and input rate; vertex attributes with a
VGPR, buffer, byte offset and `VertexFormat`; constant buffers; scalar
constants; scalar buffers; and texture bindings. `compile_graphics_with_abi`
lowers a `GraphicsAbi` into MSL and `validate_graphics_abi` rejects duplicate
or out-of-range slots before lowering. The synthetic `compile_graphics` entry
point is unchanged and does not use this metadata.

The emitted vertex entry point takes `vertex_id`, `instance_id`, one
`device const uint* vertex_buffer<slot> [[buffer(slot)]]` for each vertex
buffer that has attributes, and one
`constant uint* scalar_buffer<slot> [[buffer(slot)]]` for each constant
buffer. The fragment entry point takes `VertexOutput input [[stage_in]]`, an
optional `tex<index> [[texture(index)]]` and `samp<index> [[sampler(index)]]`
pair for each declared texture binding, and the same constant buffers. Vertex
buffers fill consecutive VGPRs in attribute declaration order. Constant-buffer
contents and scalar constants come only from the caller; Xenora does not infer
Xbox root-constant, descriptor or register assignments.

`NativeCompute::render_geometry_rgba8` compiles this MSL, creates a render
pipeline with binding reflection, checks every used vertex and fragment binding
against the supplied streams, uploads the streams to shared Metal buffers,
binds vertex buffers in the vertex stage and constant buffers in both stages,
and records a triangle-list draw. Streams must be non-empty multiples of four
bytes, slots must be unique and at most 30, and the vertex count must be a
non-zero multiple of three up to 65,535. The result is tightly packed RGBA8
readback from the cleared target.

The loader's `GraphicsContext::create_rdna2_pipeline_from_native` creates a
pipeline only when an explicit-ABI compiler and translator are installed, and
`record_abi_geometry` requires exactly the declared vertex and constant
streams with sizes matching the ABI's stride and element count. A second
explicit-ABI draw in one frame is refused because the backend draw clears its
whole image and has no coverage mask to compose with an earlier draw.

## Graphics draw and blend contracts

`NativeCompute::render_indexed` issues one real `drawIndexedPrimitives` call
per draw (up to 16) on a 16- or 32-bit index buffer with a start index and a
signed base vertex, into an offscreen RGBA8 target. A draw can sample an
original BC1 texture uploaded natively. Before encoding anything it rejects
malformed draws; execution checks each draw in turn.

`NativeCompute::render_blend` draws up to 16 flat-coloured triangles in order
into an offscreen RGBA8 target. Each draw has its own colour write mask and
either blending disabled or separate RGB and alpha blend factors and
operations. Colours are compared per channel against expectations derived
independently from the public Metal blend equations.

`NativeCompute::render_depth` draws up to 16 triangles in order with an
optional `Depth32Float` attachment, a chosen clear depth and a per-draw depth
compare function. Colour and the stored depth are both read back.

`NativeCompute::render_rgba8_mrt` executes the same trusted translated
vertex/pixel MSL ABI as `render_rgba8`, but enables one through four contiguous
RGBA8 color attachments and returns each tightly packed readback in attachment
order. The caller chooses the attachment count; reflection-based validation of
that count against the shader is not yet implemented. Unwritten enabled
attachments keep their clear color. Formats other than RGBA8, sparse target
sets, independent clear colors, blending state and depth remain outside this
translated-shader convenience API.

`NativeCompute::render_graphics_pass` is the bounded native primitive prepared
for the guest constant-buffer and multi-target ABI. Trusted MSL may read up to
four constant buffers in each of the vertex and fragment stages; vertex
constant slots 1 through 4 are available because slot 0 carries positions,
while fragment slots 0 through 3 are available. A pass writes one through four
simultaneous color targets, each `RGBA8Unorm` or `RGBA16Float`, optionally with
a stored `Depth32Float` attachment. Dimensions are bounded by 1920×1080 and a
pass accepts at most 16 triangle draws. Color bytes are read back tightly
packed; RGBA16Float readback preserves the exact binary16 channel bits. The
pipeline is created with Metal binding reflection and every used constant-buffer
slot must have a corresponding bound pass constant before encoding; used
non-buffer bindings are rejected because this primitive does not bind textures
or samplers. Attachment-count reflection is still not implemented. Stored
depth is read back with a grid-stride compute dispatch, so depth readback is
not limited to the older 4096-word fixture dispatch. This is a trusted-MSL
primitive only: constant-buffer descriptors, guest command ordering and upload
or readback rings are not yet exposed to guest code.

`NativeCompute::render_translated_indexed_pass` executes one indexed draw
through the linked shaders into zero to four RGBA8 or R32Float targets. Each target takes a
clear value or an exact previous image, a color write mask, and its own RGB
and alpha blend equations. An optional depth attachment uses `Depth32Float`.
With stencil enabled the backend requires `Depth32Float_Stencil8` and reads
both planes back from Metal. Stencil comparisons use the masked reference and
stored byte, with independently selected front and back operations for stencil
failure, depth failure and success. The eight operations are keep, zero,
replace, saturating increment/decrement, invert and wrapping
increment/decrement. Scissor coordinates are half-open and bounded by the
target; an empty rectangle applies attachment loads and clears with no draw.
The extended interface requires separate stage constant bindings with exactly
the compiler's byte extents rounded up to 256-byte boundaries. It supports
one indexed draw per call, with triangle-list, triangle-strip and line-list topologies. Callers may feed the exact returned attachment images into the next call.

`xenora_ref::graphics::render_translated_draw` implements the independent CPU
reference with the same attachment and scissor contract. Pixel depth exports
are tested against the loaded depth before writes. The reference preserves
its bounded geometry rules, including clip W equal to one and rejection of
covered pixel centers exactly on a triangle edge. The native adapter uses the
shared typed draw inputs and reads its outputs directly from Metal. Both
renderers have exact known-answer tests for the four color targets, combined
depth and stencil, and independent stage bindings. This evidence is local to
Apple M1 Max (class A, `CLAIM-TRANSLATED-ATTACHMENT-METAL`).

The translated indexed draw input now also carries an absolute start instance,
instance count, optional float4 instance stream and up to four sampled texture
views per stage. Metal issues `drawIndexedPrimitives` with its instance count and base
instance and binds the compiler's instance stream only when required. Each
view has one through eight packed mips. RGBA8, BC1–5, BC7, R32Float and depth formats have bounded translated paths. The native adapter
uploads the view-relative chain and binds the point/linear sampler. BC1
palettes whose compressed native values are deterministically representable
use the native compressed format; other palettes are decoded to canonical
RGBA8 before native upload to preserve exact texels. The CPU reference
separately implements addressing, level selection and BC1 palette rules. The bounded translated shader samples explicit levels or
explicit derivatives, gathers view mip zero and queries view dimensions.
Binding reflection checks used textures, samplers, stage constants, instance
and diagnostic fault slots. A nonfinite sampling fault rejects the native
output before the guest's attachment commit. See the
[translated instancing and sampling ABI](runtime/guest-graphics.md#translated-instancing-mip-sampling-and-indexed-indirect-draws)
for the guest layout, resource states and atomic indirect batch boundary.


The extended compiler links texture dimensionality and comparison-sampler
requirements independently for vertex and pixel stages. It emits typed
Metal 2D, array and cube textures, including depth comparison textures.
Vertex sampling is explicit-level; the synthetic cube direction convention
and limited implicit comparison-level behavior are documented in the
[multipass guest ABI](runtime/guest-graphics.md#multipass-translated-graphics).
A terminal pixel `V_CMPX` lowers to conditional fragment discard, and an
`EXP NULL` stage enables depth-only fixed-function rendering. The translated
reference evaluates these operations and the configurable raster state.
`TranslatedSurfaceCache` retains native color and depth surfaces across
successive synchronous renders, reusing matching retained textures as
attachments or stage SRVs. It validates the current committed bytes before
reuse and bounds the retained surface set. No Xbox hardware or game
execution is established by this synthetic interface.

These passes are checked on the GPU with Metal validation against expectations
derived independently from the public semantics; synthetic fixtures only.

## Hosted C++ guests and the cooperative scheduler

`run_synthetic_startup` runs the guest's entry point directly on the calling
thread, so a guest that called `CreateThread` was refused with
`ERROR_NOT_SUPPORTED`: the thread services require a scheduler, because they
run a guest thread and let it wait for another.

`run_synthetic_startup_scheduled` runs the same startup under the
[deterministic cooperative scheduler](../crates/loader/src/scheduler.rs). The
entry point and every thread it creates take turns, one guest thread at a
time, and share one instruction budget. The state passed to it must be the one
the import registry was built with, because the scheduler finds the guest's
threads through it. A guest that exits the process still reports its own exit
status.

### Opt-in native parallel guest execution

`Scheduler::run_parallel` and `run_synthetic_startup_scheduled_parallel` are
experimental opt-in entry points; `xenora run --parallel-workers <1..=64>`
selects them for a single executable. The deterministic cooperative scheduler
described above remains the default and is unchanged. Parallel mode is not
schedule-deterministic: ready-thread order, wait retry timing and the aggregate
instruction cutoff may differ between runs. Package startup does not yet accept
the option.

The first integration uses one bounded native lease per guest thread and one
worker-local DBT engine and JIT arena per native worker; immutable translations
are not shared across workers. Every checked guest-memory access, atomic or
interpreter fallback, compilation/source-validation probe, fault transition
and host-service dispatch passes through a conservative process-wide memory
serialization boundary. Native translated arithmetic and other register-only
work executes outside that lock and may overlap on independent Apple Silicon
cores. Runtime services remain serialized by their existing state locks. This
is therefore a correctness-oriented memory model, not a page-granular or
lock-free guest-memory model, and no throughput improvement is promised.

Current parallel limitations are explicit: audio pumping is not integrated
into native idle dispatch; thread priority and affinity requests are not yet
modeled beyond admission eligibility; and the instruction budget is an opt-in
scheduling ceiling rather than the cooperative scheduler's exact deterministic
cutoff. Workloads that rely on self-modifying executable memory must use the
cooperative scheduler. Timed and event waits use
host deadlines plus a monotonic service-signal generation, but their ordering
remains a deliberate conservative integration boundary rather than a formally
verified realtime synchronizer.

Native direct block linking and indirect-branch prediction are disabled in
worker engines, so every block boundary re-enters the dispatcher and validates
the guest source bytes under the checked-memory lock. This is the conservative
cross-modifying-code boundary; it does not provide a realtime stop-the-world
retirement gate inside one already-entered translation. The fixed-total
multicore workload passes correctly with one, two, four and eight native
workers in local debug tests. Parallel-mode coverage also passes for the
lock-free-ring, MPMC-ring, Peterson/futex and mixed Win32/STL atomic-wait
witnesses. A local release sample on one Apple M1 Max (32 GiB, macOS 27.2.1,
ten logical cores; identical 65,536-item input, quantum 64, startup included,
five samples per point) had cooperative medians of 21.74, 21.87, 22.12 and
23.04 ms for one, two, four and eight guest workers, compared with parallel
medians of 21.49, 36.29, 66.27 and 65.26 ms for the same counts as native
workers. Parallel min-max spreads were 21.14-23.92, 35.62-37.67, 58.64-69.55
and 58.35-68.38 ms respectively. Thus the current conservative memory and
translation boundary is measurably slower for this memory-writing workload and
must not be cited as a speedup. It establishes real concurrent execution
capability, not yet an efficient page-granular memory model.

A hosted C++ guest additionally needs the C++ runtime services. `libstdc++-6.dll`
provides the scalar and array `operator new` and `operator delete` imports,
which reuse the same guest heap the C runtime's `malloc` and `free` use,
`std::string`'s out-of-line `_M_dispose` and `_S_copy`, and libstdc++'s error
paths. On the 64-bit Windows target the public Itanium C++ ABI names the array
forms `_Znay` and `_ZdaPv`; Xenora implements their allocation and release
contract, while any array cookie for a non-trivially destructible element type
is emitted by the compiler. Those error paths are noreturn functions: Xenora
implements no C++ exception machinery, so they stop the guest with the
runtime-limit fault instead of returning.

The scalar and array C++17 aligned allocation operators are also registered:
`_ZnwySt11align_val_t`, `_ZnaySt11align_val_t`, `_ZdlPvSt11align_val_t` and
`_ZdaPvSt11align_val_t`. The alignment must be a nonzero power of two. The
shared guest heap places the block at that alignment when it is representable,
including alignments above Xenora's 64 KiB allocation granularity, and release
uses exact block ownership: null deletion is harmless, while an interior or
foreign pointer faults instead of releasing memory. An invalid alignment makes
allocation return null with `EINVAL`; invalid aligned deletion stops the guest
without releasing the block. Sized aligned deletion, exception propagation and
`std::bad_alloc` remain unimplemented. An original no-CRT C++ fixture exercises
compiler-emitted scalar and array forms at O0/O1/O2/Os, distinct live blocks,
zero-size blocks, null deletion and an invalid-interior control. Local
verification only; no Windows comparison or independent acceptance is claimed.

`libgcc_s_seh-1.dll!__emutls_get_address` provides GCC's emulated
thread-local storage. The compiler emits a descriptor holding one variable's
size and alignment and passes the descriptor's address; the runtime returns the
calling thread's own block for that descriptor, so two guest threads never
share a thread-local variable.

`libstdc++-6.dll` also provides the three guard-variable services of the public
[Itanium C++ ABI](https://itanium-cxx-abi.github.io/cxx-abi/abi.html#guard-variables)
for thread-safe function-local statics. `__cxa_guard_acquire` reads one byte at
the aligned guest guard address through bounded guest memory: it returns 1 when
the caller takes ownership, 0 when the guard is already initialized, and -1 with
`ERROR_INVALID_PARAMETER` for a null, unaligned, unmapped or contended guard.
`__cxa_guard_release` writes the initialized byte and clears ownership;
`__cxa_guard_abort` clears ownership without writing it. Ownership is keyed by
guest guard address and the calling thread's TEB; no guest address is treated as
a host pointer. A release or abort by any other thread stops the guest with the
runtime-limit fault. Because the scheduler runs one guest thread at a time,
Xenora refuses contention and recursive acquisition instead of blocking; this
is a documented deviation from a general host ABI implementation. An original
no-CRT C++ fixture exercises the compiler-emitted guard calls and all three
services directly, and the hosted C++ fixture now uses the default thread-safe
initialization.

Microsoft x64 C++ EH3 is implemented for synchronous scalar throws and a
bounded ordinary class-object subset. Scalar by-value and reference catches
plus `catch(...)` can cross images. A simple non-inherited class object can
be caught by const reference or, when its metadata records trivial copying,
by value: the catch parameter copy is destroyed by the compiler catch funclet
and the original exception object is destroyed after the handler returns.
A scalar object active in a catch can be rethrown with `throw;`. Xenora
shares canonical heap storage among all active and selected handlers of that
exception and releases it after the last handler exits. Distinct synchronous
scalar exceptions can also be nested inside an active catch. The runtime
selects the innermost active scalar object, binds nested catch parameters in
the parent object frame used by compiler funclets, and restores the exact
saved context of an enclosing frame while unwinding out of a catch. The
parent and catch funclet must share nonzero handler and EH3 metadata. Ambiguous
recursive invocations of the same funclet are refused rather than selecting
the wrong object frame.
Copy-constructor metadata, inherited or virtual-base shapes, nested
non-scalar exceptions and consolidation cases remain explicit refusals.
Scalar metadata must describe one scalar with no destructor. Statically
linked mingw C++ fixtures exercise the guest's own GNU unwinder; loading
GNU runtime DLLs remains outside this implementation.

Microsoft x64 C++ FH4 implements a bounded compressed-table path for original
`__CxxFrameHandler4` guests. Xenora decodes and validates contiguous FuncInfo4,
unwind, try-block, handler and IP-to-state maps before using them. Catch
selection covers `catch(...)`, scalar catches by value or reference, class
catches by reference, qualification matching, cross-copy type-name equality,
and simple non-virtual base displacement. Catch object construction covers
trivial byte copies and a bounded guest copy-constructor call for by-value
class catches. The copy constructor runs before target unwinding can invalidate
the exception object. The unwind phase runs compiler cleanup funclets to the selected
target state, reuses the established frame/continuation machinery, supports
operandless rethrow while shared handlers keep one exception object alive, and
destroys that object after its final handler. A C++ exception reaching an FH4
`noexcept` frame terminates deterministically with process status 3 before any
cleanup outside that boundary. The same compiled hierarchy, by-value copy and
`noexcept` witnesses run through the hosted DBT startup path and through the
scheduler's interpreter engine. Malformed FuncInfo4 RVAs, illegal same-state
unwind transitions and inverted try-state intervals are deterministic
`InvalidUnwind` failures in both engines.
Separated FH4 state data, branch-and-bound tables, virtual-base adjustment,
throwing copy constructors, catch clauses inside noexcept frames, collided or
consolidated unwind dispositions and asynchronous SEH remain explicit boundaries. FH4 metadata are accepted only in
the contiguous compressed form emitted by the pinned public experimental Clang
witness toolchain; Microsoft compatibility is limited to those measured
witnesses and has not been compared with Windows or Xbox hardware.

## Guest graphics command path

`xenora_graphics.dll` exposes the graphics runtime to guest code, so a guest
program can author graphics work instead of receiving one fixed draw. The
exports cover device, command queue, command allocator and command list
creation; buffer and render-target resources; viewport, render-target, vertex
and index binding; draws; execution; framebuffer readback into guest memory;
and ordered destruction. Every export takes Win64 arguments, returns an
`HRESULT`, and passes generation-checked opaque handles, never host pointers.

A guest draw travels from the loaded executable through the import binding and
the service layer into `GraphicsContext`, out to a backend that renders
through the translated gfx1030 stages, and back as pixels in a render-target
resource the guest can read. The native Metal path crosses the existing
`BackendRenderer` closure boundary, so the loader stays free of a direct Metal
dependency and the deterministic software reference rasteriser remains the
default on a host without a GPU.

Destruction is ordered and enforced: a device outlives its queues, allocators,
command lists, resources, descriptor heaps, root signatures, fences and GPU
address reservations; an allocator outlives its command lists; a resource
outlives the recorded lists, descriptor views, mappings and failed submissions
that reference it; and a recording list must be closed before it is destroyed.
A descriptor heap or root signature still bound by a live list is held, and
destroying a heap clears its slots so the views stop holding textures. A failed
submission must be reset before the list runs again. A refusal is an explicit
error.

Descriptor heaps carry a monotonic revision. A descriptor rewritten or copied
after a table is recorded is the descriptor the draw reads at execution, and a
descriptor copied between heaps requires the same type and device. Guest GPU
virtual addresses are an explicit reservation and mapping model with bounds,
overlap, alignment and translation checks; no guest address is cast to a host
pointer and the model makes no Xbox page-table claim.

The separate `d3d12.dll` COM device path uses vtable slot 14 for
`CreateDescriptorHeap` and slot 15 for `GetDescriptorHandleIncrementSize`.
`XENORA_CXXX_HEAP_TRACE=1` logs the creation call with the selected input
layout, the guest return address, the descriptor pointer, the requested
interface ID in GUID text order, all eight descriptor words (the four after a
standard descriptor are informational and never validated), the returned
object, effective CPU base, HRESULT and rejection reason.
The input layout is selected explicitly, never inferred from the descriptor
bytes. `XENORA_CLXXII_HEAP_LAYOUT` chooses the session default:
`standard` for the public 16-byte `D3D12_DESCRIPTOR_HEAP_DESC`, or
`extended` for the experimental 32-byte candidate.
`XENORA_CLXXII_STANDARD_HEAP_CALLERS` and
`XENORA_CLXXII_EXTENDED_HEAP_CALLERS` take comma-separated guest return
addresses (hexadecimal with the `0x` prefix, or decimal) and override the
default per call site. Without these variables, the older
`XENORA_CXXX_EXTENDED_HEAP` switch keeps its historical meaning as the
session default. A caller that declares the standard layout owns exactly 16
bytes: the four 32-bit words for type, count, flags and node mask. Bytes
after the descriptor are not read to decide the layout and never widen
validation. A caller that declares the extended layout owns all 32 bytes:
those words followed by a 64-bit requested CPU address and 64-bit byte span.
A nonzero address must name a writable mapped range aligned to the
reported 32-byte increment, and the span must equal count times 32. A zero
address with an exact nonzero span allocates writable guest memory, released
with the heap. A malformed extended descriptor is rejected; it is never
silently reread as a standard descriptor. Heap ranges cannot overlap. The
descriptor contents remain in Xenora's checked
host-side slots; the guest address is used as the CPU descriptor handle.
Shader-visible heaps retain their existing GPU handle encoding. The
handle-return ABI of the heap-start methods is selected separately through
`XENORA_CLXXII_HEAP_HANDLE_ABI`: `rax` returns the eight-byte CPU and GPU
handles in `RAX`, and `out-pointer` writes them through the caller's output
pointer (the authored desktop fixture form). Without that variable, the older
`XENORA_CXXX_EXTENDED_HEAP` switch keeps its historical meaning. One ABI
serves every heap of the session, whichever input layout created it.
The 32-byte
layout is a candidate inferred from local traces, not a verified Xbox ABI.
The standard layout is the documented desktop contract.
COM heaps admit at most 2,097,152 descriptors, with sparse storage for large
empty heaps; the public `xenora_graphics.dll`
heap and root-table limits remain 64.

The same COM device path uses vtable slot 86 for the console
`CreatePipelineState` variant. `RCX` is the device, `RDX` points to a
`{SIZE_T Size; const void *pPipelineStateSubobjectStream;}` descriptor, `R8`
names the requested pipeline interface and `R9` receives the created object.
Xenora validates the IID, the descriptor size (a multiple of eight, at most
64 KiB), the stream's readable range and its non-overlap with the output
pointer before reading it. The public D3D12 subobject records are parsed and
duplicate or unknown records are rejected. The vertex and pixel bytecode
containers are ingested by the bounded console frontend, the input layout and
fixed-function state are validated, and the explicit graphics ABI is derived
from the declared inputs and user SGPRs. A pipeline object and its handle are
allocated only after the translator produced an executable pipeline; a
container without a native program, an unsupported architecture/state or a
missing translator returns an explicit unsupported result and leaves no
object. A null output pointer is refused. `XENORA_SLOT86_TRACE=1` reports each
descriptor, stream, container and creation decision.

The console `XDAT`, `XBCH` and `FSSM` records are Xenora's own authored
interpretation, not verified Xbox structures. See
[console shader containers and the Slot 86 pipeline](runtime/console-pipeline.md)
for their bounds, the explicit-ABI path and the current limits.

Null descriptor support is typed, and descriptor creation is a separate
capability from shader execution. A null SRV records its declared
`D3D12_SRV_DIMENSION` and DXGI format. The executing pipeline performs a 2D
float `Texture2D.Sample`, so a null view binds only when its dimension is
`TEXTURE2D` and its format is a float sampling format. An integer format such
as `R32_UINT` is rejected with an explicit unsupported binding error rather than
being sampled as zero. `D3D12_SRV_DIMENSION` value 11 is the raytracing
acceleration-structure view, not a buffer view; it is recognised and rejected
explicitly. `XENORA_CXXXVI_NULL_HEADER=1` admits the experimentally observed
all-zero null SRV/UAV union, and every union word defined by the view dimension
must be zero. The UAV description is read with the documented per-dimension
union size, so only the active `D3D12_*_UAV` member is compared; `BUFFER`
dimension 1 is included in the experimental null admission, and a non-NULL
resource keeps strict validation. A UAV destination must be an increment-aligned
slot in a `CBV_SRV_UAV` heap owned by the calling device.
Null render-target and depth-stencil descriptors can also be
created; binding or clearing one is a no-op. `XENORA_CXXXIX_SHADER_TRACE=1`
reports shader container magic, byte length, content fingerprint and pipeline
rejection fields. The fingerprint is a local pipeline-cache identity diagnostic,
not a signature or a security boundary.

The exact exports, arguments and limits are in the
[guest graphics command path](runtime/guest-graphics.md).

### Command list resource copies

A command list can copy bytes between two buffers, or copy a whole resource
into another one. Every copy runs in command order when the list executes, so
the draws recorded around it observe the copied contents: a draw recorded
before the copy reads the old contents and a draw recorded after it reads the
new ones.

| Command | Effect |
| --- | --- |
| `cmd_copy_buffer_region` | Copies `num_bytes` from `src` at `src_offset` into `dst` at `dst_offset`. Both handles must name buffers, they must differ, the destination must not be a guest-backed buffer, and each range must lie inside its own buffer; a range whose end overflows is out of range as well. A copy of zero bytes inside the buffers is recorded and does nothing. A copy between non-buffer resources, a copy within one buffer and a copy into a guest-backed buffer are refused with `GraphicsError::Unsupported`; a range outside a buffer is refused with `GraphicsError::CopyOutOfRange`. A refused copy records nothing. While a recording list names a buffer as a copy source or destination, the buffer cannot be destroyed (`ResourceLifetimeViolation`), as for every resource a recording list references. Copies into guest memory and a guest export are not provided. |
| `cmd_copy_resource` | Copies the whole contents of `src` into `dst`. Both must be distinct, nonempty buffers or single-subresource packed `R8G8B8A8_UNORM` 2D textures on the command list's device, with identical shape, storage size and format. The destination cannot have guest backing. A shape, byte-length or format mismatch returns `GraphicsError::CopyResourceMismatch`; unsupported resources, self-copies and cross-device copies return `GraphicsError::Unsupported`. A refused recording adds no command. At execution, the source must include `COPY_SOURCE` with only modeled read states and the destination must be in `COPY_DEST`, taking preceding barriers into account. Invalid execution state returns `ResourceLifetimeViolation` before writing the destination. A guest-backed source is read at execution and a failed read leaves the destination untouched. A copy into the bound RGBA8 render target replaces the reported frame; a subsequent draw composes over its texels. A recording list retains both resource handles. |

The handles are checked again when the list executes, so a resource destroyed
after the recording fails the copy with `GraphicsError::InvalidResourceHandle`.
`cmd_copy_buffer_region` copies between buffers only: there is no copy into
guest memory, and the command has no guest export yet, so it is not reachable
from `xenora_graphics.dll`.

The source contract follows Microsoft's public
[`CopyResource`](https://learn.microsoft.com/windows/win32/api/d3d12/nf-d3d12-id3d12graphicscommandlist-copyresource)
reference for whole-resource dimensions and copy states. The synthetic host
API implements a bounded subset: no region copies, format reinterpretation,
multisampling, additional mip or array slices, or guest export for this
command. A guest-backed source acts as an upload source in this model.

### Translated typed image loads

`NativeCompute::run_words_typed_image` executes a compiled gfx1030 compute
kernel containing the bounded non-NSA 2D `IMAGE_LOAD` or `IMAGE_LOAD_MIP`
forms. The input carries the same strictly validated linear RGBA8 unorm T#
shape as the sampling contract in words 0-7. The backend compares width,
height and mip count with the bound `MetalRgba8Texture` before dispatch. There
is no sampler descriptor, sampler binding or sample-domain fault word. The
kernel reads integer texels with Metal read access; Xenora's explicit bounded
contract returns zero for an out-of-range coordinate or mip. Other image
formats, dimensions, store operations, NSA and cache/modifier bits are
unsupported.

### Translated typed image stores

`NativeCompute::run_words_typed_image_store` executes a compiled gfx1030
compute kernel containing the bounded non-NSA 2D `IMAGE_STORE` or
`IMAGE_STORE_MIP` forms. The backend performs the same T# validation as typed
loads, binds the texture with Metal read/write usage, and provides a zeroed
fault word at `[[buffer(2)]]`. Generated MSL sets the fault when an active
lane uses an out-of-range coordinate or mip or non-finite store data; a
nonzero fault makes the dispatch an error. In-range finite components follow
Xenora's documented clamp/scale/round-to-nearest-even RGBA8 contract. Partial
DMASK selects which source VGPRs are read, while unselected channels are
zero-filled in the whole texel write as the public RDNA 2 text specifies,
with simultaneous same-texel stores outside the deterministic verified domain.
A typed store requires `s_waitcnt_vscnt null, 0` before dependent typed reads
or termination; the compiler emits a texture-memory barrier at that point.
Other image formats, dimensions, NSA and cache/modifier bits remain
unsupported.

### Translated bounded LOD-bias samples

`NativeCompute::run_words_sampled` also executes the bounded non-NSA 2D
`IMAGE_SAMPLE_B` form. Its address tuple is `(bias, u, v)`. The compiler accepts
it only for statically wave-uniform coordinates, where the derivative LOD is
zero in Xenora's bounded compute contract and the instruction bias becomes the
explicit Metal mip level. The bias must be finite, integral and in the validated
mip range; the sampler remains the existing point-filtered clamp sampler with
zero sampler LOD bias. Non-uniform coordinates, fractional bias and general
implicit derivative LOD computation are unsupported rather than emulated.

### Translated explicit-derivative samples

`NativeCompute::run_words_sampled` also executes the bounded non-NSA 2D
`IMAGE_SAMPLE_D` form. Its six-word address tuple is `(dudx, dvdx, dudy, dvdy,
u, v)`, following AMD's public `_D` derivative-register order. AMD's public
text does not define the exact hardware LOD arithmetic, so Xenora uses an
explicit bounded contract: each derivative component is scaled by the matching
base-level width or height, the largest absolute binary32 component must be a
positive exact power of two, negative powers clamp to mip zero, and nonnegative
powers must name an existing mip. Zero, non-finite, fractional-power and
out-of-range derivative footprints are refused through the existing sample-fault
word. Generated MSL samples with `level(mip)` after the same bit-level check;
it does not claim arbitrary hardware derivative rounding. Other dimensions,
formats, NSA, packed forms, cache modifiers and comparison variants remain
unsupported.

### Translated single-component gathers

`NativeCompute::run_words_sampled` also executes the bounded non-NSA 2D
`IMAGE_GATHER4` form. Its address tuple is `(u, v)`, the texture is mip zero
and DMASK must select exactly one R/G/B/A channel. Unlike ordinary samples,
the instruction always writes four consecutive destination VGPRs. Because the
public RDNA 2 text does not specify the order of the four returned texels,
Xenora explicitly defines its translation contract as the Apple Metal gather
order `(-,+)`, `(+,+)`, `(+,-)`, `(-,-)` with half-texel unnormalized deltas.
That contract is documented as Metal-compatible bounded behavior, not as
independently verified AMD or Xbox hardware ordering. Generated MSL uses
`texture2d::gather`, checks finite coordinates through the existing sample
fault word, and preserves destinations in inactive EXEC lanes. Multi-bit DMASK,
other formats or dimensions, explicit-LOD gather variants, NSA, packed forms
and cache/modifier bits are unsupported.

### Translated resource-information queries

`NativeCompute::run_words_typed_image` also executes a compiled gfx1030
compute kernel containing the bounded non-NSA 2D `IMAGE_GET_RESINFO` form.
The backend performs the same T# validation as typed loads. The query uses the
bound texture's Metal width, height and mip-count metadata; there is no
sampler or fault word. DMASK is limited to 0xf. For a valid integer mip the
destination order is width, height, depth and mip count, with depth one in the
bounded 2D domain. An out-of-range mip deterministically returns four zero
values under Xenora's explicit bounded contract because public RDNA 2
documentation does not define that case. Other formats, dimensions, partial
DMASK, NSA and cache/modifier bits are unsupported.

### Guest texture binding (descriptor tables)

`XenoraCreateTexture2D` and `XenoraCreateShaderResourceView` accept RGBA8
(`R8G8B8A8_UNORM`, 28) and BC1 (`BC1_UNORM`, 71). The view must match the
resource format. Guest textures have one layer, at most 512 by 512 texels. BC1
base dimensions must be multiples of four. Each mip uses rounded 4×4 blocks of
eight bytes in row-major block order without padding. Native compressed BC1
requires a device with BC texture support. Render targets remain RGBA8.

`XenoraCreateTexture2DFromDesc` and `XenoraCreateShaderResourceViewFromDesc`
add mip chains of up to eight levels, packed level 0 first, and views that start
at a chosen level. An authored textured draw samples the view's most detailed
level. Translated sampling can select all levels inside the view. See the
[guest service reference](runtime/guest-graphics.md#mip-chains) for the accepted
fields.

`GraphicsContext` supports one pixel texture binding for authored draws and up
to four paired slots for translated draws. Its host API supports the sampler
modes described below.
The guest `XenoraCreateSampler` export accepts point filtering with clamp, mirror or
mirror-once on U and V; W must be clamp. The legacy guest code `1` still means
clamp, not wrap. The export has no border-colour argument. Its descriptor-based
counterpart, `XenoraCreateSamplerFromDesc`, uses the public Win64 `D3D12_SAMPLER_DESC`
layout and native address codes, including wrap and border on U/V. Translated
samplers also support point/linear min/mag/mip filters and bounded LOD bias
and clamps. See the
[guest service reference](runtime/guest-graphics.md) for the accepted fields. Draws accumulate into the bound render
target: a draw contributes only the pixels its triangle covers, so earlier
draws remain visible until the next `SetRenderTargets` clears the target. This
applies to flat and textured draws. A draw samples only if a root signature
is bound. Draws without one keep the flat-colour path. The supported subset
is fixed. Anything outside it fails with `GraphicsError::Unsupported` when the
object is created, or with an error at execution. Invalid resource and
binding states fail before rendering. A backend or shader sampling fault
prevents attachment publication. Earlier successful draws in the same list
are retained, and a failed indirect batch restores its own preceding state.

| Object | Supported |
| --- | --- |
| `create_descriptor_heap` | Shader-visible `CBV_SRV_UAV` (0) or `SAMPLER` (1) heaps of 1–64 descriptors. RTV, DSV and CPU-only heaps are unsupported. |
| `create_committed_texture2d` | One level of `R8G8B8A8_UNORM` (28) or `BC1_UNORM` (71), 1–512 texels per side. BC1 sizes must be multiples of four. Rows are linear: 4 bytes per texel, or 8 bytes per 4×4 block. Xbox tiling is not handled. |
| `create_shader_resource_view` | A `Texture2D` view of a positive bounded mip range in a single-slice 2D texture, in the resource's format. |
| `create_sampler` | Standard point/linear minification, magnification and mip-filter combinations, wrap, mirror, clamp, border or mirror-once addressing, bounded finite LOD bias and ordered nonnegative LOD clamps. The authored draw path accepts point filtering and zero bias/minimum LOD. Border addressing accepts transparent black, opaque black or opaque white. Without border addressing the border color is ignored. |
| `create_root_signature` | Builds the same validated RTS0-shaped runtime model as the standalone payload path. The current executable shader ABI requires unambiguous pixel-visible SRV `t0` and sampler `s0` bindings in space 0 and supports additional translated slots 1–3. Tables may contain bounded multi-descriptor SRV or sampler ranges with explicit or `APPEND` offsets, and may include unused tables for other stages. Every range must fit within the 64-descriptor heap bound. Root constants, root descriptors other than one direct vertex-or-all-visible b0 CBV, CBV/UAV ranges, static samplers, root flags and range flags remain unsupported. |
| `create_root_signature_rts0` | Decodes and structurally revalidates a standalone RTS0 payload, rejecting trailing, gap or overlapping payload bytes. The live runtime enforces the same generalized bounded table contract as `create_root_signature`: unambiguous pixel `t0`/`s0` resolution, multi-descriptor SRV/sampler ranges, explicit/`APPEND` offsets, unused non-pixel tables and the 64-descriptor capacity bound. Root constants, root descriptors other than one direct vertex-or-all-visible b0 CBV, CBV/UAV ranges, static samplers, nonzero root flags and descriptor-range flags fail explicitly. The 64 KiB payload cap, parameter/range bounds, root-cost accounting and lifetime ownership are enforced by the shared codec/runtime path. |
| `cmd_set_descriptor_heaps` | At most one heap of each type. |
| `cmd_set_graphics_root_descriptor_table` | The base must be a GPU handle to a slot of the bound heap of the table's type, on the command list's device. The whole declared table, after explicit/`APPEND` range offsets are resolved, must fit in that heap from the base slot. Every shader-required descriptor selected from the table must be filled when a draw reads it. Changing the heaps or binding a different root signature clears every table. Setting the same heaps or the same root signature again keeps them. |

Descriptor handles follow D3D12 pointer arithmetic: the heap start plus
`index × GetDescriptorHandleIncrementSize` (32 here; guests must query the
value). `offset` returns `None` rather than carry into the next heap. CPU and
GPU handles are separate spaces. A textured non-indexed `DrawInstanced`
draws one instance of a triangle list with start instance 0, starting at any
vertex. Fewer than three vertices or zero instances draw nothing. The sampled texture must be in `COMMON` or a read-only state that includes
`PIXEL_SHADER_RESOURCE`. The software reference draws at most 262,144 pixels. Each vertex record holds a float4 position
at byte 0 and a float4 texture coordinate at byte 16, with a stride of at
least 32. A textured indexed draw uses the resolved index and base vertex
for both position and texture coordinate. Both paths render every complete
triangle and discard a trailing partial triangle.

The native backend receives a `TexturedDraw` with the bound level and must
bind it to fragment texture 0 and sampler 0, which are the `tex0` and `samp0` arguments of
the translated `image_sample_lz` pixel stage. The shared hosted Metal adapter
installs that renderer for both the CLI and XTRE: it uploads RGBA8 levels with
`NativeCompute::render_rgba8_sampled` and BC1 levels with
`NativeCompute::render_rgba8_sampled_bc1`, using the host command context's point-sampler address modes (clamp, wrap, mirror, border or mirror-once). Both textured entry points create their render pipeline with Metal binding reflection. Before encoding, used vertex bindings must stay inside the fixed positions/colors buffer contract and used fragment bindings must stay inside texture/sampler slot zero and the validated translated system bindings. Unbound sampled resources and other bindings are rejected explicitly. The extended indexed pass separately supports instance data, stage constants and up to four texture/sampler slots. This validates the translated shader against the backend binding contract, but it does not yet reflectively compare arbitrary guest root-signature layouts. The software reference has no
clipping or depth test. A pixel is covered when its centre lies inside or on
an edge of the triangle. The texture coordinate is interpolated affinely, so
`w = 1` is required, and point sampled with the sampler's address mode applied
to the texel index `floor(coord × size)`, where `size` is the texture width
along U and its height along V: wrap repeats the index with the period of the
texture, mirror reflects it with the period of twice the texture size, and
clamp limits it to `0 … size − 1`. Mirror-once takes the absolute value of
the coordinate, so the index is `floor(|coord| × size)`, and then applies the
same clamp. Border reads the border colour instead of a texel when the index
is outside the texture, and the colour is read when any border axis is
outside it. An unsupported sampler is refused instead of being sampled as if
it were clamped. It decodes BC1 with the spec-exact
`xenora_texture::decode_bc1`. Apple's hardware rounds BC1's two
interpolated palette entries differently (171/84 against 170/85, measured
on an M5 Pro), so the tests use endpoint colours only. Pipeline
state objects do not exist yet, so the backend, not the guest, chooses the
pixel shader. These entry points are not yet wired to guest imports.

### Scissor rectangles

A command list can set one scissor rectangle, which limits every later draw
in that list to the pixels it covers. The rectangle follows the public D3D12
rules: `left` and `top` are inclusive and `right` and `bottom` are exclusive,
so a pixel `(x, y)` of the target is written only when
`left <= x < right` and `top <= y < bottom`. Coordinates are signed and may
fall outside the target, which then bounds the rectangle; a rectangle with
`right == left` or `bottom == top` is empty and writes nothing.

| Command | Behaviour |
| --- | --- |
| `cmd_set_viewport` | Sets the width and height of the area a draw covers. Both are from 1 through 4096. |
| `cmd_set_scissor_rect` | Sets the one rectangle a draw is clipped to, with the inclusive and exclusive bounds described above. A rectangle with `right < left` or `bottom < top` is refused with `GraphicsError::InvalidScissorRect` and nothing is recorded. |

One rectangle is in force at a time: a later rectangle replaces the earlier
one, and the rectangle stays in force for the draws that follow it,
including across a render-target bind. A list that sets no rectangle is not
clipped at all. That is a deliberate deviation from D3D12, which requires a
rectangle to be set before a draw. No guest export sets a rectangle yet, so
the command list API is the only way to set one.

### Explicit render-target clears

A command list can clear a render target explicitly, in command order, the
way `ClearRenderTargetView` with no rectangles does. The clear fills every
texel of the target when the command is reached; the scissor rectangle and
the viewport do not limit it, and the draws recorded after it compose over
the cleared texels.

| Command | Effect |
| --- | --- |
| `cmd_set_render_targets` | Binds the colour target and sets the colour that the bind clears it with. |
| `cmd_clear_render_target` | Fills every texel of `target` with `color` when the command is reached in the list. A clear of the target that is currently bound also replaces the frame the execution reports, so a list that only clears still shows the cleared colour; a clear of a texture that is not bound changes only that texture, and a later `cmd_set_render_targets` starts a new cleared frame as it does today. The target must be a nonempty, single-subresource `R8G8B8A8_UNORM` 2D texture on the list’s device. Unsupported targets record nothing. The command checks `RENDER_TARGET` state at execution, after any preceding barriers. An unknown target is refused with `GraphicsError::InvalidResourceHandle`. Rectangles, depth and stencil clears and float colours are not supported. A texture a recording list names in a clear cannot be destroyed while the list records, as for every resource a recording list references. The command has no guest export, so it is reachable only through the command list API. |

## Bounded GPU workload resource budget

This is the consolidated description of the resource limits implemented today
across the guest graphics command path, the persistent X9 resource profile,
native compute submission and staged texture upload. It cross-references the
[guest graphics command path](#guest-graphics-command-path),
[guest texture binding](#guest-texture-binding-descriptor-tables),
[persistent guest graphics resources](#persistent-guest-graphics-resources-x9),
[synthetic tiled textures](#synthetic-tiled-textures), [graphics draw and blend
contracts](#graphics-draw-and-blend-contracts), and the
[guest graphics service ABI](runtime/guest-graphics.md). The source of truth is
the validation code and named constants in `crates/loader/src/graphics.rs`,
`crates/loader/src/services/graphics.rs`,
`crates/metal/src/compute.rs`, `crates/metal/src/render.rs`,
`crates/metal/src/texture_pipeline.rs` and `crates/texture/src/upload.rs`;
this section collects their existing contracts, not a new API. The limits are
independent per-subsystem caps, not
one shared CPU/GPU ledger or a claim about a platform-wide allocation
guarantee. A common accounting interface remains separate work.

Failure is explicit where a bound is enforced. Recording-time checks reject an
operation before it is appended; execution-time checks reject a draw, dispatch
or transfer before it submits GPU work or writes a result. The caller sees an
`HRESULT` from `xenora_graphics.dll`, a `FaultKind` from the X9 resource
service, a `GraphicsError` from the loader API or a `MetalError` from the native
backend. A rejection is never a silent clamp, an empty success, or a fallback
to a smaller workload. If a command list fails during execution, commands
already completed stay completed and the rejected command does not run. The
guest command path refuses destruction while a queue, allocator or
still-recording command list holds an object. The X9 profile instead retires a
slot on destruction while a queued immutable view keeps its bytes. Each backend
validates the inputs it consumes before execution; this section does not claim
that every backend performs every check in the same place.

### Guest-visible resource limits

- The `xenora_graphics.dll` command path exposes opaque, generation-checked
  handles, not host pointers. A flat
  `DrawInstanced` is a triangle list that starts at `startVertex`, reads every
  vertex at the bound vertex buffer view's stride (at least 16 bytes) and
  draws each complete triangle in order, discarding a trailing partial
  triangle. A textured `DrawInstanced` draws complete triangles using the
  texture coordinates in each vertex record. `DrawIndexedInstanced` draws
  complete triangles from the start index,
  applying the signed base vertex, and discards a trailing partial triangle.
  A flat non-indexed draw accepts any
  instance count. Each positive count draws the image of one instance, since
  the flat pipeline has no per-instance input or instance-dependent shader
  behavior. The host command API accepts any `startInstance` for a flat draw;
  the guest `XenoraDraw` service provides zero. A textured or indexed draw
  accepts one instance with zero `startInstance`; a textured draw allows any
  `startVertex`. Non-indexed draws with fewer than three vertices or zero
  instances draw nothing. Before the first flat triangle,
  the complete vertices must fit in a buffer on the command list and queue
  device and contain readable, finite `float4` positions. A flat draw
  refuses a vertex buffer also bound as its render target. Textured and
  indexed draws preflight the complete vertex ranges and finite attributes,
  refuse an input aliased with the target, and require the input resources
  to belong to the command list and queue device. Indexed draws also
  preflight the complete index range.
  Authored indexed draws with fewer than three indices or zero instances
  draw nothing after rejecting a count above one or nonzero start instance.
  Translated indexed draws admit bounded instancing with a separate per-instance
  stream and explicit absolute start instance. Each
  vertex holds a `float4` position plus, for a textured draw, a `float4`
  texture coordinate; sampling is point filtering with clamp addressing.
  Render targets are `R8G8B8A8_UNORM`;
  sampled textures are `R8G8B8A8_UNORM` or `BC1_UNORM`. Both are at most 512
  texels per side, and BC1 base dimensions must be multiples of four. Viewports
  accept dimensions from 1 through 4096. Shader-visible descriptor heaps hold
  1 through 64 descriptors, with a 32-byte handle increment. The legacy
  positional root-signature helper builds exactly one shader-resource-view
  table at `t0` and one sampler table at `s0`; the RTS0 path admits bounded
  multi-descriptor SRV/sampler tables and unused non-pixel tables while the
  authored ABI resolves pixel-stage `t0` and `s0`; translated draws resolve
  up to four paired texture/sampler slots. A bounded
  translated-RDNA2 pipeline path additionally exposes one direct root `b0`
  constant-buffer view and one `D32_FLOAT` depth target for one complete
  indexed draw in the legacy single-target ABI, with successive indexed draws
  preserving attachment contents on the reference and extended Metal backend.
  The extended synthetic translated attachment ABI accepts a fixed 192-byte pipeline descriptor,
  one through four distinct RGBA8 targets, optional D32_FLOAT/S8, per-target
  blend and write masks, separate vertex and pixel b0–b3 buffers and scissor.
  Indexed draws retain attachment contents in API order, with explicit
  per-attachment clear or load actions consumed after each successful draw.
  Stage-slot bindings survive pipeline changes and are invalidated on root
  signature changes. Combined depth/stencil readback is
  tightly packed depth words followed by stencil bytes. See the
  [guest attachment ABI](runtime/guest-graphics.md#translated-attachment-abi)
  for the wire layout. The translated instancing extension also exposes
  a fixed 20-byte indexed command signature and bounded count-buffer batches.
  Arbitrary root descriptors, unordered-access views,
  render-target views, upload heaps and readback heaps are outside this ABI.
- At most 16 timeline fences are live in one graphics context and eight
  distinct fences may be pending on one queue. A host wait is bounded to one
  second and reports a timeout with the completed value when the target is not
  reached. A queue wait whose producer has not signalled also reports a
  timeout and keeps the dependency so the guest can signal and retry. The
  maximum `u64` fence value is reserved, and decreasing signals are refused.
- The X9 resource service gives each guest run eight generation-checked slots.
  Buffers and compressed texture payloads are at most 4096 bytes; a view's
  offset and length must be nonzero multiples of four and lie inside the
  resource. At most one submission may be pending and at most 16 readbacks are
  retained per profile. Queueing captures one immutable view, so a later
  update or destruction cannot change queued bytes. Exhaustion returns
  `ResourceLimit` or `SubmissionPending`; no new queue or readback is
  performed. Guest exit drops the run's slots and queued views.

### Native submission and compilation limits

- `NativeCompute` inputs hold from one to 4096 words. The default threadgroup
  width is at most 64 threads and no dispatch may require more than 64 groups;
  an explicit width is bounded by the device and pipeline limits. An MSL source
  string is at most 64 KiB and entry names must be nonempty. A batch accepts
  one to eight commands in one command buffer and completion wait; distinct
  output slots stay independent, a reused slot shares one output buffer, and a
  buffer-scope barrier follows every dispatch except the last so a later
  command sees an earlier write. Outputs are read after the whole batch
  completes, so a shared slot yields its final contents rather than one
  command's intermediate value. At most 16 compute submissions may be in
  flight and at most 128 queued commands may be outstanding across them;
  batch size and queue depth are checked before encoding, and a rejected batch
  releases every buffer it acquired.
- Idle shared Metal buffers are pooled only up to 32 buffers and 1 MiB of
  idle storage. A buffer beyond that pool is released after use rather than
  retained, so a large fixture cannot grow the pool without bound.
- Each `NativeCompute` context caches at most 16 compute pipelines and 16
  render pipelines with least-recently-used eviction, plus at most eight
  compiled libraries keyed by exact source and compile specialization. The
  pipeline key is a clean-room 64-bit FNV-1a hash (with a published SplitMix64
  finalizer) over the shader identity, compile specialization (safe math,
  precise functions, language version, macro hash), `MTL_SHADER_VALIDATION`
  mode and the active buffer/texture/sampler slot layout; render keys also
  cover color attachment formats, depth format and sample count. Descriptor
  values are deliberately excluded, so rebinding a constant buffer or changing
  a clear color keeps the cached pipeline. Caches also compare the exact source
  and entry text, so a hash collision cannot return a pipeline built from
  different MSL. A valid key too large to own is compiled but not cached;
  source validation still applies. `PipelineCacheStats` reports library,
  compute-pipeline and render-pipeline hits and misses. `BindingTable` tracks
  per-slot dirty bits and a layout generation that changes only when the active
  slot set changes, so an unrelated slot update invalidates only its own dirty
  bit. `MTLBinaryArchive` entries remain located by Metal function identity and
  are still refused when their validation mode differs; the in-memory key adds
  the layout and specialization fields that Metal's archive lookup does not
  expose. No cross-process cache is part of this contract.
- The graphics pass, the translated and hosted triangle and the depth, indexed
  and blend fixture passes all use the render cache; blend keys hold the exact
  write mask and blend equation. The synthetic frame backend keeps its own
  pipeline map and tracks what each render encoder holds with `BindingTable`:
  a draw encodes only the descriptor slots whose buffer range, inline bytes,
  texture view or sampler changed, and `MetalFrameBackend::binding_stats`
  counts encoded and skipped slots.
- Native offscreen triangle, blend, indexed and depth fixture passes accept
  at most 4096 output pixels. The newer constant-buffer/multi-target graphics
  pass is instead bounded by dimensions of 1920×1080, four color targets and
  16 draws. Blend and depth passes accept at most 16 draws. Indexed passes
  accept at most 1024 vertices and 4096 indices, and reject index or resolved
  vertex ranges that leave their buffers. These are bounded fixture paths, not
  a general Direct3D implementation.
- Native offscreen render passes accept at most 4096 output pixels. Blend and
  depth passes accept at most 16 draws. Indexed passes accept at most 1024
  vertices and 4096 indices, and reject index or resolved vertex ranges that
  leave their buffers. These are bounded fixture paths, not a general
  Direct3D implementation.
- Placement `MTLHeap` arenas (`xenora_metal::HeapArena`) allocate at most
  64 MiB (`MAX_HEAP_BYTES`) and 1,024 concurrent resources
  (`MAX_HEAP_ALLOCATIONS`) using `MTLHeapType::Placement` in `Shared` or
  `Private` storage. Every `MTLBuffer` and `MTLTexture` uses device-reported
  `heapBufferSizeAndAlign` / `heapTextureSizeAndAlign` intervals, binds a
  nonzero 4-byte-aligned non-overlapping caller `GuestGpuAddress` (never treated
  as a host pointer), attaches the heap to a committed `MTLResidencySet` used
  via `MTLCommandBuffer::useResidencySet:`, frees and coalesces intervals
  deterministically on drop while rejecting use-after-release, and explicitly
  refuses sparse/automatic heaps, `Managed`/`Memoryless` storage, console-ABI
  memory contracts, and Metal runtimes lacking residency sets. Verified locally on
  Apple Silicon only; no Xbox, DRM, or game execution is claimed.

- Local cache observation (Apple M1 Max, macOS 27.2.1, Xcode 27.2, Metal
  validation off, two runs, host load average 8 to 11). The first compute run
  in a fresh context took a median 0.29 to 0.30 ms against 0.22 ms warm (7 cold
  contexts, 15 warm samples, one kernel). The first 64×64 graphics pass in a
  fresh context took a median 0.79 to 0.83 ms (p95 up to 10.4 ms) against 0.27
  to 0.31 ms warm. A fresh context searching a saved 13,392-byte
  `MTLBinaryArchive` took 0.66 to 0.73 ms and one without it 0.63 to 0.78 ms,
  so the archive showed no measurable benefit here. Seven distinct kernels had
  a 6.6 ms first-compile median in the first run and 0.35 ms in the second: the
  system's own Metal shader cache serves later processes, and these cold
  figures depend on its state. Host observations, not guarantees; GPU time was
  not measured separately.

### CPU-side Metal validation surfaces

- `GraphicsPass::validate_contract` runs the same bounded render-pass checks as
  the render path (source and entry bounds, dimensions, color-target count and
  clear range, draw and finite-position limits, depth-attachment consistency and
  constant-buffer slots) without creating any Metal object. CPU-only tools and
  fuzz targets can call it directly.
- `xenora_metal::validate_msl_source` exposes the source and entry-name check
  used before pipeline compilation: nonempty source of at most 64 KiB and
  nonempty entry names. It performs no compilation and touches no device.
- Neither function allocates GPU handles or validates shader syntax; Metal
  compilation remains the authority on MSL correctness.

### Texture staging and transfer limits

- A `StagingBudget` must be a nonzero multiple of the four-byte RGBA8 texel
  size. A fresh staged upload supplies whole rows of every mip level in level
  order; an update may supply a subset and omitted levels keep their contents.
  No submission exceeds its budget. A budget smaller than one row, a missing
  level in a fresh upload, a repeated level or a row-length violation is
  rejected before GPU work starts.
- The RGBA8 texture planner rejects dimensions whose total pixel count
  overflows or exceeds its 16,384-times-16,384 structural cap. Guest-visible
  texture and software textured-draw limits are smaller and bind first.
- Native BC1 readback uses the 4096-texel compute limit. Original guest BC1
  levels also use the guest's 64-texel side limit. Native BC7 readback uses one
  word per texel at the same 4096-texel limit; BC6H returns four 32-bit words
  per texel and is therefore limited to 1024 texels per level. Compressed
  uploads keep their declared pitches and reject lengths that do not satisfy
  the pitched layout.

### Compatibility and future work

The original fixtures described in the linked contracts stay within these
bounds. A workload outside a listed bound is unsupported until a separate
interface change defines it; none of these limits is a new GPU result. The
backend identifier reported to the guest distinguishes a software frame from a
native Metal frame; a synthetic service name alone does not establish GPU
execution.

Indirect draws and dispatches are not implemented. If they are added, argument
buffers must be range-checked when recorded, and counts written by the GPU
must be checked before consumption, either by device-side predication or by a
bounded readback followed by explicit rejection. An over-budget count must not
be clamped, truncated, or allowed to launch an unbounded workload. A future
synthetic fixture should cover one in-budget GPU-written command that produces
the expected output and one over-budget count that is rejected or suppressed
before a draw or dispatch runs; no such fixture exists today. This is a future
requirement, not current behavior.

No game execution, Xbox graphics ABI, Windows driver behavior, all-device GPU
capability or independent acceptance follows from this description. Hardware
differences already recorded for BC decoding remain per-device observations.

## Native app: running an executable and the Metal HUD

`Xenora.app` runs a chosen executable only through the `xenora run` worker,
which `scripts/build-app.sh` bundles as `Contents/MacOS/xenora-cli` (not
`xenora`: the default macOS file system ignores case, so that name would be
the app's own `Xenora`). The Run action passes `--experimental`, `--pe`
and `--startup-report` to the bundled `xenora run`. It adds `--trace` when
the Metal HUD is on and passes the typed program arguments after `--`.
The separate process and 15-second
wall deadline apply exactly as on the command line, where a program has no
step limit unless `--max-steps` gives one (#448), and the app
adds no execution path of its own. The app shows the guest's full 32-bit exit
status when a complete supervisor report matches the observed process exit.
Without a matching guest result it uses the host exit code, where 124 denotes
the wall deadline, 125 a runner or guest failure, and 2 a refused command line.
It shows the last captured `trace stage=` and up to 256 KiB of each output
stream. A validated final report is removed from the displayed stderr.
After the runner exits, the app briefly drains both pipes and shows the
captured result even if another process still holds a pipe open. The Run
panel indicates when capture was cut short.
`XENORA_CLI` names another worker for `swift run`. The app keeps the legacy
arguments and host-code display for that override.

The optional guest file export takes an absolute path on the synthetic C:
drive and a new host filename chosen in the Run Program panel. The app passes
both to `--export-guest-file` before the guest arguments. The CLI exports at
most 16 MiB from a successful run and preserves any existing destination.
The Run panel shows export errors in the worker output.

The CLI resolves `.` and `..` in export sources against the synthetic C:
root. A parent component at that root stays there. For example,
`C:\scratch\..\guest-export.bin` names the same file as
`C:\guest-export.bin` even if `scratch` has never existed.

To exercise this path with the original file-writing guest, build it with
`sh tests/compat_fixtures/build-guest-file-export.sh "$PWD/artifacts/app-guest-export"`,
then set `XENORA_GUEST_FILE_EXPORT_FIXTURE="$PWD/artifacts/app-guest-export/guest-file-export.exe"`
and `XENORA_CLI="$PWD/build/Xenora.app/Contents/MacOS/xenora-cli"` when running
`scripts/build-app.sh --test`.

The Metal HUD switch (View > Show Metal HUD, Shift-Command-H, or the Display
section) is off by default and is stored in the app's defaults as
`MetalHUDEnabled`. It overlays the Metal device, frame size, frame counters
and host-measured timings on fixture frames. A program run has no draw path
yet and `xenora run` takes `--metal-hud` for the embedded fixtures only, so
for a program the switch turns on tracing instead. Apple's Metal Performance
HUD cannot attach to these frames, which are read back from offscreen Metal
targets and drawn as images.

### Native app frame journal

The original guest for the app's persistent frame loop opens
`C:\xenora-app-frames.bin` on its synthetic drive. The guest keeps the file
open across frame requests and pauses, seeks back to the beginning during
teardown, checks its readback, and closes the file before confirming
completion. The host derives the expected journal from accepted frames and
the directions sampled at frame admission. A successful run requires an
exact match and no remaining runtime handles at the guest's confirmation.

The app shows the verified record count after the loop finishes or stops. C callers can
read the finalized bytes through `xenora_session_frame_loop_journal` from the
same session. Each byte represents one frame. Its low two bits identify the
column, and the other bits are `0x10` for standard mode or `0x20`, `0x24`,
and `0x28` for interactive neutral, right, and left respectively. A clean
stop before the first frame produces a valid empty journal. Active or failed
loops have no finalized journal. A short buffer receives the required size
without receiving partial contents. The journal never uses the host filesystem.

### Module file names

`GetModuleFileNameA` and `GetModuleFileNameW` answer the path the program was
started with - the same string the command line is built from - for a null
module handle or the main image base. A small buffer receives the documented
truncation form: what fits, terminated, with the capacity itself as the
answer and ERROR_INSUFFICIENT_BUFFER. A foreign module fails with
ERROR_MOD_NOT_FOUND because no library is ever loaded into the address
space as an image. This is implemented behaviour verified through the unit
tests. Nothing here was compared with Windows or with an Xbox console.

### Guest registry

Each guest run owns two in-memory registry trees and never reads or writes the
host registry. `HKEY_CURRENT_USER` is writable and starts empty.
`HKEY_LOCAL_MACHINE` is a deterministic read-only model seeded from
`GuestSystemProfile`. Keys and values last until the guest run ends.
`HKEY_CLASSES_ROOT`, `HKEY_USERS` and `HKEY_CURRENT_CONFIG` resolve as
predefined handles but hold no keys. Opening a name under one returns
`ERROR_FILE_NOT_FOUND`, and a value, enumeration or write request made directly
on the predefined handle returns `ERROR_ACCESS_DENIED` because that handle
carries no access rights.

| Value type | Number | Stored form and validation |
| --- | --- | --- |
| `REG_NONE` | 0 | Opaque bytes, including a zero length. |
| `REG_SZ` | 1 | UTF-16LE characters with one NUL terminator; the data must be even and terminated. |
| `REG_EXPAND_SZ` | 2 | Same layout. The text is stored and returned unexpanded by `RegQueryValueExA/W`; only `RegGetValueA/W` expands it. |
| `REG_BINARY` | 3 | Opaque bytes. |
| `REG_DWORD` | 4 | Exactly four little-endian bytes. |
| `REG_MULTI_SZ` | 7 | UTF-16LE strings, each NUL-terminated, followed by the empty-string terminator. |
| `REG_QWORD` | 11 | Exactly eight little-endian bytes. |

The wide and narrow forms share one value. Wide string data is stored as
UTF-16LE. Narrow string data is decoded as the guest's synthetic UTF-8 and
widened for storage; a narrow read converts the stored UTF-16 back to UTF-8 plus
a NUL. This is Xenora's documented synthetic encoding, not an ANSI code page, so
`café` round-trips as `caf\xC3\xA9\0`. Binary, `REG_DWORD` and `REG_QWORD`
data is never converted. A malformed write, such as a wrong width or a missing
terminator, returns `ERROR_INVALID_PARAMETER`; a value type outside the seven
above returns `ERROR_NOT_SUPPORTED`.

**Opening and creating.** `RegOpenKeyA/W` keep the three-argument legacy form:
their third argument receives the handle, and a null or empty subkey returns the
input handle itself. `RegOpenKeyExA/W` and `RegCreateKeyExA/W` return a new handle
in their fifth and eighth arguments respectively and validate the reserved
argument. Creating a missing key needs `KEY_CREATE_SUB_KEY` on the parent
handle; opening an existing key, including the handle's own key through an empty
subkey, does not. The extended form also validates the access mask, creates
missing parents, and writes `REG_CREATED_NEW_KEY` or `REG_OPENED_EXISTING_KEY` when the
disposition pointer is non-null. It accepts ordinary and volatile keys with the
same guest-run lifetime, refuses non-null security descriptors with
`ERROR_NOT_SUPPORTED`, and refuses the machine hive with
`ERROR_ACCESS_DENIED`. Both WOW64 write-view bits name the same synthetic view;
specifying both together returns `ERROR_INVALID_PARAMETER`. Names compare
case-insensitively through simple Unicode uppercase matching.

**Machine hive.** The local-machine tree holds
`SOFTWARE\MICROSOFT\WINDOWS NT\CURRENTVERSION` with `BuildLab` (`xenora`),
`CurrentBuild` and `CurrentBuildNumber` (`19045`),
`CurrentMajorVersionNumber` (10), `CurrentMinorVersionNumber` (0), `EditionID`
(`Xenora`), `InstallationType` (`Client`), `ProductName`
(`Xenora Synthetic Windows`), `RegisteredOwner` (`Xenora Research`),
`SystemRoot` (`C:\Windows`) and `UBR` (0). It also holds
`HARDWARE\DESCRIPTION\SYSTEM\SystemBiosVersion` as a two-string
`REG_MULTI_SZ` (`XENORA`, `1.0`) and one
`HARDWARE\DESCRIPTION\SYSTEM\CentralProcessor\<n>` key per reported
processor, each with `Identifier`, `ProcessorNameString`, `Update Status` and
`VendorIdentifier`. The processor keys are rebuilt when the profile's processor
count changes. The root itself is addressable and enumerates `HARDWARE` and
`SOFTWARE`. Reads and enumeration work through the usual access masks; every
write path - value set, key create, value delete, key delete, key delete with
the extended form and tree delete - returns `ERROR_ACCESS_DENIED`.

**Writing.** `RegSetValueExA/W` writes a value in the open key. A null or empty
name addresses the default value; writes need `KEY_SET_VALUE`.
`RegSetKeyValueA/W` writes in an existing subkey of the open key, with a null
subkey addressing the key itself; it does not create a missing subkey and
returns `ERROR_FILE_NOT_FOUND` instead. Both forms reject a nonzero reserved
argument with `ERROR_INVALID_PARAMETER`.

**Reading.** `RegQueryValueExA/W` returns the stored type and data. A null data
pointer with a size pointer is the documented size-only request. A short data
buffer returns `ERROR_MORE_DATA` with the required byte count written; a
sufficient buffer receives the bytes and their exact size. Missing keys and
values return `ERROR_FILE_NOT_FOUND`, and the query forms need `KEY_QUERY_VALUE`.

**Enumeration and key information.** `RegEnumValueA/W` walks the values of one
key in the model's deterministic, case-normalized name order. The name buffer
receives the name including its terminator. On success `lpcchValueName` reports
the stored length without the terminator. A short name buffer returns
`ERROR_MORE_DATA` and leaves the caller's `lpcchValueName` unchanged; the
documentation leaves its contents undefined in that case. A short data
buffer still writes the required size and type. Past the last value the call
returns `ERROR_NO_MORE_ITEMS`; a non-null reserved argument returns
`ERROR_INVALID_PARAMETER`. A narrow enumeration whose stored name contains
non-ASCII characters returns `ERROR_INVALID_PARAMETER` instead of inventing an
ANSI code page. `RegQueryInfoKeyA/W` reports direct subkeys, values,
the longest subkey and value names in characters, and the longest value data in
bytes, all through optional pointers. It reports an empty class (a terminator
only, `lpcchClass` zero), a null security descriptor and the epoch last-write
time; a zero-length class buffer returns `ERROR_MORE_DATA`. Counts and maxima
are the same in both widths because they describe the stored data.

**`RegGetValueA/W`.** The flags restrict the accepted stored type through one
`RRF_RT_*` bit per type; zero or `RRF_RT_ANY` accepts every modeled type. A
stored type outside the filter returns `ERROR_UNSUPPORTED_TYPE`, with the
required byte count and reported type written when their pointers are non-null.
An expanded `REG_EXPAND_SZ` value is reported as `REG_SZ`, including under
`RRF_RT_ANY`; `RRF_NOEXPAND` keeps `REG_EXPAND_SZ` and its stored spelling.
`RRF_RT_REG_SZ` therefore accepts a stored `REG_EXPAND_SZ` value and expands it
unless `RRF_NOEXPAND` is set; with `RRF_NOEXPAND` that value does not match the
filter. An explicit `RRF_RT_REG_EXPAND_SZ` filter requires `RRF_NOEXPAND`
(combining it with `RRF_RT_REG_SZ` uses the SZ behavior). `RRF_ZEROONFAILURE`
zeroes at most the first 1 MiB of the caller's data buffer on an error status,
after receiving a data buffer and a size pointer. A null data pointer with a
size pointer is a size-only request; a null size pointer is invalid. The subkey
argument resolves relative to the handle, and the machine hive is readable
through this path. Unknown flag bits, both `RRF_SUBKEY_WOW64*` bits together
and a missing size pointer return `ERROR_INVALID_PARAMETER`.

**Deleting.** `RegDeleteValueA/W` removes one named value and returns
`ERROR_FILE_NOT_FOUND` when it is absent; an empty name addresses the default
value. `RegDeleteKeyA/W` removes a leaf key and its values and refuses a key
that still has subkeys with `ERROR_ACCESS_DENIED`. As the documentation states,
the parent handle's access rights do not affect this operation. `RegDeleteKeyExA/W`
adds the WOW64 view argument: zero, `KEY_WOW64_64KEY` (0x0100) and
`KEY_WOW64_32KEY` (0x0200) are accepted as the same view, both together or a
nonzero reserved argument is invalid, and other bits in the view mask are
ignored. `RegDeleteTreeA/W` removes a named subkey
and everything under it; a null or empty subkey instead clears the handle's own
values and subkeys while keeping the key. Its handle must carry `DELETE`,
`KEY_ENUMERATE_SUB_KEYS` and `KEY_QUERY_VALUE`, and `KEY_SET_VALUE` when the
key itself holds values. Every delete path refuses the machine hive. A
missing key or subtree returns `ERROR_FILE_NOT_FOUND`.

**Flush and close.** `RegFlushKey` is a successful no-op for an open or
predefined handle because the hive is already in host memory; any other handle
returns `ERROR_INVALID_HANDLE`. `RegCloseKey` releases an open handle, returns
success for a predefined root without removing it, and returns
`ERROR_INVALID_HANDLE` for a handle that was already closed. Xenora removes a
deleted key immediately: unlike Windows, an already-open handle to that key then
reports `ERROR_FILE_NOT_FOUND`. Deferred deletion until the last handle closes
is not modeled.

The store supports up to 128 keys including the root, 256 values in total, 128
live handles, 32 key levels, 1,024 UTF-16 code units or UTF-8 bytes for a value
name or a full key path, 255 characters per key path segment, and 65,536 bytes
per value. Exceeding a key, value or handle limit returns
`ERROR_NOT_ENOUGH_MEMORY`. Handles are synthetic session-local identifiers, not
host addresses.

An original freestanding AMD64 PE witness in `fixtures/pe/advapi-registry/` is
built reproducibly with Clang and LLD and runs the wide and narrow surface
through the production import registry. `crates/loader/tests/runtime_registry_extended.rs`
covers the same contracts at the handler boundary, and
`crates/loader/tests/guest_registry_extended.rs` runs the witness on the ARM64
dynamic binary translator at scheduler quanta 1 and 64 and on the x86-64
interpreter. These are local synthetic checks; nothing here was compared with
Windows or Xbox, and independent acceptance is pending.

### Guest security descriptors and tokens

The partial Advapi32 security surface uses the dependency-free
`xenora-security` crate for binary security identifiers (SIDs), access
control lists (ACLs), security descriptors, Security Descriptor Definition
Language (SDDL) and local token state. The loader exposes checked guest
memory adapters for security descriptor construction and conversion,
closable token handles, thread impersonation and explicit access checks.
Supported security descriptors are associated with regular synthetic VFS
files, guest registry keys and supported waitable objects. The machine
registry hive remains immutable. The descriptor metadata does not enforce
general open operations, and the model has no connection to host accounts
or ACLs. See the [security runtime contract](runtime/security-sddl.md) for
supported forms, refusals and the evidence boundary.

### Memory mappings

`CreateFileMappingA/W` and `OpenFileMappingA/W` support session-local named
sections backed by shared sparse page storage. `MapViewOfFile` and
`MapViewOfFileEx` create shared writable, read-only or private copy-on-write
views. The paging-file and synthetic-file-backed mapping limits and the name
and access contracts are described in [guest process sessions and named IPC](runtime/session-ipc.md).

### Compression codecs

The independent `xenora-compress` crate is safe Rust with unsafe code forbidden.
In addition to the Microsoft MSZIP, XPRESS, XPRESS_HUFF and LZMS codecs used by
`cabinet.dll`, it contains an original bounded RFC 8878 Zstandard decoder. The
decoder covers standard/skippable/concatenated frames, canonical Huffman and
FSE entropy streams, repeat offsets, xxHash-64 content checksums and raw or
formatted dictionaries. It is decode-only, does not link a host Zstandard
library, caps windows and outputs, and returns typed errors for malformed input.
The detailed evidence boundary is in
[Zstandard DirectStorage to D3D12](runtime/dstorage-zstd.md).

### Host archive streaming

The independent `xenora-streaming` crate accepts the original `XSTRM01` synthetic
chunk archive format, with stored bytes, zlib, raw DEFLATE and raw LZ4. CPU
decoding validates exact framing and lengths before returning an owned output
of at most 64 MiB. `AssetFile` retains an explicitly opened regular file or an immutable
caller-supplied snapshot and supports positioned reads of at most 128 MiB
within its captured size. An
`ArchiveQueueFactory` owns up to sixteen queues with up to 256 entries apiece
and a shared 128 MiB pending encoded-byte budget. The caller stages requests,
submits batches and processes one completion at a time, in priority order and
FIFO order within a queue. Fence and event markers follow earlier requests,
including failures. Errors retain the first failure and a count until retrieval.
Host signal waits have a 60-second maximum.

A separate DirectStorage-style host model in the same crate adds memory-only
`StorageFactory` queues with priorities, capacity and byte budgets, automatic
half-capacity request submission, cancellation tags, fence/event/status markers
and first-failure records. It decodes independent zlib, raw DEFLATE, raw LZ4 and
LZ4-frame and RFC 8878 Zstandard payloads. Focused tests include 10,000-cycle queue and request churn
with post-cycle budget checks. The optional Metal batch path executes up to 64
consecutive compatible requests from the priority-selected queue in one
synchronous compute dispatch, with 16 MiB aggregate input and output budgets,
zero-copy shared input/output allocations, logical in-flight cancellation and
per-request error isolation. It supports stored bytes, zlib, raw DEFLATE and
raw LZ4 blocks; LZ4 frames remain CPU-only. The model is caller-driven and
deterministic and has no GPU-private or texture destination and no authentic
Xbox `IDStorage*X` ABI. A separate guest adapter exposes the public
`dstorage.dll`/`dstoragecore.dll` memory-destination COM subset over this model:
factory, memory/file queues, status arrays, guest events, cancellation, error
records and synthetic-VFS file opening. Its objects are assembled from private
dispatch trampolines, completion is synchronous at `Submit`, and file paths
never leave the synthetic guest drive. The public header has no
`IDStorageFactory::CreateErrorEvent`; the error event is per queue. ZLIB and raw
LZ4 are exposed only through Xenora's application-defined custom-format slots,
not as Windows built-ins. Public GDeflate decodes through the clean-room
tiled decoder, buffer/texture-region/multiple-subresources destinations write
into live `xenora_graphics.dll` resources through opaque handles or into
registered COM `ID3D12Resource` objects, and `EnqueueSignal` signals legacy
graphics fences or live COM `ID3D12Fence` objects FIFO at `Submit`. The TILES
destination, GPU Zstandard decompression, GPU-private destinations and the
Xbox `IDStorage*X` ABI remain refused or unsupported. Exact layouts, bounds and evidence are documented in
[DirectStorage-style host streaming](runtime/directstorage.md) and
[Zstandard DirectStorage to D3D12](runtime/dstorage-zstd.md).

The crate also decodes the public tiled GDeflate container on the CPU. The original scalar implementation validates the container and tile table, independent 64 KiB pages, 32-lane packet scheduling, stored/static/dynamic Huffman blocks and DEFLATE64 length and distance extensions. Input is limited to 128 MiB and output to 64 MiB. Test vectors are independently authored plaintext compressed out-of-tree by the public Microsoft/NVIDIA reference compressor. Focused negative stress covers exhaustive short prefixes, deterministic byte corruption and 10,000 repeated decode cycles. This is not guest registration, GPU decompression, an authentic Xbox ABI or commercial-title compatibility; GDeflate is wired into the DirectStorage host queue and guest COM adapter.
A separate DirectStorage-style host model in the same crate reads bounded
file or memory sources through `StorageFactory` queues. It supports
priorities, capacity and byte budgets, automatic half-capacity request
submission, cancellation tags, fence/event/status markers and first-failure
records. The optional worker pool can dispatch consecutive requests in one
queue in parallel and publishes all results in queue order. It decodes independent zlib, raw DEFLATE, raw LZ4 and
LZ4-frame payloads. Focused tests include 10,000-cycle queue and request churn
with post-cycle budget checks. The model is caller-driven and deterministic,
has no COM or guest registration, no GPU destination and no authentic Xbox
`IDStorage*X` ABI. Its exact boundary and unsupported contracts are documented
in
[DirectStorage-style host streaming](runtime/directstorage.md).

The host queue accepts `Compression::GDeflate` and decodes the public tiled
container on the CPU. The scalar decoder validates the container and tile
table, the independent 64 KiB pages, 32-lane packet scheduling, Huffman
blocks, and DEFLATE64 length and distance extensions. Input is limited to
128 MiB and output to 64 MiB. The worker reserves the codec's full output
bound and publishes only an exact-size result. Test vectors contain
independently authored plaintext compressed with the public reference
compressor. Negative tests cover short prefixes, corruption, and repeated
decodes. GDeflate is exposed through the host queue. The guest DirectStorage
request options use their separate console-oriented format.

The experimental guest table also reports admitted queue descriptors,
empty slots, and auto-submit counts through `QueueQuery` and `QueueQuery1`.
The [guest queue inspection contract](runtime/directstorage.md#guest-queue-inspection)
describes the reserved slot, current admission and supported fields.

The optional `metal-staging` feature publishes an `UmaSharedBuffer` only upon
successful CPU decode. The separate `metal-codecs` feature runs exact archive
decoding on Metal compute with 16 MiB aggregate input/output limits and bounded
chunk work. The same codec kernel also executes bounded DirectStorage-style
request batches selected by queue priority. The `metal-io` feature loads
Apple-compressed zlib and LZ4 files
through native Metal I/O, with runtime capability checks, up to sixteen active
requests and a ten-second completion deadline. Native I/O uses Apple's own
compression container. That path has experienced intermittent low-priority LZ4
timeouts. The original archive scheduler and its decoder paths have no guest
file binding, DirectStorage COM interface or authentic Xbox archive ABI.

Run the CPU suite with `cargo test --locked -p xenora-streaming`. On a native
Metal device, the feature suite is
`MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=1 cargo test --locked -p xenora-streaming --features gpu-tests -- --test-threads=1`.

### Host save containers

The independent `xenora-save` crate implements a local provider/container/blob
persistence model informed by public XGameSave documentation. It validates the
documented container-name grammar, publishes containers after their first
submitted update, supports multi-blob writes and deletes in one atomic update,
and enforces a 16 MiB per-blob and per-update payload bound plus a default
256 MiB provider quota. Committed containers use an original integrity-checked
snapshot file replaced atomically. Its checksum covers the structural header
fields as well as blob entries; failures leave the prior committed snapshot
unchanged and corrupt snapshots fail closed. Concurrent commits for one
namespace are serialized across cooperating Unix processes.

Providers can also be scoped to validated session keys below one shared host
root. Each session owns an isolated container namespace and an independent
quota; sessions are listed deterministically, deleted whole with a
missing-session error, and symlinked session storage is refused.

The host API additionally caps one serialized container at 64 MiB, each
container at 1024 blobs and one provider at 1024 committed containers. Blob
names are bounded to printable ASCII because the reviewed public pages do not
define a complete blob character set. Container deletion is refused while a
handle or update is open. The loader now binds a partial guest `XGameSave`
surface from `xgameruntime.dll` to this model: provider lifecycle, containers,
atomic updates, blob enumeration/read, container enumeration, deletion and quota.
`ServicesState::set_save_root` selects the bounded host persistence root before
the first save object. An original compiled x86-64 guest writes `player` and
`inventory` blobs, a fresh guest instance over the same root reads them back
byte-for-byte, enumerates containers/blobs through guest callbacks, checks a
short read buffer, an invalid traversal-like name, a failed mixed update's
atomic rollback, duplicate update actions, blob deletion and expired handles.
The async witness covers provider initialization, update submission, quota,
packed blob reading and container deletion through the offline completion
helper. Both witnesses pass locally through the ARM64 DBT startup path and the
x86-64 interpreter entry path. Completed offline `XAsync` operations remain
bounded by the existing helper's 256-operation process table and its
payload-size metadata limitation; changing that protocol core is outside this
slice. There is still no Connected Storage ABI, Xbox Live
identity, cloud synchronization, console save format, UI or commercial-title
compatibility. Version-2 snapshots persist display names atomically with blob
updates while version-1 snapshots remain readable with the stable container
name as their display string. `xenora run --save-root <directory>` selects the
host persistence root for a program; without it each process uses a temporary
namespace. The CLI explicitly opts a program into the synthetic single-library
Gaming Runtime lifecycle so `XGameRuntimeInitialize` resolves there, while the
loader's standard registry keeps that lifecycle opt-in. See
`docs/runtime/save.md`; run the host suite with
`cargo test --locked -p xenora-save` and the guest witness with
`cargo test --locked -p xenora-loader --test guest_xgamesave`.
handle or update is open. The loader registers a partial offline
`xgameruntime.dll` XGameSave surface backed by this model. It covers provider
and container lifetime, blob updates and reads, enumeration, deletion, and
quota. Hosts call `ServicesState::set_save_root` before opening a provider, or
set `XENORA_SAVE_ROOT` to an absolute path for the CLI and its worker
processes. Separate namespaces isolate the local user and configuration.
Version-2 snapshots store the display name atomically with the blob data.
Version-1 snapshots remain readable. The `xenora saves` commands can inspect
a namespace, back up a validated snapshot, and restore it under a new name.

The fixture uses the opt-in synthetic Gaming Runtime lifecycle and checks
the stored bytes across fresh guest instances. The host can run the
middleware suite with `cargo test --locked -p xenora-save` and the authored
guest witness with `cargo test --locked -p xenora-loader --test guest_xgamesave`.
Cloud synchronization, Connected Storage, and console save formats remain
unsupported. See [Local save containers](runtime/save.md).

### Deterministic local user profiles

The independent `xenora-profile` crate provides host-only local profile
fixtures informed by public XUser documentation. A validated directory holds
at most sixteen synthetic users, assigns session-local IDs, exposes bounded
modern/classic gamertag components with exact UTF-8 buffer-size behavior, and
reports fixture locale/region metadata. Handle duplication, user comparison,
independent closure and directory-wide expiry are race-free, with at most 256
live handles.

The loader now binds a partial local guest `XUser` surface to this directory:
`XUserAddAsync`/`Result` for the synthetic default user, stable nonzero
synthetic IDs and local IDs, gamertag component reads, handle duplication and
closure. Xbox Live network authentication, account UI, real Microsoft account
identity, tokens, privileges and real XUIDs remain unsupported; fixture keys
are not XUIDs and the built-in `XenoraLocal`/`en-US`/`US` values are
deterministic synthetic defaults, not host-account facts. See
`docs/runtime/profiles.md`; run the host suite with
`cargo test --locked -p xenora-profile`.

A persistent local guest profile keeps one bounded display name (default
`Guest`) plus typed settings and preferences (boolean, `u32`, `u64`, `i64`,
UTF-8 text, opaque bytes) in one dedicated host directory. Explicit saves
serialize the original integrity-checked `XNPROF01` format through a
synchronized temporary file and an atomic rename; corrupt stored data fails
closed and symlinked storage is refused. Bounds are 256 settings, 64 KiB per
variable-size value and a 1 MiB serialized profile. This is not a guest
`XUser` guest ABI and involves no account or network identity.
The loader exposes a partial guest XUser interface for one selected offline
profile. It supports add and result, local and synthetic user identifiers,
gamertag reads, handle duplication and closure. A named profile is provisioned
through the existing host settings format and selected by
`XENORA_LOCAL_PROFILE` and `XENORA_PROFILE_ROOT`. The built-in
`XenoraLocal`/`en-US`/`US` values are deterministic defaults. Xbox Live
authentication, real Microsoft account identity, account UI and privileges
remain unsupported. Run the host suite with `cargo test --locked -p
xenora-profile`. See [Local profiles](runtime/profiles.md).

### Read-only package VFS

The independent `xenora-package-vfs` crate maps bounded Windows-style drive
paths onto explicitly mounted host package directories. An immutable table holds
up to sixteen ASCII drive mounts, rejects duplicate drives, resolves components
case-insensitively, accepts both slash forms as separators, and refuses
drive-relative paths, host absolute paths, `.`/`..` traversal, control
characters, symlinks and escapes outside a mount. Only regular files up to
64 MiB open; one table supports 256 live handles and a 128 MiB concurrent-read
memory budget. Handles close independently and expire when the VFS closes.
Tests include deterministic adversarial path inputs and 10,000-cycle open/close
churn.

A `UserOverlayVfs` adds one isolated writable user overlay above the same mount
table. Its root must be disjoint from every package root. The overlay is a complete shadow tree resolved per complete path before
the package fallback; writes are confined to the overlay through a synchronized
temporary file and an atomic rename, keep one overlay entry per virtual path
across letter case, and are bounded by the 64 MiB file, 4096-file and 256 MiB
total overlay budgets. Deletes shadow both layers with whiteout markers until a
new write lifts them; deleting a file only the overlay holds leaves no marker.
Marker and temporary namespace names are refused as virtual components in any
letter case, and symlinks are rejected at construction and on use.

This is not package compression/encryption or an authentic Xbox package format.
Unicode lowercase matching is a documented host approximation rather than exact
NTFS case-mapping evidence. See `docs/runtime/package-vfs.md`; run the suite
with `cargo test --locked -p xenora-package-vfs`.

### Guest package drive

`ServicesState::mount_package_drive(&PackageDriveConfig)` mounts one package
directory, and optionally one overlay directory, on the guest drive `P:`
(`PACKAGE_DRIVE`) before the guest runs. It returns `PackageDriveError` for a
refused directory or a second mount. The package is never written; without an
overlay every change fails with `ERROR_ACCESS_DENIED`.
`ServicesState::sync_package_drive` writes every cached change to the overlay
and reports the first refusal; a host calls it after the guest stops.
`try_sync_package_drive` is the non-blocking form for a deadline watchdog.
`xenora run --package-mount <DIR> [--overlay-dir <DIR>]` uses these calls.

The Win32 file, attribute, search, directory, delete and move services and the
C runtime's streams and descriptors follow names on `P:`. Services without a
package drive route refuse such a name instead of resolving it on `C:`.
Without a mount nothing changes. A file holds at most 64 MiB, the overlay at
most 256 MiB and 4096 files with unwritten changes counted, and the cache at
most 512 files and 256 MiB (`MAX_PACKAGE_CACHED_FILES`,
`MAX_PACKAGE_CACHED_BYTES`). The served and unserved operations, commit points
and errors are listed in [the package drive
description](runtime/package-vfs.md#guest-package-drive). This is a synthetic
drive for original content, not an Xbox package or storage interface.

### Chunked streaming acceptance guest

`tests/compat_fixtures/stream_archive.c` is an original freestanding witness
for the bounded overlapped-I/O and paging-backed mapping services. It creates
a synthetic archive in the guest file system, associates the overlapped file
with a completion port, writes four compressed chunks and then the header at
explicit offsets, rereads and validates the header to obtain chunk lengths,
reads the chunks back and drains the completion packets FIFO. It decompresses
1,600,500 compressed payload bytes into a shared 2 MiB paging-backed view
on four guest threads and verifies independently derived 64-bit FNV-1a
checksums ([RFC 9923](https://www.rfc-editor.org/rfc/rfc9923.html)).
`crates/loader/tests/guest_stream_archive.rs` builds the witness from source
and runs it under scheduler quanta 1 and 64. The current service slice
completes these overlapped transfers immediately before queueing their
packets; the witness exercises the asynchronous completion contract and
cooperative multi-thread interleaving, not deferred device I/O, host-parallel
execution or host file-system access.

### Process creation

`CreateProcessA/W` support one bounded re-execution shape. The child image
must name the retained root executable; another image fails honestly rather
than inventing a second program. The call captures the command line, selected
standard handles and environment, returns process and thread handles, and
runs the child in a separate guest address space. Scheduled parent and child
workers take deterministic session turns, allowing IPC in either direction.
`STARTF_USESTDHANDLES` selects redirected standard handles; otherwise the
parent's defaults are used. `CREATE_UNICODE_ENVIRONMENT` selects UTF-16 for an explicit
environment block independently of the narrow or wide entry point, while a
narrow block is used when the flag is clear. An explicit block replaces the
child's inherited environment; a null block pointer preserves inheritance.
Xenora reads at most 32,768 bytes of that block, including terminators, and
rejects an unterminated or oversized block. The original portable guests in
`crates/loader/tests/guest_createprocess.rs` and
`crates/xtre/tests/self_spawn.rs` verify redirected pipes, child status,
explicit environment selection and null-block inheritance. The
[guest process session](runtime/session-ipc.md) also provides shared named
synchronization objects and sections, named pipes, bounded job assignment and
child termination. Scheduled CRT `P_NOWAIT` spawning and `_cwait` also support
redirected producer/consumer pipelines. General Windows process creation remains
unsupported. Nothing here was compared with Windows or an Xbox console.

## Winsock overlapped loopback I/O and completion ports

`ws2_32.dll` supports the bounded overlapped form of its process-local IPv4 loopback sockets. `socket()` keeps the documented overlapped-capable legacy behavior, while `WSASocketA/W` accepts `WSA_FLAG_OVERLAPPED` and rejects other flag bits. `WSARecv`, `WSASend`, `WSARecvFrom` and `WSASendTo` validate their x64 `WSABUF` arrays and `WSAOVERLAPPED` storage before starting an operation. When loopback input or stream-window space is already available they complete synchronously, write the byte count, set `OVERLAPPED.Internal` and `InternalHigh`, signal a valid `hEvent`, and queue the associated completion-port packet unless `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS` suppresses that synchronous-success packet. When a stream receive is empty or a stream send has no window space, a bounded per-socket and process-local pending table holds the operation, returns `WSA_IO_PENDING`, and completes it when the loopback peer writes, drains, shuts down or closes. Pending stream sends consume newly opened window space incrementally but publish completion only after their whole captured gather image has been consumed; same-socket send order is retained. Completion-port slots are reserved while an operation is pending, so a later manual-post flood cannot silently consume the capacity needed for that completion.

`WSAGetOverlappedResult` reports successful byte counts and flags or the recorded socket error. A nonblocking query of a live pending operation reports `WSA_IO_INCOMPLETE`; a waiting query parks through the cooperative scheduler and is retried after socket progress. `CancelIo`, `CancelIoEx` and `closesocket` complete canceled operations with `WSA_OPERATION_ABORTED` and their normal event or IOCP notification. `CancelIo` is restricted to operations owned by the calling guest thread; `CancelIoEx` can cancel process-local operations regardless of their owner thread. Completion routines are not silently ignored: a non-null `lpCompletionRoutine` remains an explicit `WSAEOPNOTSUPP` refusal because Xenora has no user APC dispatcher.

`CreateIoCompletionPort` now associates overlapped socket handles as well as overlapped synthetic-file handles. A socket uses the same permanent one-port association and completion-key rules even though its handle lives in the Winsock table rather than the kernel object table. `GetQueuedCompletionStatus` writes a null overlapped output on timeout, and `GetQueuedCompletionStatusEx` uses the documented Win64 `OVERLAPPED_ENTRY` field order: completion key, overlapped pointer, internal status, then byte count. Setting the low bit of `OVERLAPPED.hEvent` suppresses the completion-port packet as Microsoft documents.

`WSAIoctl(SIO_GET_EXTENSION_FUNCTION_POINTER)` resolves the public `WSAID_ACCEPTEX`, `WSAID_CONNECTEX` and `WSAID_GETACCEPTEXSOCKADDRS` GUIDs to guest-callable service trampolines backed by a private Xenora fixture module rather than extra public `ws2_32.dll` imports. `ConnectEx` requires a bound stream socket, performs the deterministic loopback connection synchronously when it can, and copies the optional initial send payload; as documented, a null send buffer makes both the send length and byte-count output irrelevant. `AcceptEx` adopts the caller-created unbound accept socket, writes the receive prefix followed by local and remote address blocks, and waits for first data when `dwReceiveDataLength` is nonzero, including when the connection arrived before any data; a zero receive length completes as soon as a connection arrives. `GetAcceptExSockaddrs` parses those blocks. `SO_UPDATE_ACCEPT_CONTEXT` and `SO_UPDATE_CONNECT_CONTEXT` validate the relevant connected/listener state and are compatibility no-ops because the loopback transfer already installs that state atomically.

The transport remains strictly process-local loopback: there is no host socket, DNS, external route, Internet reachability or Xbox network behavior. Raw completion routines/APCs, external addresses, quality-of-service, IPv6 and provider-specific extension functions other than the three named above remain unsupported. For the scheduled blocking-mode, polling and network-event subset, see [Secure WinHTTP and Winsock loopback readiness](runtime/winhttp-tls-winsock.md). Local verification uses original freestanding PE32+ witnesses through the cooperative scheduler under both the ARM64 DBT and the x86-64 interpreter at quanta 1 and 64, and through the explicitly opt-in native parallel DBT scheduler with two workers at the same quanta. Parallel execution remains experimental and is not schedule-deterministic; this is service compatibility evidence only, not production multicore networking. Independent acceptance and Windows comparison are pending.

Sources: Microsoft Learn documentation for [WSARecv](https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-wsarecv), [WSASend](https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-wsasend), [WSAGetOverlappedResult](https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-wsagetoverlappedresult), [CreateIoCompletionPort](https://learn.microsoft.com/en-us/windows/win32/api/ioapiset/nf-ioapiset-createiocompletionport), [GetQueuedCompletionStatus](https://learn.microsoft.com/en-us/windows/win32/api/ioapiset/nf-ioapiset-getqueuedcompletionstatus), [GetQueuedCompletionStatusEx](https://learn.microsoft.com/en-us/windows/win32/api/ioapiset/nf-ioapiset-getqueuedcompletionstatusex), [CancelIo](https://learn.microsoft.com/en-us/windows/win32/api/ioapiset/nf-ioapiset-cancelio), [CancelIoEx](https://learn.microsoft.com/en-us/windows/win32/api/ioapiset/nf-ioapiset-cancelioex), [AcceptEx](https://learn.microsoft.com/en-us/windows/win32/api/mswsock/nf-mswsock-acceptex), [ConnectEx](https://learn.microsoft.com/en-us/windows/win32/api/mswsock/nc-mswsock-lpfn_connectex), [GetAcceptExSockaddrs](https://learn.microsoft.com/en-us/windows/win32/api/mswsock/nf-mswsock-getacceptexsockaddrs), and [Winsock IOCTLs](https://learn.microsoft.com/en-us/windows/win32/winsock/winsock-ioctls).

## Guest WinHTTP asynchronous completions

`WinHttpOpen` accepts `WINHTTP_FLAG_ASYNC` and refuses every other flag.
Connection, request and WebSocket handles take the asynchronous mode, the status
callback and its mask from the handle they derive from.
`WinHttpCheckPlatform` returns `TRUE`. HTTP/1.1 and WebSocket use the
loopback transport to `127.0.0.1`, `[::1]` and `localhost`. The secure-request
flag enables a validated TLS 1.2 stream behind the same protocol handlers.

`WinHttpSetStatusCallback` accepts
`WINHTTP_CALLBACK_FLAG_ALL_NOTIFICATIONS`, or any combination of the handle
notifications and completion flags. The progress notifications (resolving,
connecting, sending, receiving, redirect and the others) are never raised.

| Call on an asynchronous handle | Completion status | `lpvStatusInformation` |
| --- | --- | --- |
| `WinHttpSendRequest` | `SENDREQUEST_COMPLETE` | the `lpOptional` pointer; the length is `dwOptionalLength` |
| `WinHttpWriteData` | `WRITE_COMPLETE` | a `DWORD` byte count |
| `WinHttpReceiveResponse` | `HEADERS_AVAILABLE` | null |
| `WinHttpQueryDataAvailable` | `DATA_AVAILABLE` | a `DWORD` byte count, zero at the end of the body |
| `WinHttpReadData` | `READ_COMPLETE` | the caller's buffer; the length is the count read, zero at the end |
| `WinHttpWebSocketSend` | `WRITE_COMPLETE` | `WINHTTP_WEB_SOCKET_STATUS` |
| `WinHttpWebSocketReceive` | `READ_COMPLETE` | `WINHTTP_WEB_SOCKET_STATUS` |
| `WinHttpWebSocketShutdown` | `SHUTDOWN_COMPLETE` | null |
| `WinHttpWebSocketClose` | `CLOSE_COMPLETE` | null |

An invalid handle, parameter or handle state is refused by the call itself, as
is a secure request. A transport failure on an asynchronous handle leaves the
call successful (`TRUE`, or `NO_ERROR` for a WebSocket) and raises
`REQUEST_ERROR` with a `WINHTTP_ASYNC_RESULT`, or a
`WINHTTP_WEB_SOCKET_ASYNC_RESULT` on a WebSocket. Microsoft documents the HTTP
`dwResult` identifiers. The value for a WebSocket operation is not documented:
Xenora reports `API_READ_DATA` for a receive and `API_WRITE_DATA` for a send,
shutdown or close, and treats Windows behaviour there as unknown.

Delivery differs from Windows. Xenora starts no worker thread: the transfer runs
on the calling guest thread, and its completion callback runs on that thread
before the call returns. A call made from inside a completion callback returns
first, and its completion is delivered after that callback returns, so a
callback-driven read loop does not recurse. The callback, mask and context are
the ones in effect at delivery. A request holds one undelivered operation
(`ERROR_WINHTTP_INCORRECT_HANDLE_STATE` for another), and a WebSocket one send,
shutdown or close and one receive (`ERROR_INVALID_OPERATION`).

`WinHttpCloseHandle` invalidates the handle first. Its undelivered completions
become `REQUEST_ERROR` with `ERROR_WINHTTP_OPERATION_CANCELLED`, or keep the
failure they already recorded. `HANDLE_CLOSING` follows when the handle has a
context value, and nothing else is delivered for that handle.

`WinHttpWriteData`, `WinHttpQueryDataAvailable` and `WinHttpReadData` accept a
null count pointer on an asynchronous handle and refuse it with
`ERROR_INVALID_PARAMETER` on a synchronous one. Xenora still writes a pointer an
asynchronous caller passes. An asynchronous WebSocket receive reports its count
and buffer type only through `READ_COMPLETE`.

Because a transfer holds its guest thread, a call returns only after the
loopback I/O finishes or times out. A WebSocket receive posted before the guest
has sent what the peer is waiting for therefore times out, a callback that waits
for a later completion of its own thread never receives it, and a transfer in
progress cannot be cancelled. Proxies, external hosts, fragmented
WebSocket messages and the progress notifications remain unsupported. Secure
transport and certificate options are described in
[Secure WinHTTP and Winsock loopback readiness](runtime/winhttp-tls-winsock.md). The
original PE32+ witness `fixtures/pe/winhttp-async/async.c` runs under the ARM64
DBT and the x86-64 interpreter against a scripted loopback server. Nothing here
was compared with Windows or with an Xbox console.

Sources: Microsoft Learn documentation for the
[status callback](https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nc-winhttp-winhttp_status_callback),
[WinHttpSetStatusCallback](https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpsetstatuscallback),
[WINHTTP_ASYNC_RESULT](https://learn.microsoft.com/en-us/windows/win32/api/winhttp/ns-winhttp-winhttp_async_result),
[WINHTTP_WEB_SOCKET_ASYNC_RESULT](https://learn.microsoft.com/en-us/windows/win32/api/winhttp/ns-winhttp-winhttp_web_socket_async_result),
[WinHttpSendRequest](https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpsendrequest),
[WinHttpWriteData](https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpwritedata),
[WinHttpReceiveResponse](https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpreceiveresponse),
[WinHttpQueryDataAvailable](https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpquerydataavailable),
[WinHttpReadData](https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpreaddata),
[WinHttpCloseHandle](https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpclosehandle),
[WinHttpCheckPlatform](https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpcheckplatform)
and
[WinHttpWebSocketReceive](https://learn.microsoft.com/en-us/windows/win32/api/winhttp/nf-winhttp-winhttpwebsocketreceive).

## Local crypt32 string conversion, DPAPI and memory certificate store

`crypt32.dll` exposes a bounded local subset. `CryptBinaryToStringA/W` and
`CryptStringToBinaryA/W` implement the publicly documented base64, headered
base64 (certificate, certificate-request and X.509 CRL envelopes), hex,
hex-ASCII, hex-address and raw-hex formats plus the `ANY` decode variants,
with exact Windows two-pass size probing (the probe size includes the null
terminator; a successful write reports the length without it), `NOCR`/`NOCRLF`
newline control, strict malformed-input rejection (`ERROR_INVALID_DATA`) and
`ERROR_MORE_DATA` for small output buffers. The hex-dump column layout is
Xenora's documented canonical form — sixteen bytes per line, uppercase pairs
separated by single spaces, optional lowercase offset column, then the ASCII
rendering after two spaces — because Microsoft Learn names the formats without
publishing their exact layout.

`CryptProtectData`/`CryptUnprotectData` implement authenticated AES-256-GCM
protection scoped to the emulated process session: a versioned Xenora envelope
(magic `XDP1`, version, flags, description length, random nonce, ciphertext,
tag) keyed by SHA-256 over a host-entropy session secret mixed with the
optional entropy, with the description authenticated but not encrypted. Output
blobs and returned descriptions are allocated in the process heap so guests
release them with `LocalFree` as the public contract requires. Corrupted,
foreign or wrongly keyed envelopes fail authentication with
`ERROR_INVALID_DATA`; null or wild input fails cleanly with
`ERROR_INVALID_PARAMETER`. This is not Windows DPAPI: it uses no macOS
keychain, no user or machine credential store, and protects nothing across
sessions or machines. `CryptProtectMemory`/`CryptUnprotectMemory` obfuscate
memory in place with a session-keyed keystream for exact multiples of the
16-byte block size (other lengths fail with `ERROR_INVALID_USER_BUFFER`);
like the documented in-place contract they provide confidentiality within the
session but no integrity protection.

`CertOpenStore` opens bounded in-memory certificate stores. The supported
named system stores `ROOT` and `Disallowed` hold explicitly populated
session-local trust and distrust certificates. No host certificate database
is consulted. Unknown named stores and external providers fail with
`ERROR_NOT_SUPPORTED`. Memory-store entries retain the legacy outer DER
sequence admission contract. Supported X.509 certificates additionally expose
decoded Win64 `CERT_INFO` structures, whose contents and pointers live for the
lifetime of their reference-counted certificate context. Enumeration consumes
the previous context. The find modes include any, SHA-1 hash, subject
common-name substring and exact DER issuer name. Store closure retains the
existing check and force-close contracts.

`CertGetCertificateChain`, `CertFreeCertificateChain` and
`CertVerifyCertificateChainPolicy` expose bounded explicit-anchor chain
validation and BASE, SSL and Authenticode policies through guest structures.
`CertGetNameStringA/W` supports common-name and DNS-name lookup.
`CryptVerifyMessageSignature` and `CryptVerifyDetachedMessageSignature`
verify the admitted SHA-256 SignedData profile and code-signing chain.
`WinVerifyTrust` accepts the generic verification V2 action for synthetic VFS
files and signed memory blobs, including PE32+ Authenticode verification.

The registered Schannel SSPI subset uses a local pure-Rust TLS 1.2 client and
server, ECDHE P-256, ECDSA or RSA server authentication and AES-128-GCM
application records. It supports explicit credentials, handshake tokens,
stream sizes, remote certificate inspection, encrypted stream buffers and
shutdown tokens. The caller transfers the tokens. There is no host socket,
automatic root import or network revocation service. See
[local TLS, certificate and SSPI profiles](runtime/tls-x509-sspi.md) for
the supported ABI, certificate policy, evidence and limits.

## CNG AES block modes and PBKDF2

`bcrypt.dll` offers AES-ECB, AES-CBC and AES-CFB beside the one-shot AES-GCM
path, and `BCryptDeriveKeyPBKDF2` (#2916). The behaviour below follows the
public Microsoft Learn pages and published NIST and RFC definitions. Where
those pages do not settle a case, the choice made by Xenora is named as such.
None of it has been compared with Windows or Xbox.

### Keys and properties

`BCryptGenerateSymmetricKey` creates 16-, 24- or 32-byte AES keys in the
provider's chaining mode. A new `AES` provider starts in `ChainingModeCBC`.
`BCryptSetProperty` accepts `ChainingModeCBC`, `ChainingModeECB`,
`ChainingModeCFB` and `ChainingModeGCM` on an AES provider or on a key; any
other chaining mode value fails with `STATUS_INVALID_PARAMETER`.
`BlockLength` is 16 and the provider's `ObjectLength` is 512. A key reports
`KeyLength` and `KeyStrength` in bits (128, 192 or 256), because Microsoft
Learn defines key length in bits.

CFB feedback is set by `MessageBlockLength` on a CFB key. The CNG property
identifiers page states that the default is 1 byte (CFB8) and that the block
size, 16, selects full-block feedback (CFB128). Other values, and setting the property on a
provider or on a key in another mode, fail with `STATUS_NOT_SUPPORTED`.

### `BCryptEncrypt` and `BCryptDecrypt` in ECB, CBC and CFB

- The only accepted flag is `BCRYPT_BLOCK_PADDING` (`0x1`). `pPaddingInfo`
  must be null.
- Without padding, the input length must be a multiple of 16 in ECB and CBC
  and of `MessageBlockLength` in CFB, otherwise the call fails with
  `STATUS_INVALID_BUFFER_SIZE`.
- `BCRYPT_BLOCK_PADDING` applies to ECB and CBC. Encryption adds PKCS#7
  padding, from 1 to 16 bytes. Decryption requires a non-empty multiple of 16
  and checks all sixteen candidate positions in one pass; invalid padding fails
  with `STATUS_DATA_ERROR` and writes nothing. Microsoft Learn does not list the
  status Windows returns here, so this code is Xenora's choice. The check is not
  a side-channel or constant-time claim for the whole call. CFB with block
  padding fails with `STATUS_NOT_SUPPORTED` because the public pages do not
  define it.
- ECB takes no IV: a non-null `pbIV` or a non-zero `cbIV` fails with
  `STATUS_INVALID_PARAMETER`. CBC and CFB take a 16-byte IV; any other `cbIV`
  fails the same way. A CBC or CFB operation without an IV is refused: Xenora
  does not assume a zero IV for a null `pbIV`, and what Windows does there is
  not verified. A successful call replaces `pbIV` with the SP 800-38A
  chaining value (the last ciphertext block in CBC, the shift register in CFB),
  so that consecutive calls continue one stream. That this equals the bytes
  Windows leaves there is not verified.
- A null `pbOutput` is a size query. It returns the padded length for padded
  encryption and the input length otherwise, and needs no IV. For padded
  decryption Xenora decrypts to answer with the exact plaintext length, so a
  CBC query needs the IV and corrupted padding fails already at the query.
  A short output buffer fails with `STATUS_BUFFER_TOO_SMALL`.
- Output, `pbIV` and `pcbResult` are written only when the whole operation
  succeeds. A size query and a failed call leave `pbIV` unchanged.
- One call processes at most 16 MiB and fails with `STATUS_INVALID_PARAMETER`
  beyond that. Input and output may be the same buffer.

AES-GCM keeps its earlier one-shot contract. A GCM key still refuses calls
without authenticated cipher mode information.

### `BCryptDeriveKeyPBKDF2`

PBKDF2 follows RFC 8018 section 5.2 with HMAC-SHA1, SHA256, SHA384 or SHA512.
`hPrf` must be an algorithm provider opened with
`BCRYPT_ALG_HANDLE_HMAC_FLAG`; a handle without it, or an unknown handle,
including the predefined algorithm pseudo-handles, fails with
`STATUS_INVALID_HANDLE`. An HMAC-MD5 provider fails with
`STATUS_NOT_SUPPORTED`. `dwFlags` must be zero, `cIterations` at least 1 and
`cbDerivedKey` at least 1. A password or salt may be empty, with either a null
pointer or a readable one.

Xenora adds three bounds, each failing with `STATUS_INVALID_PARAMETER`: 65,536
bytes each for password and salt, 65,536 bytes of derived key, and 2^24 for the
iteration count multiplied by the number of output blocks. The last one limits
the host time of a single call. It admits the largest RFC 6070 case, 16,777,216
iterations of one block, and is not a Windows limit.

### Secret memory

Xenora's copies of AES keys, the working buffers of the ECB, CBC and CFB paths,
and the PBKDF2 password, salt, output and intermediate blocks are overwritten
when released. `BCryptDestroyKey` also clears the caller's key object. This does
not cover the round keys and HMAC states inside the RustCrypto types, copies
held on the stack, the temporary buffers of the GCM path, or the HMAC secret
kept by a CNG hash object. Guest memory owned by the caller is left alone.

Sources: [BCryptEncrypt](https://learn.microsoft.com/en-us/windows/win32/api/bcrypt/nf-bcrypt-bcryptencrypt), [BCryptDecrypt](https://learn.microsoft.com/en-us/windows/win32/api/bcrypt/nf-bcrypt-bcryptdecrypt), [BCryptDeriveKeyPBKDF2](https://learn.microsoft.com/en-us/windows/win32/api/bcrypt/nf-bcrypt-bcryptderivekeypbkdf2), [CNG property identifiers](https://learn.microsoft.com/en-us/windows/win32/seccng/cng-property-identifiers), [NIST SP 800-38A](https://nvlpubs.nist.gov/nistpubs/Legacy/SP/nistspecialpublication800-38a.pdf), [RFC 8018](https://www.rfc-editor.org/rfc/rfc8018), [RFC 6070](https://www.rfc-editor.org/rfc/rfc6070) and [RFC 7914](https://www.rfc-editor.org/rfc/rfc7914).

## Guest asymmetric CNG, NCrypt key storage and PKCS#12

The dependency-free safe-Rust `xenora-cng` crate provides bounded
RSA 2048/3072, ECDSA and ECDH P-256/P-384, X25519, hashes, key derivation
and DER key/container codecs. The registered BCrypt asymmetric services
use distinct provider, unfinalized/finalized key, and agreement-secret
handles. Public RSA and fixed-curve ECC blobs follow the documented
Win64 layouts; X25519 uses the RFC SPKI/PKCS#8 encoding and a synthetic
provider selector.

An explicitly retained `NcryptProfile` passed through
`ServicesState::with_ncrypt_profile` owns the synthetic NCrypt software
key storage across guest startups. A new service instance allocates its
own handles. Named records, enumeration buffers, export permissions and
usage permissions are bounded and validated. The authenticated
`OpaqueTransport` format is profile-local; no host keychain, hardware
provider or on-disk credential store is accessed.

Crypt32 PFX import authenticates the archive before decryption, validates
certificate-to-private-key association, and creates an ephemeral or
named NCrypt association. Private operations enforce the admitted
certificate and live key permissions. The bounded CMS signer supports
a single SHA-256 RSA or P-256 signer, and the encryption path supports
one RSA recipient and AES-256-CBC. All implementation bounds,
unsupported formats, source links and evidence are collected in
[Guest asymmetric cryptography, key storage and PKCS#12](runtime/cng-ncrypt-pkcs12.md).

## XNetworking connectivity, statistics, configuration and preferred-port queries

`xgameruntime.dll!XNetworkingGetConnectivityHint` writes the documented 16-byte `XNetworkingConnectivityHint`: three little-endian 32-bit fields followed by four one-byte boolean fields. Xenora reports `networkInitialized` as true because its bounded networking facility exists, `connectivityLevel` as `None` (1), `connectivityCost` as `Unknown` (0), and `ianaInterfaceType` as IANA `softwareLoopback` (24). The data-limit and roaming booleans are false. This is the honest state of the current machine: it has process-local loopback sockets but no external network route, DNS, proxy or Internet connectivity truth. The local TLS engine does not establish external connectivity. The query must not be read as evidence that a title endpoint is reachable.

`xgameruntime.dll!XNetworkingQueryStatistics` accepts the three documented TCP queued-receive-buffer statistic type values 0, 1 and 2. Each writes exactly the documented 40-byte `XNetworkingTcpQueuedReceivedBufferUsageStatistics` structure: current, peak, total, configured-maximum-drop and any-failure-drop byte counters. Xenora has no kernel-mode TCP queued-receive-buffer allocator, so all five counters are honestly zero. These counters do not describe the process-local loopback stream FIFOs in Xenora's Winsock model and do not imply external network capability. Bytes beyond the exact 40-byte substructure are preserved, as the public union contract requires.

`xgameruntime.dll!XNetworkingQueryConfigurationSetting` accepts the three documented maximum TCP queued-receive-buffer setting values 0, 1 and 2 and writes one little-endian `uint64_t`. Zero is the exact limit of this machine rather than the documented Xbox default, because Xenora has no configurable kernel-mode TCP queued-receive-buffer allocator. `XNetworkingSetConfigurationSetting` is absent rather than pretending that a write can reshape the network implementation.

`xgameruntime.dll!XNetworkingQueryPreferredLocalUdpMultiplayerPort` writes exactly one host-endian `uint16_t` containing UDP port 3074, the documented default preferred local multiplayer port. In Xenora this is a fixed property of the process-local loopback network machine: the implementation has no external route, UPnP negotiation, NAT classification, user network-settings override or fallback decision. The value can be used for a loopback UDP bind, but it is not evidence of router configuration, external reachability or Xbox network behavior.

A null, unmapped or partially unwritable output pointer returns `HRESULT_FROM_WIN32(ERROR_INVALID_PARAMETER)` and writes no success result. Unknown statistic or configuration values return the same invalid-argument `HRESULT` without modifying the output. Registration, change callbacks, security-information queries, asynchronous preferred-port queries and configuration mutation are not implemented. This is locally verified behavior only; it has not been compared with Windows or Xbox hardware.

Sources: [XNetworkingGetConnectivityHint](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/networking/xnetworking/functions/xnetworkinggetconnectivityhint), [XNetworkingConnectivityHint](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/networking/xnetworking/structs/xnetworkingconnectivityhint), [XNetworkingConnectivityLevelHint](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/networking/xnetworking/enums/xnetworkingconnectivitylevelhint), [XNetworkingQueryStatistics](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/networking/xnetworking/functions/xnetworkingquerystatistics), [XNetworkingStatisticsType](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/networking/xnetworking/enums/xnetworkingstatisticstype), [XNetworkingTcpQueuedReceivedBufferUsageStatistics](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/networking/xnetworking/structs/xnetworkingtcpqueuedreceivedbufferusagestatistics), [XNetworkingQueryConfigurationSetting](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/networking/xnetworking/functions/xnetworkingqueryconfigurationsetting), [XNetworkingConfigurationSetting](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/networking/xnetworking/enums/xnetworkingconfigurationsetting), [XNetworkingQueryPreferredLocalUdpMultiplayerPort](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/networking/xnetworking/functions/xnetworkingquerypreferredlocaludpmultiplayerport), and [network initialization and connectivity](https://docs.xbox.com/build/console-features/networking/initialization-connectivity-networking).

## Runtime UTF-16 string handles

The standard registry exposes ten bounded `combase.dll` HSTRING services and
`api-ms-win-core-winrt-string-l1-1-0.dll` aliases: creation, duplication,
deletion, length, raw buffer, emptiness, ordinal comparison, concatenation,
and trimming at either end. Null represents the empty string. Owned strings
preserve embedded NULs and UTF-16 code units, keep a terminating zero, and
release guest backing storage after the final reference. Unknown handles
stop the guest rather than aliasing reused storage. Limits are 4096 live
strings and 1,048,576 UTF-16 units per string; exhaustion returns
`E_OUTOFMEMORY`. A raw buffer is borrowed and must not be modified or retained
past the string lifetime. Caller-owned string references and mutable
preallocation buffers are not implemented. The opt-in COM fixture retains
its separate runtime class and activation contract. Original PE tests provide
local synthetic evidence only.

Sources: [HSTRING](https://learn.microsoft.com/en-us/windows/win32/winrt/hstring),
[WindowsCreateString](https://learn.microsoft.com/en-us/windows/win32/api/winstring/nf-winstring-windowscreatestring),
[WindowsDuplicateString](https://learn.microsoft.com/en-us/windows/win32/api/winstring/nf-winstring-windowsduplicatestring),
[WindowsCompareStringOrdinal](https://learn.microsoft.com/en-us/windows/win32/api/winstring/nf-winstring-windowscomparestringordinal),
and [WindowsTrimStringStart](https://learn.microsoft.com/en-us/windows/win32/api/winstring/nf-winstring-windowstrimstringstart).

## Dynamic module lookup diagnostics

For dynamic module investigations, set `XENORA_MODULE_TRACE=1` on an
experimental run. The diagnostic writes loader flags, the requested DLL name,
its normalized lookup key, provisioned module locations, normalized
`GetFileAttributesW` paths and missing-lookup error codes to standard error.
It does not change service results. A module name in this trace records a
guest request; it does not prove that the module was admitted or initialized.

A local startup trace at 186,281,459 guest entry steps requests
`xgameruntime.dll` with `LOAD_LIBRARY_SEARCH_SYSTEM32` (`0x800`). The
provisioned store is empty, so lookup returns `ERROR_MOD_NOT_FOUND` (126);
the preceding `GetFileAttributesW` returns `ERROR_FILE_NOT_FOUND` (2) for
the same normalized name. These are local observations, not evidence of
DLL initialization or Xbox execution. Xenora's standard registry already
owns `xgameruntime.dll` service names.

Ordinary `--module` and `--system-fixture` admission still rejects any
same-name image. Explicit `--runtime-image` admission checks that the PE is a
DLL and that its export-table module name matches the requested identity;
only this path may overlap a synthetic service module. A dynamic load selects
the provisioned image as the sole owner of its PE exports and gives it an
image-base handle after successful dependency binding and initialization.
`GetProcAddress` on that handle reads the image export table. A missing image
export fails the load with `ERROR_PROC_NOT_FOUND` (127) even when a synthetic
service has the same name and symbol. Earlier static imports remain bound to
their synthetic services. Reference counting, dependency release, TLS and
initializer rollback follow the ordinary runtime-module lifecycle. An empty
store still cannot produce a module handle. This policy is verified with
original byte-built PE fixtures, not with the supplied runtime DLL or Xbox
hardware. The supplied DLL's wider dependency coverage remains unverified.

## Serialized task-queue dispatch

`XTaskQueueDispatchMode::SerializedThreadPool` (2) queues callbacks for a
guest worker, with at most one active callback per port and queue owner.
Nested submissions wait for the active callback to return. A sleeping worker
does not let the nested callback's ready time pin the scheduler clock: the
scheduler uses the actual sleeping thread deadline until the port is free.
The prior failed fixture stopped at guest RIP `0x7f0003a10`, which resolves to
`kernel32.dll!Sleep` in the standard registry (service index `0x3a1`). The
authored PE fixture now exits zero at quanta 64, 1024 and 1,000,000 with the
same 2,000,000-step budget. It verifies non-main-thread execution and that
the second callback starts only after the first has released the port. It also
checks XAsync provider and completion arguments on serialized and ordinary
ThreadPool workers, followed by synchronous termination of both queues. This
follows the public [dispatch-mode contract](https://docs.xbox.com/reference/system/xtaskqueue/enums/xtaskqueuedispatchmode).
The ordinary `ThreadPool` mode remains parallel; Immediate mode and delayed
ordinary ThreadPool callbacks remain unsupported.

The local fixture run measured 1,031 guest instructions at quantum 64 and
1,033 at quanta 1,024 and 1,000,000. These are synthetic guest counts, not
performance or game-startup measurements.

## XAsync terminal cleanup

The bounded XAsync provider now calls `Cleanup` after cancellation, failed or
payload-free completion, and after either successful or failed payload
retrieval. A duplicate `XAsyncCancel` or `XAsyncComplete` after terminal
completion does not call the provider again. Completion checks the active
operation before reading the block callback and reserves callback delivery
before publishing the result. This follows the public [XAsync operation
codes](https://docs.xbox.com/reference/system/xasyncprovider/enums/xasyncop)
and [completion contract](https://docs.xbox.com/reference/system/xasyncprovider/functions/xasynccomplete).
The authored PE fixtures exercise the cancellation and no-payload paths and
a provider-side GetResult failure. A successful payload-bearing operation
that the caller never retrieves still retains its context; full cleanup of
abandoned payloads remains unresolved.

## Opt-in synthetic Gaming Runtime lifecycle

The opt-in synthetic runtime also binds `XSystemGetRuntimeInfo`. The public
`XSystemRuntimeInfo` return value is 16 bytes: an 8-byte current version and
an 8-byte available version. Native ARM64 Clang targeting MSVC x64 emits a
hidden destination pointer in RCX for this aggregate return. Xenora writes
zero to both fields and returns that pointer in RAX. The fixture represents
no installed Gaming Runtime service version, even after its synthetic
`XGameRuntimeInitialize` succeeds. An original PE guest calls the query both
before and after initialization. This is not real service discovery.


`services::gaming_runtime::register_synthetic_lifecycle` registers partial
`XGameRuntimeInitialize` and `XGameRuntimeUninitialize` services separately
from standard services. This models one linked library: repeated initialize
calls succeed without adding references, and teardown releases that library.
Open GDK queue handles, live local XUser handles and open XGameSave provider,
container or update handles make teardown terminal; future initialization
returns `E_GAMERUNTIME_UNINITIALIZE_ACTIVEOBJECTS` (0x89240105).
Open Gaming Runtime queue, local user, or save handles make teardown terminal.
A later initialization returns `E_GAMERUNTIME_UNINITIALIZE_ACTIVEOBJECTS`
(0x89240105).

Microsoft documents two layers: library initialization is idempotent, while
the underlying DLL counts references from libraries. Xenora does not load
that DLL or implement multi-library reference counts. Its
`XGameRuntimeInitializeWithOptions` path accepts only default configuration;
inline and file configuration remain explicitly unsupported. Existing queue
operations retain their separate
bounded contract. Leaked queue handles remain usable under that contract.
Concurrent initialization and teardown remain unverified. The queue lock is
held through teardown so the active-object snapshot stays consistent during
the transition. Xbox startup remains unverified.

The lifecycle unit suite builds the original Scarlett fixture with native
ARM64 tools and executes it through the normal startup API twice, checking
binding, exit status and empty output. The runtime-services suite calls bound
lifecycle and queue imports through translated guest code, checking
closed-handle recovery and terminal active-object failure. These are local
synthetic checks. Independent runtime acceptance remains pending.

Sources: [Initialize](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xgameruntimeinit/functions/xgameruntimeinitialize),
[Uninitialize](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xgameruntimeinit/functions/xgameruntimeuninitialize),
[InitializeWithOptions](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xgameruntimeinit/functions/xgameruntimeinitializewithoptions).

### Session-local authored runtime interfaces

`--gdk-runtime synthetic` selects the public lifecycle. The additional
`--runtime-fixture diagnostics` option installs Xenora's own authored DLL
contract and one session-local interface provider before backend selection.
This is a validated fixture path, not a Microsoft interface provider:

- The seven observed export names and ordinals (`DllCanUnloadNow`,
  `InitializeApiImpl`, `InitializeApiImplEx`, `InitializeApiImplEx2`,
  `QueryApiImpl`, `UninitializeApiImpl`, `XErrorReport`) resolve by name and
  ordinal to one handler each.
- `QueryApiImpl` admits only the exact `(class, interface)` identities that
  the session registered. An unknown identity returns
  `HRESULT_FROM_WIN32(ERROR_NOT_SUPPORTED)` and writes a null output. It never
  invents a Microsoft GUID, provider, account or entitlement.
- An acquired object is a guest-backed COM view. Its vtable contains Xenora
  service trampolines, its reference count lives in guest memory, and
  `AddRef`/`Release`/`QueryInterface` update that same count. `Release` to
  zero frees the private guest heap allocation.
- `GetActiveResources` reports the process's live GDK queue and XAsync
  resources. `GetLifecycleState` reports live provider objects and
  `GetModuleIdentity` returns Xenora's stable synthetic module identity.
- `DllCanUnloadNow` returns `S_FALSE` while the contract has initialization
  references, live objects or server locks.

The class and interface identities in
`services::gaming_runtime::provider` are original to Xenora and exist only for
independently authored fixtures. The provider does not implement the private
GDK interface GUIDs or their method tables. Authentication, licensing,
purchase, entitlement and user-identity results remain explicitly unsupported.
`--runtime-fixture` and `--refuse-private-runtime-exports` are mutually
exclusive because both own the same export names.

Original fixtures exercise the path through the real CLI: a static-import
guest acquires and releases the object, and a dynamic guest loads
`xgameruntime.dll`, resolves named and ordinal exports, initializes, acquires
the interface, uninitializes and frees the module. A third fixture covers the
public lifecycle only, loading the module dynamically, calling
`XGameRuntimeInitialize`, checking that `XSystemGetRuntimeInfo` reports no
installed service version, and unloading. All three return exit status zero
locally. These checks validate Xenora's own contract only.

This provider is original Xenora code. The locally inspected GPL-3.0
reference runtimes were used to compare documented behavior; no source code
from them was copied or translated.

### Measured private runtime exports

`--gdk-runtime synthetic --private-runtime-exports` serves the six private
names that the static `xgameruntime.lib` looks up with `GetProcAddress`:
`InitializeApiImpl`, `InitializeApiImplEx`, `InitializeApiImplEx2`,
`QueryApiImpl`, `UninitializeApiImpl` and `XErrorReport`. The same flag also
answers `DllCanUnloadNow` and the seven observed ordinals. It is exclusive
with `--refuse-private-runtime-exports` and with `--runtime-fixture`, because
all three own the same export names.

The call shapes are the ones an independently written compatible
implementation measured from retail executable calls, plus the layout of the
public GDK headers. They are not taken from a leaked SDK, are not Microsoft's
private ABI documentation, and have not been verified on Xbox hardware:

- `InitializeApiImpl(u32 gdk, u32 services)`,
  `InitializeApiImplEx(u32 gdk, u32 services, u8 mode)` and
  `InitializeApiImplEx2(u32 gdk, u32 services, u8 mode, const ApiImplOptions*)`
  increment a session reference count and answer `S_OK`. The first call
  records the version pair; a later different pair is recorded and traced but
  is not turned into an error the measured implementation does not return.
  A version word wider than 32 bits is refused rather than truncated.
- `QueryApiImpl(const GUID* class_id, REFIID iid, void** out)` writes null to
  `out`, then dispatches on the class id only. A null or unknown class, or a
  null output pointer, answers `HRESULT_FROM_WIN32(ERROR_NOT_SUPPORTED)`. For
  a served class, a foreign interface id answers `E_NOINTERFACE`.
- `UninitializeApiImpl()` decrements the reference count while it is positive
  and answers `S_OK`, including when nothing was initialized.
- `XErrorReport(HRESULT, const char*)` captures a bounded copy of the message
  in local process memory. Nothing is sent anywhere. A non-null message that
  cannot be read is refused with `E_INVALIDARG`; it is never replaced by an
  empty string.
- `DllCanUnloadNow` answers `S_OK` only when the reference count is zero and
  no interface object is live.

Only `XThreadingImpl` is served. Its object is a guest COM view whose vtable
has 31 slots: `QueryInterface`, `AddRef`, `Release`, then the interface
methods in declaration order. The reference count lives in guest memory and is
authoritative. `QueryInterface` validates the interface id, `AddRef` and
`Release` update the count, and `Release` to zero frees the private guest heap
allocation.

Twenty-seven slots reuse the named exports Xenora already registers, so a slot
and its export run the same handler: `XAsyncGetStatus`, `XAsyncGetResultSize`,
`XAsyncCancel`, `XAsyncRun`, `XAsyncBegin`, `XAsyncSchedule`, `XAsyncComplete`,
`XAsyncGetResult`, `XTaskQueueCreate`, `XTaskQueueCreateComposite`,
`XTaskQueueGetPort`, `XTaskQueueDuplicateHandle`, `XTaskQueueDispatch`,
`XTaskQueueCloseHandle`, `XTaskQueueSubmitCallback`,
`XTaskQueueSubmitDelayedCallback`, `XTaskQueueRegisterWaiter`,
`XTaskQueueUnregisterWaiter`, `XTaskQueueTerminate`,
`XTaskQueueRegisterMonitor`, `XTaskQueueUnregisterMonitor`,
`XTaskQueueGetCurrentProcessTaskQueue`, `XTaskQueueSetCurrentProcessTaskQueue`,
`XThreadSetTimeSensitive`, `XTaskQueueIsEmpty`, `XThreadAssertNotTimeSensitive`
and `XThreadIsTimeSensitive`. Before the shared handler runs, the interface slot
validates that the object belongs to this service and forwards the declared
number of arguments. A call that passes fewer arguments than the handler needs
faults instead of reading a zero-filled argument.

Only `XAsyncBeginAlloc` remains `E_NOTIMPL` because it has no public Microsoft
documentation or verified signature. No interface version, platform identity,
account, entitlement, authentication or purchase result is invented. Every other
class answers `HRESULT_FROM_WIN32(ERROR_NOT_SUPPORTED)`.

An original PE32+ fixture exercises dynamic discovery of the six names, an
ordinal alias, initialization, `QueryApiImpl`, task-queue creation, callback
submission and dispatch, the refusal paths, release and unload through the
real loader. Xenora's own regression tests also cover null and unreadable
pointers, foreign interface ids, unknown classes, an unreadable required stack
argument, an object from another service and reference-count teardown.

## XTRE application startup orchestration

`xenora_xtre` adds a host-side orchestration API over the existing loader,
service registry, cooperative scheduler and opt-in Gaming Runtime lifecycle.
The name XTRE identifies this orchestration layer; it is not an Xbox runtime
and does not authenticate a title.

`ApplicationConfig::single(name, image, expected_exit_code)` describes one
caller-supplied PE32+ executable with no companion modules. Callers may add
`ModuleImage` values, choose a `GuestLayout`, set an entry `step_budget` of
`1..=10_000_000`, set an optional cooperative quantum of `1..=4096`, opt into
the synthetic Gaming Runtime with `gaming_runtime`, select an optional logical
storage scope with `with_storage_scope`, select a graphics backend with
`with_graphics_backend`, and declare the expected process exit status. A
storage scope is 1 to 64 ASCII letters, digits, hyphens or underscores.
`GraphicsBackend` is `none`, `reference` or `metal`. `validate` rejects empty
or path-like names, duplicate image names, wrong PE kind, images over 64 MiB, a
package over 256 MiB, an unaligned or overflowing guest layout, an invalid
storage scope and out-of-range budgets before any session exists. Bytes come
from the host; this layer performs no host filesystem search,
console-container inference or title authentication.

`RuntimeSession::new(config)` creates one isolated `ServicesState` with a
deterministic clock and the logical application name as the guest command
line. A selected storage scope is published to the guest as the
`XENORA_STORAGE_SCOPE` environment variable; it remains a logical name and is
never converted to a host path. A selected `Metal` backend installs the
existing `xenora::hosted_graphics::install_metal` adapter before launch and
fails session creation if no native device is available. That adapter installs
both flat and translated textured renderers, so guest texture sampling uses the
same production path as the CLI. `Reference` selects the deterministic software
rasterizer. `RuntimeSession::state()` exposes that
same state to host integrations.
`RuntimeSession::launch(self)` or the convenience function `run(config)`
register standard services, optionally register `register_synthetic_lifecycle`,
select single-image or explicit-package startup, and stop at the first
observable failure. A session is consumed by launch; a later attempt needs a
fresh session, and one session cannot observe another's handles, task queues,
command line or Gaming Runtime state.

Call `RuntimeSession::with_startup_files` or `PersistentSession::with_startup_files`
with a `Vec<(String, Vec<u8>)>` before launch to install explicit binary
snapshots. The host can obtain the bytes from a producer session with
`ServicesState::file_contents`. Paths are relative to the synthetic `C:`
root, with an optional drive-root prefix. Parent directories must already
exist. Normalized duplicate names, existing drive entries, invalid names and
exhausted limits fail with the `config` phase and `startup-files` code
before any file from that batch becomes visible. A batch supplies at most
16 MiB of bytes and shares the existing file count and storage budget with
the rest of that drive. The new files receive the drive's normal timestamps
and are writable by the receiving guest. A snapshot carries bytes alone.
Each session owns its drive independently of the host filesystem.
`xenora-pe-session --startup-file <guest-path> <host-path>` reads up to 256
explicitly selected regular files into that same bounded drive before
guest execution. Separately, an interactive `stop` line requests the
same verified shutdown as closing stdin. Replay plans retain their numeric
line format.

`xenora::persistent_session` owns the authored persistent-session ABI shared
by the CLI worker and XTRE. It registers `XenoraSessionNextInput`,
`XenoraSessionPresent` and `XenoraSessionFinish` from
`xenora-session-v1.dll`, checks that only the main guest thread calls them,
validates the four-byte `XenoraSessionNextInput` destination before publishing
Ready or reading a host request, requires one bounded presentation per input,
and refuses to finish while any runtime handle is open. The CLI translates the
same host operations to its worker pipes; XTRE does not define a second
protocol.

`PersistentInputs::new()` builds a host-owned queue with `input`, `inputs` and
`stop` methods. `PersistentSession::new(config, inputs)` requires the
`reference` or `metal` graphics backend and binds that queue to the shared
protocol. `state()` exposes the same `ServicesState` before launch for journal
or frame inspection; `launch()` runs the guest until it consumes the stop
request and returns a `PersistentReport` with the ordinary `StartupReport` and
each captured `PersistentFrame`. A guest that asks for input after the stop
request, presents at the wrong boundary, uses the wrong backend, omits a
presentation, or finishes with open handles stops at the first
`persistent-session-abi` failure. The queue accepts at most 64 inputs.

The native app and `xenora-pe-session` accept any bounded guest PE the user
selects without asking for an executable or companion SHA-256. The CLI still
accepts `--sha256` and a per-`--package` digest as optional caller-supplied
integrity checks; a mismatch is an explicit refusal, not an authorization
gate. Omitting a pin does not relax PE parsing, module role checks, the
combined 64 MiB input bound, regular-file reads, import and mapping budgets,
the session ABI, step and phase deadlines, or handle cleanup. The frame
SHA-256 in the worker transcript verifies returned pixels, not the executable.
No ownership, acquisition or provenance prompt is part of file loading.

`StartupReport` records the application name, module count, Gaming Runtime
flag, optional storage scope, graphics backend, ordered milestones, total
bound imports, completed TLS callbacks, instructions executed, final
`ExitReason`, numeric exit status, open-handle count and captured standard
streams. `Milestone::kind()` uses stable strings: `config-validated`,
`services-prepared`, `storage-scope-prepared` when a scope is selected,
`graphics-prepared` when a backend is selected, `parsed`, `mapped`,
`relocated`, `imports-bound`, `tls-completed`, `entering`, `exited` and, for a
package, `package-initialized` and `package-shutdown`. The
single-image path reports
all loader bindings, including host services. The package path adds host-service
dispositions to the loader's package-export slot count because those bindings
occupy the same import address table but are reported in a different list.

`RuntimeSession::launch_with_diagnostics` and
`PersistentSession::launch_with_diagnostics` return the existing report
alongside a `LaunchDiagnostics` value. `entry_guest_steps` matches the
report's `instructions_executed` field. `dbt` contains the loader's dynamic
binary translation counters for the main engine during startup and entry.
Package detach uses a separate engine. `LaunchDiagnostics::summary_json`
provides the same values and a `dbt_scope` string for machine readers.

`summary_json` is a compact machine-readable summary. Its `exit_reason` uses a
fixed vocabulary such as `process-exit`; the loader's human-facing `ExitReason`
display text remains available in the `exited` milestone but is not a stable
ABI. A `FirstFailure` reports a `FailurePhase` of `config`, `services`,
`package`, `imports`, `initialization`, `execution` or `shutdown`, a stable code
and a message. It never substitutes a later error for the first one, and an
unexpected exit, a dirty module detach, an unresolved import or a leftover guest
handle is a failure rather than silent success.

The original `fixtures/pe/xtre-startup.cpp` is built by
`fixtures/pe/build-xtre-startup.sh --check` with native ARM64 tools and an
x86-64 PE32+ guest target. It drives the documented XAsync provider operations
`Begin` (0), `DoWork` (1), `GetResult` (2) and `Cleanup` (4) through the merged
`xgameruntime.dll` protocol, checks the completion callback and payload, and
uses the opt-in Gaming Runtime lifecycle. Cancel (3) is not exercised. The
acceptance suite also reuses the original multi-DLL package fixture and covers
invalid configuration, an exit-status mismatch and an unresolved package export.
Five tests in `crates/xtre/tests/startup_slice.rs` pass locally after rebasing
onto current main (`a1b69294`).

The original `fixtures/pe/xtre-storage.cpp` is built by
`fixtures/pe/build-xtre-storage.sh --check`. It reads
`XENORA_STORAGE_SCOPE`, creates `C:\xtre-storage-<scope>`, writes and rereads
a sixteen-byte journal through `ucrtbase.dll` file services, and exits with the
first failed check. The host verifies the journal through the session's
`ServicesState` and checks that a second session cannot see the first session's
directory. Four tests in `crates/xtre/tests/storage_scope.rs` cover two
isolated scopes, the maximum scope length, a missing scope and invalid scope
names. The fixture declares
seven imports: `GetEnvironmentVariableA` and `ExitProcess` from `kernel32.dll`,
plus `_mkdir`, `_open`, `_write`, `_read` and `_close` from `ucrtbase.dll`.

The existing original `fixtures/pe/package-scene` package is the graphics
acceptance fixture. Its executable and provider DLL draw two frames through the
standard graphics services and export 96 bytes to `C:\package-frames.bin`; the
host checks the export and the last `FramePresentation` through
`ServicesState`. `crates/xtre/tests/graphics_startup.rs` covers the reference
backend twice, the native Metal backend behind an `ignored` GPU test, a rejected
provider DLL and backend-name validation. The reference case ran locally in the
ordinary CPU suite and the native Metal case passed locally on Apple Silicon.

This slice has no native launcher, CLI command or app UI. Scoped storage is a
directory on the synthetic in-memory `C:` drive, not a host filesystem mapping;
it has no persistence beyond the session and no quota separate from the drive.
Headless Metal startup is covered; a native window, a first-frame host loop and
the persistent interactive session remain in their separate lanes; dynamic
module load/unload and wider C/C++ runtime completion remain with their owners. The full loader
robustness suite still fails in debug on merged XAsync unchecked pointer
arithmetic at `crates/loader/src/services/xasync.rs:269`, whose fix belongs to
the runtime owner's lane. The XTRE fixture uses valid guest pointers and does
not mask that defect. No Xbox startup, hardware execution, authenticated SDK
material, commercial title, independent acceptance or game compatibility is
claimed.
### Native cross-queue shared-event timelines (#2182)

`NativeCompute::new_timeline_scheduler` creates an original `MetalTimeline`
with separate compute, render and copy/upload command queues on the same native
Metal device. Each queue owns one `MTLSharedEvent`. Successful submissions
signal monotonically increasing nonzero values beginning at one; a submission
may wait on as many as eight dependency values already issued by the same
scheduler. The scheduler serializes reservation and commit order within each
queue and also makes each command wait for the preceding value on its own
shared event, so a later scalar signal cannot falsely satisfy a wait for
earlier overlapping work, while different queues may still progress
concurrently. At most sixteen committed or
reserved command buffers may be incomplete. Foreign scheduler
dependencies, zero or reserved values, excess dependencies and exceeding the
in-flight bound are explicit validation errors.

The encode callback receives a normal retained-reference `MTLCommandBuffer`,
encodes its own trusted commands and must not commit it. Xenora encodes the
requested event waits before the callback and the queue-timeline signal after
it, then performs the single commit. Metal therefore retains command resources
until execution completes; dropping a source buffer after submission is valid.
The callback is trusted low-level Metal encoding, not a guest command language,
shader compiler, resource-state model or display-composition contract.

`MetalTimelineSubmission` exposes the queue and monotonic value and produces a
dependency token for later submissions. `wait` uses a bounded one-second host
wait. `wait_timeout` accepts a shorter explicit budget, is retryable after a
timeout, and collects a terminal result exactly once. Collected results include
queue, value, host round-trip time, wait time and an optional Metal GPU timestamp
span when the runtime publishes usable timestamps. These are correctness-gated
hooks for controlled benchmarks, not benchmark results or evidence of display
presentation. Completed-value queries read the shared events directly. Dropping
a token before completion does not cancel GPU work; the entry is abandoned and
retired when terminal, bounding resource lifetime without hiding errors from a
caller that still owns a token.

The native tests use trusted authored integer kernels, a buffer copy and a small
RGBA8 render target. They check an asynchronous compute -> copy/upload -> render
-> compute chain by exact CPU readback, retryable timeout behavior, validation
failures, the sixteen-command bound, retained-resource lifetime, and concurrent
cross-queue stress retirement under Metal API/GPU validation. They are synthetic
local verification only. They do not implement Xbox graphics fences, guest
presentation, a command-list scheduler, game execution, independent acceptance
or a performance claim.
## Apple Silicon UMA zero-copy buffers (`xenora_metal::uma`)

`UmaSharedBuffer` wraps 16 KiB VM-page-aligned host memory directly as a
`StorageModeShared` `MTLBuffer` via
`newBufferWithBytesNoCopy:length:options:deallocator:` (`deallocator = nil`):

- Requires `MTLDevice::hasUnifiedMemory()`, non-zero size within
  `MAX_UMA_BUFFER_BYTES` (`64 MiB`), and exact multiples of
  `APPLE_VM_PAGE_SIZE` (`16 KiB`) for `allocate_exact_pages`.
- Owns both the `Retained<MTLBuffer>` (dropped first) and the host
  `PageAlignedBacking` allocation (freed second) so Metal never outlives the
  mapped host pages.
- `NativeCompute::dispatch_uma_words` enforces bounds and executes synchronously
  with `waitUntilCompleted` so host and GPU accesses are cleanly ordered without
  staging copies or readback blits. Asynchronous guest-timeline pipelining and
  arbitrary caller-owned raw pointer borrowing remain outside this interface.
- `NativeBuffer` is the non-zero-copy counterpart: a device-allocated shared
  `MTLBuffer` of exactly 1..=`MAX_UMA_BUFFER_BYTES` bytes with checked
  `write_words`/`read_words` helpers. It exists for bounded host-visible churn
  and differential benchmarks; it makes no zero-copy claim.

### Local memory-path and detiling observations

- The `memory_compare` benchmark (Apple M1 Max, macOS 27.2.1, Xcode 27.2,
  Metal validation off, lightly loaded host) timed rounds of 16 allocations of
  64 KiB, each written, read back and compared, over 30 samples after three
  warm-up rounds, in two runs. Round medians were 0.098 ms for placement
  `HeapArena` sub-allocation (about 10,200 MiB/s of payload), 0.111 to
  0.113 ms for `UmaSharedBuffer` (about 8,900 MiB/s) and 0.248 to 0.249 ms for
  raw device `NativeBuffer` churn (about 4,000 MiB/s). These are host round
  times, not GPU time.
- The same benchmark compared 512×512 RDNA 2 tiled BC1 and BC7 detiling
  (16,384 blocks, 4 KiB and 64 KiB swizzles) with the independent CPU
  `linearize_cpu` reference, asserting equal bytes. CPU medians were 0.123 to
  0.154 ms per call and GPU `detile_tiled_bc` medians 0.352 to 0.436 ms. The
  GPU call compiles its pipeline and creates a command buffer every time, so at
  this size a one-shot GPU detile is slower than the CPU.

## Persistent compute pipeline binary archives (`xenora_metal::archive`)

`PipelineBinaryArchive` wraps Apple `MTLBinaryArchive` with bounded host persistence:

- File hygiene: rejects empty paths, symlinks at the target path, non-regular files, and archives exceeding `MAX_ARCHIVE_BYTES` (`64 MiB`), and writes via an atomic sibling temporary file rename (`serializeToURL_error` + `fs::rename`).
- Validation isolation: archives record whether `MTL_SHADER_VALIDATION=1` was active when opened or created, and `NativeCompute::attach_binary_archive` / `prepare_compute_pipeline` fail explicitly if the attached archive does not match the active validation state.
- Scope: accelerates compute pipeline builds on `NativeCompute` (`create_binary_archive`, `open_binary_archive`, `attach_binary_archive`, `save_binary_archive`, `detach_binary_archive`, `binary_archive_stats`). Render pipelines, dynamic libraries, and unkeyed cross-validation archive sharing are outside this interface.


### Guest Windows Imaging Component (WIC)

The `xenora-imaging` crate returns bounded, tightly packed straight-alpha
RGBA8 images from PNG, baseline JPEG, BMP/DIB, top-level 2D DDS, GIF and
TIFF. PNG and TIFF Deflate reuse the exact-output zlib decoder in `xenora-streaming` backed by macOS
system zlib, and DDS reuses the `xenora-texture` BC decoders. The loader
registers `windowscodecs.dll` factories for both public WIC class identifiers,
guest-memory and read-only synthetic-drive streams, multi-frame sources,
pixel converters, scalers, clippers, flip rotators, encoders and bitmap locks.
Source resolution is a fixed synthetic 96 DPI. Pixel-copy strides, rectangles, guest memory and
reference lifetimes are checked. Fant uses area integration, with separate
nearest, bilinear and cubic modes.
See the [guest WIC interface contract](runtime/wincodec.md) for supported
formats, COM methods, arithmetic and explicit unsupported cases; the
[extended pipeline contract](runtime/render2d-dwrite-wic.md) documents
multi-frame decoding, encoding and WIC/Direct2D interoperation.

### Explicit guest DXGI presentation

The loader's [`dwrite.dll` and `d2d1.dll` subsets](runtime/d2d-dwrite.md)
expose the public DirectWrite font collection, face, format and layout
interfaces, the text analyzer, and the Direct2D geometry, brush, layer,
WIC bitmap and DXGI-surface render-target interfaces. Rasterization is
original clean-room CPU work in `xenora-render2d`; `EndDraw` flushes exact premultiplied frames into the
canonical swapchain back buffer through
`GraphicsContext::dxgi_write_surface_frame`, so `GetBuffer`/`Present`
interop is unchanged.

The loader's [`dxgi.dll` subset](runtime/dxgi-swapchain.md) maps a live USER32
window and either a Xenora direct queue or a D3D11 device to a bounded
flip-model swapchain. Synthetic display modes, closest matching, Factory5
tearing capability and windowed ResizeTarget are exposed. The standalone
`IDXGISurface` guest identity returned by `GetBuffer` is a live alias of a
swapchain-owned render target; the D3D11 path retains a logical texture. COM references and recorded resource commands
block replacement of a back-buffer. `GraphicsContext::dxgi_presented_frames`
exposes the recent successful explicit presentations, and
`dxgi_total_presented_frames` preserves the cumulative count. The native
adapter executes an RGBA8 Metal upload and headless ring blit with checked
completion and texture readback. Presentations with a positive interval and
zero flags wait cooperatively for 17 milliseconds per interval on the guest
scheduler. The synthetic window, adapter and timing model use no physical
host display timing or Xbox ABI.

### Native bounded presentation surfaces (#2181)

`xenora-metal` exposes `MetalPresenter`, an original bounded presentation
contract for native ARM64 macOS. A surface is either a configured
`CAMetalLayer`/`CAMetalDrawable` target using BGRA8Unorm, or a headless
ring of shared RGBA8Unorm textures. Apple's layer-supported formats are
listed in [CAMetalLayer.pixelFormat](https://developer.apple.com/documentation/quartzcore/cametallayer/pixelformat). Constructors accept dimensions from 1 through 4096 pixels per
axis. Frame numbers start at one, and one `MTLSharedEvent` tracks the ordered
GPU work. Each encoded command waits for the preceding signal. Before frame
`n` is acquired, the presenter checks that frame `n - 3` reached a successful
terminal command status; at most three frames are in flight. The
`completed_sequence` value advances through the contiguous prefix of
successfully completed commands, even if later event signals arrive earlier.
A timeout preserves the submitted command records for retry. A texture may
be reused after completion. The command wait budget is one second per call, and
failed or unavailable layer acquisition returns an explicit error.
Layer surfaces may be resized to zero while a native view is minimized;
acquisition then returns an explicit drawable-loss error. Resize first waits for already
submitted frames so the three-frame bound survives the target exchange, then
recreates the headless ring or updates the layer drawable size. `flush` waits
for all submitted frame numbers and checks terminal command status.
`finish_and_wait` also uses the bounded completion check. The unsafe RGBA8
readback helper requires synchronized, non-mutating access and rejects
mismatched format, storage, texture type, mip count, array length, depth,
sample count and extent before calling Metal. Event completion
records GPU work and provides no display-compositor evidence.

The CLI example `xenora present --mode headless` renders authored RGBA8 clear
frames into the headless ring and checks exact CPU readback. On native macOS,
`xenora present --mode window` attaches the layer to a small AppKit window,
pumps window events, applies bounded positive or zero resize dimensions,
submits authored color frames and flushes before shutdown. These examples are
synthetic host-authored frames only: they do not execute a game, do not use a
compatibility layer, and make no display-compositor, Xbox hardware or
independent-acceptance claim.

The native adapter adds `objc2-app-kit` and `objc2-quartz-core` 0.3.2. The
locked registry manifests declare Zlib OR Apache-2.0 OR MIT and identify
[objc2 revision `7b1abfd750a2cacaea71d6a56ecfb83cb7de560b`](https://github.com/madsmtm/objc2/tree/7b1abfd750a2cacaea71d6a56ecfb83cb7de560b).
MIT is the selected option. Preserve the existing [upstream licensing notice](../licenses/objc2-LICENSE.md)
and [MIT text](../licenses/objc2-LICENSE-MIT.txt) for both packages. The
[redistribution review](licenses.md#runtime-redistribution-review) records the
remaining SDK and earlier-attribution questions. No Apple SDK files ship here.

Class A local synthetic evidence: ten focused native Metal tests, including
three asynchronous submissions and incompatible metadata refusal, passed
with API and GPU validation enabled. The headless command checked 350 exact
RGBA8 pixels over ten 7-by-5 frames. The native AppKit command submitted three
CAMetalLayer frames at an 80-by-60 initial content rectangle. A forced GPU
command fault and physical display output were not exercised.


## Synthetic guest HID, SetupAPI and DirectInput 8

The dependency-free `xenora-hid` crate parses bounded USB HID report
descriptors and manipulates reports in little-endian bit order. The guest
`setupapi.dll` and `hid.dll` services enumerate connected synthetic
GameInput devices, open typed HID handles through the ordinary file services,
and interpret or submit reports using opaque process-local preparsed data.
The `dinput8.dll` factory provides ANSI and wide callback enumeration, data
formats, state, buffered device events and clock-driven synthetic effects
over the same host publications. See the [input profile and evidence
limits](runtime/hid-setupapi-dinput8.md) for the layouts and refusal cases.

## Host GameInput-style input snapshots (`xenora_gameinput`)

`GameInputHost` is a host-only deterministic input model with explicit synthetic
keyboard, mouse and gamepad devices, bounded printable display names, monotonic
connection IDs and lifecycle metadata. Producers publish immutable microsecond-
timestamped state snapshots; per-device timestamps cannot regress and payload
kinds must match device kinds. Reading queries expose current, next, previous
and at-or-before-time lookup over bounded retained history. Device lifecycle
callbacks are registered by token, independently queue at most 256 events and
are invoked only outside the input-state lock by explicit dispatch. At most 16
devices, 64 callbacks and 1,024 retained readings exist. The guest-facing COM
subset is described in [GameInput v0 guest interface](#gameinput-v0-guest-interface).
Physical HID capture outside the application input path, aggregate devices,
keyboard-layout translation and commercial-title behavior remain unsupported.

The guest loader has a separate [GameInput v0 polling slice](runtime/gameinput-host.md#guest-gameinput-v0-gamepad-polling)
for host-published gamepad slots. A guest can obtain the logical device for a
reading and filter future current-reading calls to that connection.

## Synthetic frame pipeline (`xenora_frame`)

`xenora-frame` is the boundary between the guest runtime and its renderers. It
has no dependencies. `Op` describes a texture upload, a clear, a render pass of
`Draw`s or a texture readback; a `FrameBackend` owns texture contents and
executes ops in order, and `validate_op` is the shared admission rule every
backend applies to the whole submission before executing any of it. Buffers are
not backend objects: the loader resolves each vertex, index and constant range
into an immutable `BufferSlice`, and gives default-heap contents a cache key
that never names two contents. `SoftwareBackend` is the reference;
`xenora_metal::frame::MetalFrameBackend` is the native implementation and
shares no rendering code with it. A `Submission` may complete later than the
call that made it; the loader applies its readbacks and signals its fence only
when it collects it. The Metal backend orders its submissions on a
`MetalTimeline` and keeps a detached `MetalTimelineTicket` per submission. The guest ABI is described in
[Guest frame pipeline](runtime/guest-frame.md). The programs are authored for
Xenora; this interface makes no console compatibility claim.

## Shell path services (`shlwapi.dll`, `kernelbase.dll` and `shell32.dll`)

The synthetic guest runtime implements the documented Win32 path and command
line surface over the synthetic `C:` drive, with no host filesystem access
(`#2930`). The contract is the public Microsoft Learn behaviour for each
function; nothing below is compared with Windows or Xbox.

`shlwapi.dll` exports 49 ANSI and wide entries. `PathCombine`, `PathAppend` and
`PathCanonicalize` share one textual core with `MAX_PATH` (260) limits, drive,
UNC, rooted and extended-length prefixes, `.` and `..` element removal and the
documented single-separator joins. `PathAddBackslash`, `PathRemoveBackslash`,
`PathRemoveFileSpec`, `PathStripPath`, `PathRemoveExtension`,
`PathFindFileName`, `PathFindExtension` and `PathRenameExtension` edit or answer
addresses inside the caller's `MAX_PATH` buffer, and whole-volume roots are
left alone. `PathIsRelative` and `PathIsRoot` answer the documented booleans.
`PathFileExists` and `PathIsDirectory` consult the guest virtual filesystem and
set `ERROR_FILE_NOT_FOUND`, `ERROR_PATH_NOT_FOUND` or `ERROR_INVALID_NAME` for
the documented failures; a file answers `PathIsDirectory` as false without
changing the last error. The `StrCmpIC`, `StrCmpNIC`, `StrStr`, `StrStrI`,
`StrChr`, `StrChrI`, `StrPBrk`, `StrToInt`, `StrToIntEx` and `StrToInt64Ex`
helpers follow the ASCII folding and `STIF_SUPPORT_HEX` (`0x`/`0X`) rules, with
out-of-range digits wrapping in the documented 32-bit form. Case folding is
ASCII-only, `PathIsDirectoryEmpty` is intentionally absent, and paths longer
than `MAX_PATH` are refused instead of being silently truncated.

`kernel32.dll` exports 15 `PathCch` entries also reachable through
`kernelbase.dll` and `api-ms-win-core-path-l1-1-0.dll`. The combining,
appending and canonicalizing forms return `S_OK` or `S_FALSE` and refuse a
result longer than `PATHCCH_MAX_CCH`; without `PATHCCH_ALLOW_LONG_PATHS` they
apply the documented `MAX_PATH` limit and answer
`PATHCCH_E_FILENAME_TOO_LONG`, while an out-of-range capacity or a null
argument answers `E_INVALIDARG` or `E_POINTER`. `PathCchSkipRoot` and
`PathCchIsRoot` report the root rules, including the two-element UNC root.
`PATHCCH_DO_NOT_NORMALIZE_SEGMENTS`, `PATHCCH_ENSURE_IS_EXTENDED_LENGTH_PATH`
and `PATHCCH_ENSURE_TRAILING_SLASH` are honoured; every other flag is accepted
and ignored.

`shell32.dll` exports six entries. `SHGetKnownFolderPath` and
`SHGetFolderPathA/W` answer nine public known folders (`FOLDERID_Profile`,
`FOLDERID_LocalAppData`, `FOLDERID_RoamingAppData`, `FOLDERID_Documents`,
`FOLDERID_SavedGames`, `FOLDERID_Desktop`, `FOLDERID_ProgramData`,
`FOLDERID_Windows` and `FOLDERID_System`) whose `KNOWNFOLDERID` values and
`CSIDL` numbers come from the public headers. `KF_FLAG_CREATE` and
`CSIDL_FLAG_CREATE` create the directory inside the synthetic profile with no
host directory; an unknown identifier, a reserved token other than `0`/`-1`
and a null output answer the documented `E_INVALIDARG` or `E_POINTER`, and the
path is allocated with `CoTaskMemAlloc` so the guest frees it with
`CoTaskMemFree`. `SHCreateDirectoryExA/W` builds a bounded recursive tree and
answers `ERROR_SUCCESS`, `ERROR_ALREADY_EXISTS`, `ERROR_FILE_EXISTS` or
`ERROR_BAD_PATHNAME`. `CommandLineToArgvW` applies the documented `2n`/`2n+1`
backslash rules and `argv[0]` rule, returns one `LocalAlloc` block of `n`
pointer slots followed by the UTF-16 strings, answers
`ERROR_INVALID_PARAMETER` for a null line or count, and falls back to the CRT
command line for an empty line.

An original freestanding PE32+ x86-64 witness and a registry-level test suite
cover the surface. The witness passed locally on the ARM64 dynamic binary
translator and the x86-64 interpreter; it creates and queries the synthetic profile
folders, parses command lines, exercises every `PathCch` result class and
checks the negative unknown-folder, null-output and over-long-name cases.
These are synthetic-drive results, not Windows or Xbox compatibility, and
independent acceptance remains pending.


## Local DXBC shader bytecode and D3DCompiler

The original `xenora-dxbc` crate parses checksummed DirectX Bytecode (DXBC)
containers, reflection records, signatures and SM4/SM5 instructions. It
interprets and translates a bounded Shader Model 5.0 compute and raster
profile to native Metal Shading Language. Existing native Metal trusted-source
compute and raster primitives provide integration-test readback.

The public `d3dcompiler_47.dll` subset creates guest-owned ID3DBlob objects,
reflects admitted shaders through ID3D11ShaderReflection and
ID3D12ShaderReflection, emits deterministic disassembly, selects public blob
parts and rebuilds stripped shader containers with fresh checksums. The
separate `xenora-hlsl` crate compiles a bounded clean-room textual HLSL
subset for `vs_5_0`, `ps_5_0` and `cs_5_0`; the compile and preprocess
services support macros, synthetic-drive includes and real guest
`ID3DInclude` callbacks. Unsupported language forms and targets remain
explicit errors. See [DXBC shader bytecode and D3DCompiler](runtime/dxbc-sm5.md)
and the [bounded HLSL compiler contract](runtime/hlsl-compiler.md) for the
supported binding layouts, language profile, execution limits, evidence and
remaining research.


## Guest Direct3D 9, Shader Model 3 and DXVA2

The dependency-free `xenora-d3d9` crate parses the admitted desktop
D3D9 bytecode and lowers fixed-function vertex, lighting and texture
state into the same shader instruction representation. The CPU
reference applies quad derivatives, texture sampling, clipping,
triangle rasterization and bounded color/depth/stencil state.
The isolated Metal module generates native shaders and typed vertex
descriptors, binds raw streams and runs indexed native instancing.
Concrete CPU preflight and exact attachment/sample comparison precede
guest publication.

The typed D3D9/9Ex services expose synthetic COM adapters and
devices, checked resource pools and guest maps, shader/declaration
objects, state blocks, synchronous queries and USER32 back-buffer
presentation. A separate generation-aware DXVA2 software device
manager retains a validated device and enforces handle and lock
lifetimes. See the [D3D9 contract](runtime/d3d9-sm3.md) for the public
ABI, supported operations, explicit limits and local evidence.

## Guest Direct3D 11 device, context and DXBC execution

The typed `d3d11.dll` exports create a process-local synthetic hardware
device with an immediate context and optionally a windowed DXGI flip
swapchain. Device and child resources use the public Win64 COM vtable order
and checked, reference-counted guest identities. A separate IDXGIDevice
interface identifies the same controlling device and shares its synthetic
adapter/factory with the combined swapchain.

Buffer and bounded texture mip/array storage support validated descriptors,
views, private byte data, mapped guest transfers and checked copies and
updates. The immediate and deferred contexts retain bindings and record
conflicting read/write selections. Deferred command lists capture references
and CPU uploads, and replay the admitted commands with restore flags.
D3D11.1 constant-buffer ranges, indirect work, hidden counter copies, native mip generation and
synchronous queries are supported in the bounded profile.

DXBC shaders are checksummed and validated for the admitted SM5 profile.
Input layouts and adjacent shader signatures are checked at binding and
execution. Up to 16 selected elements populate eight vertex registers. The bound compute path admits three-dimensional dispatch and
eight constant, buffer/texture input, sampler and writable output slots.
Explicit LOD/gradient and level-zero comparison sampling run in compute. Raster includes
per-instance input gathering, native vertex-descriptor streams, eight varyings, up to four RGBA8, scalar or HDR attachments, depth/stencil,
bounded depth bias, independent vertex and pixel texture, sampler and
typed/raw/structured buffer SRV bindings, bounded pixel-stage UAV access,
explicit mip and depth comparison sampling with sampler LOD controls, and
straight-line computed-value quad derivatives. Draw and
Dispatch preflight concrete snapshots on the CPU, generate trusted MSL for
native execution, and commit only the exactly matching results. The loader supplies typed execution requests to
the host backend, preserving the independent Metal crate. D3D11 logical
swapchain buffer zero rotates through the live DXGI alias, and successful
Present unbinds the presented render target.

The [D3D11 runtime contract](runtime/d3d11-dxbc.md) lists the bounded resource,
shader, raster, lifetime and presentation profiles and the local evidence.
Unsupported methods and state combinations are refused explicitly.

## Guest OLE Automation safe arrays

`oleaut32.dll` exports the `SAFEARRAY` family as 25 typed runtime services.
Descriptors and element storage are allocated on the OLE Automation private
heap, recorded by descriptor address, and released only through the matching
destructor. A guest compiled against `<oleauto.h>` reads `cDims`, `fFeatures`,
`cbElements`, `cLocks`, `pvData` and `rgsabound[i]` directly, so the Win64
layout is part of the contract: 24 bytes of header, then eight bytes per
dimension.

Element storage is deep-owned for `VT_BSTR` and `VT_VARIANT`, so
`SafeArrayPutElement` duplicates and `SafeArrayGetElement` hands back a fresh
`BSTR` or a copied `VARIANT`. Scalars copy `cbElements` bytes. `VariantClear`
destroys an owned array, `VariantCopy` clones it and `VariantCopyInd`
dereferences `VT_BYREF | VT_ARRAY` once before copying the array by value.
Descriptors Xenora did not create are refused rather than interpreted.

See [OLE Automation safe arrays](runtime/oleaut32-safearray.md) for the
dimension-order rule, the supported element types, the 4096-descriptor, 16
dimension and 16 MiB limits, the redimension semantics and the local evidence.

## Public DXIL Shader Model 6 research profile

The standalone `xenora-dxil` crate reads checked DXBC containers with DXIL
program parts, reconstructs admitted LLVM 3.7 IR records and validates a
bounded Shader Model 6.0–6.3 execution profile. It provides a CPU SSA
reference with wave32 and groupshared synchronization, and lowers the admitted
compute, raster and texture-store profiles to the existing native Metal
interfaces. The binary64 Fma lowering performs exact integer software
arithmetic and rounds once. This standalone research component has no guest
Direct3D or Xbox-native shader execution claim. See [Public DXIL Shader Model 6](shaders/dxil-sm6.md)
for supported operations, concrete-input preflight and the evidence boundary.

## Guest property store and PROPVARIANT helpers

`propsys.dll` exports 16 typed runtime services, `combase.dll` (alias
`ole32.dll`) adds `PropVariantCopy`, and `shlwapi.dll` adds `SHStrDupW`, which
the SDK's inline `InitPropVariantFromString` calls. A guest compiled against
`<propsys.h>`, `<propidl.h>` and `<propvarutil.h>` reads and writes the 24-byte
Win64 `PROPVARIANT` directly: the `vt` word at `0x00`, scalar members at
`0x08`, and for blobs and counted vectors a `DWORD` count at `0x08` with the
pointer at `0x10`. Strings, GUIDs, blobs and vector element arrays come from
the COM task allocator; a `BSTR` comes from the OLE Automation allocator.
`PropVariantClear` now releases both, and refuses to free anything the matching
allocator does not own.

`PSCreateMemoryPropertyStore` returns a reference-counted object whose views
`IPropertyStore`, `IPropertyStoreCapabilities`, `INamedPropertyStore` and
`IPersistSerializedPropStorage` share one reference count and are reached with
`QueryInterface`. Values are copied in and out, so the guest never aliases
store memory, and the last `Release` destroys the store and every view.
`IPersistSerializedPropStorage` exports and loads a bounded `[MS-PROPSTORE]`
buffer; its exact layout is Xenora's own because the public pages call it
opaque, and damaged input returns `STG_E_INVALIDHEADER` rather than faulting.

Forms the public documentation defines but this runtime does not model (array
and by-reference `PROPVARIANT`s, interface-valued types, `VT_BLOB` to
`IStream`, the property schema and `PSGetNameFromPropertyKey`) stop the guest
instead of returning a guessed value.

See [Guest property store and PROPVARIANT helpers](runtime/propsys.md) for the
interface table, the serialized layout, the conversion and comparison policy,
the list of Xenora's own choices, the limits and the local evidence.

## Session timezone and National Language Support

The loader's `services::nls` module owns one session timezone and one
deterministic NLS catalogue; no host timezone database, regional setting or
Unicode API participates. The session starts in UTC, so every local-time
service keeps its pre-existing UTC answer until `SetTimeZoneInformation` or
`SetDynamicTimeZoneInformation` installs a zone. `GetTimeZoneInformationForYear`
validates the year and returns the catalogue's recurring rule unchanged: a
relative rule has `wYear == 0` and `wDay` as the 1..=5 occurrence, while an
absolute rule carries its concrete year. `TIME_ZONE_INFORMATION` and
`DYNAMIC_TIME_ZONE_INFORMATION` keep their exact x64 layouts, and the
SYSTEMTIME/FILETIME bridges preserve the 100-nanosecond remainder because a
bias is a whole number of minutes; a spring-forward gap is refused and an
ambiguous fall-back hour chooses standard time.

Date, time, duration, number and currency formatting is exposed through the
generated adapters in `runtime_table.rs`. A caller picture selects its own
fields; `dwFlags` must be zero in that case, while a null picture may carry
`LOCALE_NOUSEROVERRIDE` and the documented selectors. Number input is not
locale-dependent: an optional leading `-`, ASCII digits and at most one `.`;
grouping separators, spaces, currency symbols and a leading `+` are refused.
A custom `NUMBERFMTW`/`NUMBERFMTA` or `CURRENCYFMTW`/`CURRENCYFMTA` must supply
its separators, and the grouping value is a decimal sequence of group sizes
whose terminating zero stops grouping; without it the final size repeats.

The invariant culture plus `en-US`, `en-GB`, `fr-FR`, `de-DE`, `es-ES`,
`ja-JP` and `zh-CN` supply locale, calendar, geolocation and code-page
information. Comparison, search, case mapping, folding, normalization and IDN
are bounded: the comparison model has documented modifiers but no collation
elements or tailorings, the normalization tables cover the catalogue's
repertoire and Hangul, and Punycode follows RFC 3492 label by label. Enumeration
callbacks run through the cooperative callback scheduler and stop on a zero
return. See [the runtime document](runtime/nls-timezone.md) for the exact
structures, flags and limits.

## Guest DCE/RPC and NDR serialization

The dependency-free `xenora-rpc` crate provides bounded UUID/string binding
and NDR wire and type-metadata validation. The typed `rpcrt4.dll` guest
services own process-local bindings, endpoints, type and procedure
serialization handles, and context identities. Descriptor-driven local RPC calls use the existing
guest callback and SEH mechanisms with independent client/server native
layouts and neutral NDR streams. The RPC layer admits integer-register
Win64 procedures and bounded additional stack arguments. See the
[guest RPC contract](runtime/rpcrt4-ndr.md) for scope, public sources,
procedure envelope provenance, format limits and evidence.
