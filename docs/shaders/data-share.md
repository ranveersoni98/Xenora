# Local Data Share

`ds_write_b32`, `ds_write2_b32`, `ds_read_b32`, `ds_read2_b32`, `ds_add_u32`,
`ds_add_rtn_u32` and `s_barrier` implement a deliberately bounded Local Data
Share (LDS) subset for the synthetic gfx1030 compute ABI. The instruction
rules come from the public AMD "RDNA 2" Instruction Set Architecture Reference
Guide, sections 3.6.1, 4.3–4.4, 10.4.3, 12.5, 12.13 and 13.5.1. This is not evidence about the
layout or size of an Xbox or AMD hardware workgroup.

## Memory contract

Each RDNA Wave32 wave owns one synthetic 1024-byte LDS allocation, initially
zero. Addresses are byte addresses and must be dword aligned. A read or write
outside the allocation follows the guide in both CPU references: the write is
dropped and the read returns zero. The compiler is narrower than that oracle:
it accepts a DS access only when translation-time bit facts prove that every
effective byte address is aligned and below 1024. Unproven addresses are
rejected rather than clamped.

For `ds_write_b32`, `ds_read_b32` and the atomic forms, the immediate offset is
added in bytes. For `ds_write2_b32` and `ds_read2_b32`, OFFSET0 and OFFSET1 are
scaled by four bytes. Equal write2 offsets use only DATA0 and issue one write;
equal read2 offsets issue one read and return the same word in both destinations.

DS instructions and `s_barrier` require full Wave32 EXEC. GDS mode, signed or
swizzled forms, other widths and other DS operations remain unsupported.

## Waits and returns

`ds_read_b32`, `ds_read2_b32` and `ds_add_rtn_u32` return through LGKM_CNT.
The bounded contract permits at most one outstanding returning DS operation.
`s_waitcnt lgkmcnt(0)` publishes its destination values. Reading or writing a
pending destination before that wait, overlapping another returning DS
operation, or terminating with a return outstanding is rejected. Non-returning
writes and atomics are ordered in the synthetic wave model; cross-lane use in
generated code is separated by `s_barrier`.

## Metal mapping

The generated kernel reserves 4096 threadgroup words. Each 32-lane RDNA wave
uses a disjoint 256-word partition selected from
`thread_index_in_threadgroup / 32`; the allocation is initialized to zero by
the wave's first lane and separated by a threadgroup barrier before use.
The generated kernel declares `[[max_total_threads_per_threadgroup(512)]]`
to limit the Metal pipeline to the 16 backed partitions. The native backend
checks a requested width against the pipeline and device limits before
encoding a dispatch. The caller must also choose a nonzero multiple of 32 so
a synthetic RDNA wave cannot span two Metal threadgroups. The fixtures use
the default width of 64. The native boundary test on Apple M1 Max measured
an effective pipeline limit of 512, exercised all 16 partitions at that
width, and verified that a request for 513 threads fails before dispatch.
See [Metal Shading Language Specification, section 5.1.3](https://developer.apple.com/metal/Metal-Shading-Language-Specification.pdf#page=127)
and [Metal pipeline threadgroup limit](https://developer.apple.com/documentation/metal/mtlcomputepipelinestate/maxtotalthreadsperthreadgroup).

All LDS kernels use `threadgroup atomic_uint` for the allocation, including
ordinary word reads and writes, which use relaxed atomic load/store
operations. Input-dependent lane addresses are not proven disjoint by the
compiler, so plain non-atomic Metal memory operations could race. The atomic
representation avoids that Metal data race. `ds_add_u32` and `ds_add_rtn_u32`
use relaxed `atomic_fetch_add_explicit`; `s_barrier` emits a threadgroup
memory barrier and is refused inside runtime-divergent control flow. Vector compares and
carry-producing operations after DS are also refused because the lane-mask
emitter re-evaluates operands and cannot reproduce the earlier LDS snapshot. See
[Metal Shading Language Specification, sections 2.6, 6.10 and 6.16](https://developer.apple.com/metal/Metal-Shading-Language-Specification.pdf).

Deterministic fixture inputs must give ordinary writes disjoint LDS word
addresses across lanes and separate cross-lane dependencies with `s_barrier`.
The CPU references explicitly refuse overlapping ordinary writes in one DS
instruction. The compiler proves alignment and bounds, but the caller remains
responsible for the input-dependent disjointness and synchronization contract
when dispatching translated Metal. The public AMD guide describes integer LDS
atomics as unordered, so the old values assigned to contending lanes need not
match a fixed lane order. The CPU references evaluate one serial ordering;
only disjoint returning atomics and order-independent reductions are used for
exact per-lane comparisons. See [AMD RDNA 2 ISA guide, sections 2.3.1, 10.4.3 and 12.13](https://www.amd.com/content/dam/amd/en/documents/radeon-tech-docs/instruction-set-architectures/rdna2-shader-instruction-set-architecture.pdf).

The 4096-word backing is a conservative synthetic bound observed to remain
inside the 32 KiB threadgroup-memory limit validated on the Apple GPU used for
the local tests. It is not a claim that an RDNA workgroup has 4096 LDS words.

## Evidence

`tests/validation/tests/data_share.rs` independently derives per-lane expected
values for pairing writes and reads, scaled write2/read2 offsets, byte offsets,
32-way contended atomic addition, ordered atomic returns and the equal-offset
write2/read2 rules. A separate oracle test checks the guide's out-of-range
write-drop/read-zero behaviour, which the compiler intentionally rejects as
unproven. The same cases run
on the production CPU reference, the independent interpreter and, in the
ignored native test, Apple Metal with API and shader validation. The fixtures
`data-share`, `data-share-pair` and `data-share-atomic` are assembled by LLVM for gfx1030 and also
have tracked IR and MSL goldens. The updated atomic-storage implementation passed the six independent DS
cases and three assembled fixture programs on an Apple M1 Max, with Metal API
and shader validation enabled (class A local readback). CPU references and
compiler fixtures also passed locally. Independent acceptance is pending;
nothing was compared with Xbox or AMD hardware.
