# Local Data Share

`ds_write_b32`, `ds_write2_b32`, `ds_read_b32`, `ds_read2_b32`, `ds_add_u32`,
`ds_add_rtn_u32` and `s_barrier` implement a deliberately bounded Local Data
Share (LDS) subset for the synthetic gfx1030 compute ABI. The instruction
rules come from the public AMD "RDNA 2" Instruction Set Architecture Reference
Guide, sections 7.3, 12.3, 12.13 and 13.11. This is not evidence about the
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
scaled by four bytes. Equal write2 offsets perform only the first write; equal
read2 offsets return the same word in both destinations.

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
the wave's first lane and separated by a threadgroup barrier before use. A dispatch using a
DS kernel must use a threadgroup width that is a nonzero multiple of 32 and at
most 512 threads. The validation fixtures use the native backend's default
width of 64. Other widths are outside the fixture ABI, because an RDNA wave
could otherwise span two Metal threadgroups or exceed the backing allocation.

Kernels without DS atomics use plain `threadgroup uint` words. Kernels with a
DS atomic use `threadgroup atomic_uint` for the whole allocation and perform
ordinary reads and writes with explicit atomic load/store operations, so a
word is never accessed both atomically and non-atomically. `ds_add_u32` and
`ds_add_rtn_u32` lower to `atomic_fetch_add_explicit` with relaxed memory
order; ordering across lanes comes from `threadgroup_barrier(mem_flags::
mem_threadgroup)`, emitted for `s_barrier`.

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
`data-share` and `data-share-atomic` are assembled by LLVM for gfx1030 and also
have tracked IR and MSL goldens. Nothing was compared with Xbox or AMD
hardware.
