# Compiled SIMD guests and CPU capability discovery

The Xenora guest is a synthetic x86-64 processor executed by an interpreter or
an ARM64 dynamic binary translator (DBT). A guest feature bit is a commitment
to its complete architectural contract. Individual implemented instructions
may be exercised by original test programs independently of feature discovery.

## Compiler-emitted witnesses

The three freestanding PE32+ programs in
[`fixtures/pe/cpu-extensions`](../../fixtures/pe/cpu-extensions) use native
ARM64 LLVM Clang and LLD with the `x86_64-pc-windows-msvc` **guest** target.
The AVX2 program is C++17, with an `extern "C"` entry and no exceptions or
RTTI. The SSE2 and AVX programs are C17. They have no imports or CRT. The
entry receives two guest pointers through the Win64 RCX and RDX argument
registers and returns zero after writing its results.

| Fixture | Compiler-emitted instructions witnessed |
| --- | --- |
| `sse.exe` (`-msse2`) | Unaligned MOVDQU, packed PADDD with wrapping, signed PCMPGTD, PSHUFD and MOVMSKPS |
| `avx.exe` (`-mavx`) | VMOVUPS and VMASKMOVPS loads/stores at 128 and 256 bits, VPERM2F128 across 128-bit halves, VZEROUPPER |
| `avx2.exe` (`-mavx2`) | VMOVDQU and VPMASKMOVD loads/stores at 128 and 256 bits, VPERMD across all eight dwords, VZEROUPPER |

The Rust test constructs a scalar result from the original input lane values,
mask sign bits and immediate or variable permutation indices. It does not call
Xenora's vector semantics to compute expected data. Eight datasets cover
wraparound and signed boundaries, a mixed mask with noncanonical positive and
negative mask words, an all-zero mask, an all-one mask and out-of-range index
bits. The input page is read-only. Both buffers start four bytes into their
page, exercising unaligned accesses. Full-page comparison verifies inactive
stores and the surrounding sentinel bytes. The interpreter, cold DBT, warm
DBT and DBT with block linking disabled each execute every dataset. An exact
architectural-state comparison includes Win64 nonvolatile XMM registers.

The separate `cpu_simd_state` test alternates the interpreter and DBT at each
instruction boundary, and runs the same mixed program in complete native
blocks twice. It checks all sixteen low and upper vector halves, legacy SSE
writes that preserve YMM high bits, VEX.128 writes that clear them, VEX.256
writes and MXCSR load/store. Its guest scheduler witness uses `CreateThread`
to overlap two distinct SIMD environments, then checks their separate XMM,
YMM and MXCSR outputs at instruction quanta 1, 7 and 64.

## Current refusals and feature coordination

The refusal tests cross-assemble legal instruction encodings using LLVM and
check unchanged CPU and save-area state on both engines. These results
establish coverage gaps; they do not establish successful instruction
semantics. A witness must be replaced with a semantic test when promoted.

| Family | Locally reproduced gaps at `b113b5bac` |
| --- | --- |
| Extended state | FXSAVE/FXSAVE64, FXRSTOR/FXRSTOR64, XSAVE/XSAVE64, XRSTOR/XRSTOR64, XGETBV |
| x87 | FLD1, FNSTCW, FLDCW, FNCLEX, FWAIT, FLD/FSTP/FILD/FISTP, FADD/FSUB/FMUL/FDIV |
| MMX and mixed SSE/MMX | EMMS, MOVQ, PADDB, CVTPI2PS, CVTPS2PI, CVTTPD2PI, PSHUFB |
| AVX reciprocal and reciprocal-square-root | VRCPPS and VRSQRTPS at both vector widths, VRCPSS and VRSQRTSS |

This is a targeted inventory of 35 refused encodings, with exact bytes in
`cpu_extensions.rs`. An independent comparison against the Intel SDM Vol. 1
AVX/AVX2 instruction tables identifies four wholly absent AVX mnemonics (six
canonical VEX width/form rows), and 20 absent AVX2 VEX.256 registry rows at
`7dcd9317`.

| AVX2 missing group | VEX.256 forms |
| --- | --- |
| Integer logic | VPAND, VPANDN, VPOR, VPXOR |
| Packed alignment and blends | VPALIGNR, VPBLENDW, VMPSADBW |
| Widening | VPMOVSXBW/BD/BQ/WD/WQ/DQ and VPMOVZXBW/BD/BQ/WD/WQ/DQ |
| Non-temporal load | VMOVNTDQA ymm, m256 |

The existing [issue #1602](https://github.com/ranveersoni98/Xenora/issues/1602)
and [PR #1964](https://github.com/ranveersoni98/Xenora/pull/1964) covered the
first 19 rows and merged at `9f91c6501`. VMOVNTDQA ymm, m256 remains refused.
The former [PR #2069](https://github.com/ranveersoni98/Xenora/pull/2069)
proposed the four VEX reciprocal mnemonics in its registry at `f50b6d6d`.
Independent probe compilation on that exact head failed before instruction
execution. The generated `Op` lacked the `Rdtscp` variant referenced by
`crates/loader/src/x86_exec.rs` at lines 1050 and 1060. That PR closed
without merging. On `098efeb4` the reciprocal rows are present through
subsequent upstream changes, and [PR #2471](https://github.com/ranveersoni98/Xenora/pull/2471)
added a positive dual-engine witness for six register forms and negative
checks for reserved VEX.vvvv encodings. Those tests passed locally on that
base. A replay of the four original independent probes from the former
#2069 review on untouched `098efeb4` also passed all four, with no failures
or ignored tests. The probes cover packed and scalar special values, exact
memory widths, the specified relative approximation bound on normal
inputs, ignored W/L as applicable, scalar merge and upper-half clearing,
and MXCSR and flag preservation. The combined command also ran the
separate VEX address-size baseline target, which had six expected failures;
only the reciprocal target passed. Full-family independent acceptance
remains pending.
The other AVX and AVX2 instruction families are represented in the registry,
but operand/prefix coverage and correct execution require separate verification.
Reserved encodings are not evidence that legal instructions are missing.

### Independent review of PR #1964

Five original known-answer probes tested the exact proposed head `076658431`
on Apple M1 Max. The instruction bytes were cross-assembled with native LLVM,
and both engines were run before comparing results with independently derived
Intel SDM expectations. All five tests failed, zero passed or ignored. The
candidate branch and its production files were not modified.

| Probe | Expected | Observed in both engines |
| --- | --- | --- |
| VPMOVZXBW ymm2, [rsi] (`c4 e2 7d 30 16`) | Widen all 16 memory bytes 0x78..0x87 into 16 words | Only the first 8 widened, upper half zero |
| VPMOVSXBW ymm2, [rsi] (`c4 e2 7d 20 16`) | Sign-extend all 16 bytes, including negative 0x80..0x87 | Only the first 8 widened, upper half zero |
| VPALIGNR ymm2, ymm0, [rsi], 0 (`c4 e3 7d 0f 16 00`) | Copy all 32 source bytes 1..32 | Bytes 1..16 followed by 16 zeros |
| VPBLENDW ymm2, ymm0, [rsi], 255 (`c4 e3 7d 0e 16 ff`) | Select all 32 memory bytes | Bytes 1..16 followed by 16 zeros |
| VMPSADBW ymm2, ymm0, ymm1, 0x38 (`c4 e3 7d 42 d1 38`) | Upper words [18, 14, 10, 6, 4, 4, 6, 10] | [6, 10, 14, 18, 22, 26, 30, 34] |

For the VMPSADBW case, source1 upper bytes were 0..15, source2 upper bytes
were zero except its final four bytes of value 10, and both lower halves
were zero. The instruction's upper lane uses immediate bits 5:3. The
observed result instead repeats the lower control bits. Static inspection
also finds unchanged fixed memory widths for the remaining VPMOVSX/ZX
forms and for VMPSADBW. The correct 256-bit widening memory sources are
128 bits for BW/WD/DQ, 64 for BD/WQ, and 32 for BQ. These additional widths
were not each exercised in the five-probe review. The owner subsequently
corrected the registry source widths and separate VMPSADBW immediate control
in `f7022b99f` and merged #1964. Repeating the exact five original probes on
`9f91c6501` passed all five on both engines, with zero failures or ignored
tests. This independently confirms those specific corrections.

### Additional operand and fault gaps

Seven independent known-answer probes ran against untouched archives of
`7dcd9317` and, after #1964 merged, `9f91c6501`. On each base, all seven
failed, zero passed or ignored, with both engines agreeing on the incorrect
behavior. These are observed baseline defects,
separate from the passing regression suite and the PR #1964 review.

| Probe | Expected | Observed in both engines |
| --- | --- | --- |
| VMOVNTDQA ymm2,[rsi] (`c4 e2 7d 2a 16`), aligned 32 bytes at RSI | Read 32 bytes | IllegalInstruction |
| VINSERTI128 ymm2,ymm0,[rsi],0 (`c4 e3 7d 38 16 00`), only 16 bytes mapped | Insert the 16-byte source, preserve upper source1 | UnmappedAddress at RSI + 16 |
| VMOVUPS ymm2,[esi] (`67 c5 fc 10 16`), nonzero RSI high bits | Use zero-extended 32-bit effective address | IllegalInstruction |
| FS VMASKMOVDQU (`64 c5 f9 f7 c1`), all mask signs set, FS=0x3000, RDI=0x2000 | Write 16 bytes at 0x5000 | Fault at 0x2000 |
| FS VPGATHERDD (`64 c4 e2 69 90 04 8e`), one enabled lane, FS=0x3000, RSI=0x2000 | Read mapped dword at 0x5000 | Fault at 0x2000 |
| VPGATHERDD with destination/mask, destination/index and mask/index aliases | IllegalInstruction for each reserved encoding | All three retired |
| VPGATHERDD partial fault (`c4 e2 69 90 04 8e`) | First lane loaded, mask normalized to [0, ffffffff, 0, ffffffff] | First lane loaded, mask [0, ffffffff, 1, 80000000] |

The ordinary VEX address-size correction (#2509) was checked against an
untouched `098efeb4` archive using nine original tests. Three reserved or
unimplemented-form controls passed and all six positive cases failed at
decode. The corrected decoder carries the 67H prefix through the existing
32-bit address arithmetic, including SIB, EIP-relative displacement, wrap
into the low address space, and subsequent FS/GS base addition. The exact
VMOVUPS witness in the table above now executes. Separate cases cover
128/256-bit loads and stores, scalar BMI RORX, and forbidden prefix
combinations. The decoder still refuses address-size overrides on VSIB
gather and implicit VMASKMOVDQU memory operands, whose specialized address
calculations require follow-up. Nonmemory use of 67H is reserved by Intel
SDM Vol. 2A §2.1.1 and remains unsupported. The old blanket VMOVSS refusal
witness was changed to independently check the 32-bit memory value in the
low address space and upper vector clearing. The final native ARM64 focused
run passed 154 tests across ten integration suites, including all nine
new tests and the existing CPU, AVX/AVX2, prefix and integer regressions,
with zero failures or ignored tests. No feature bit has changed.

The partial-fault case uses indices [0, 1, 0, 2], mask lanes
[80000001, ffffffff, 1, 80000000], and only the first dword mapped. Intel's
gather operation requires distinct destination, mask and VSIB index registers
and normalizes mask lanes before collecting data. The observed failures also
show that decoding or executing a 256-bit form does not by itself establish
correct full-width memory operands, address-size handling or restart state.
The ordinary tests remain intact. Packed VRCPPS and VRSQRTPS have reserved
VEX.vvvv and m128/m256 register or memory sources. Scalar VRCPSS and
VRSQRTSS use the VEX.vvvv register as the upper 96-bit merge source and a
register or m32 low source, clear YMM high bits, and ignore VEX.L/W. The
Intel approximation contract ignores MXCSR rounding and does not raise SIMD
floating-point exceptions. Integration ownership is being coordinated
in #2377. The review code and run logs are retained locally under ignored
`artifacts/cpu-extensions/review/`.

The already-admitted legacy MASKMOVDQU address-size form was tested
separately in #2543. On untouched `098efeb4`, all three new tests failed
because the shared operation used full RDI even with the 67H prefix.
The corrected shared operation selects zero-extended EDI under 67H and
preserves default RDI. Independent expected bytes exercise distinct high
and low pages with EDI bit 31 set, mixed mask signs, an unaligned
noncrossing destination and exact selected-byte memory faults. The final
native ARM64 run passed 61 tests (three new tests plus the existing
address-size, legacy SIMD and AVX suites), without failures or ignored
tests. Masked-off data accesses remain suppressed under Xenora's synthetic
memory policy; Intel documents implementation-dependent addressing/page
faults even on an all-zero mask. FS/GS implicit segment metadata and VEX
67H admission still require the shared decoder follow-up. The behavior of
an implicit operand crossing 4 GiB is not independently established.

The CPUID instruction is executed in both engines. The test compares
Microsoft `IsProcessorFeaturePresent` answers with the returned leaf 1 and 7
feature bits, checks OSXSAVE and AVX dependencies, and attempts XGETBV on both
engines. If OSXSAVE is advertised, the test requires an enabled XCR0 that is
consistent with CPUID leaf `0xD`; AVX/AVX2 runtime availability also requires
XCR0 bits 1 and 2. Today XSAVE, OSXSAVE, AVX, AVX2, x87 and MMX remain
unadvertised, and SSE/SSE2 remain unadvertised despite implemented subsets.
No feature bit is promoted by these tests. Invalid gather encodings in the
existing capability test cannot stand in for missing valid AVX2 forms. The
verified legal-form and restart gaps above provide concrete reasons to
withhold AVX/AVX2. The system-information adapter
currently returns fixed answers for three reported features. Future promotion
must derive those answers from the guest's actual capability policy.

## AVX2 operand-width correction (#2500)

On `098efeb4`, six original regression tests were run before changing the
registry. Two passed and four failed. The first valid 256-bit VMOVNTDQA
was refused, and VINSERTI128 with a mapped 16-byte source faulted at the
first byte beyond it. The VEX.W=1 encoding of VMOVNTDQA.256 was also refused.
The correction declares VMOVNTDQA at both vector widths and VINSERTI128
with an invariant 16-byte source. The generated table changes two rows.

On the corrected candidate, all six original tests passed on the interpreter
and ARM64 DBT. They verify 16- and 32-byte VMOVNTDQA loads, corresponding
alignment and exact first-fault addresses, reserved register and VEX.vvvv
encodings, both VEX.W values, and both VINSERTI128 lanes with an exact
16-byte memory or XMM source. Whole architectural state and memory are
compared against independent Intel SDM-derived expected bytes. The existing
CPU feature, compiled SIMD, AVX/AVX2 and AVX-form regression run reported
51 passed, two failed and zero ignored. Both failures are old tests that
explicitly expect the previously missing legal VMOVNTDQA.256 form to be
rejected. Updating those two expectations is coordinated with the owner
of #2477. The candidate remains incomplete until that test transition and
workspace gates are resolved. No feature bit has been promoted.

## Isolated extended-state model

The `xenora_loader::cpu::xstate::ExtendedState` model is an independently
exercisable serialization prerequisite for the guest instructions. Its state
includes eight physical 80-bit x87 register payloads, control/status/tag words,
last instruction and data pointers, segment selectors, the last opcode,
sixteen XMM and YMM upper halves, and MXCSR. It has raw MMX register inspection,
MMX instruction-state entry, destination writes and EMMS/FNINIT operations.
MMX aliases the physical x87 register file. Its destination writes set the
upper sixteen payload bits to ones. FNINIT resets the x87 environment while
preserving the 80-bit payloads. EMMS marks the register file empty and clears
TOP under the documented AMD policy and Intel Vol. 3A table 14-2. Other Intel
instruction descriptions differ or omit the TOP effect.

The model's `fxsave` and `fxrstor` methods operate on a 16-byte-aligned,
512-byte legacy image. They preserve YMM upper halves and the final 48
software-owned bytes are untouched on save. The abridged save tag word is in
physical register order while the x87 payload slots are in TOP-relative
logical order. Restore reconstructs valid, zero, special and empty tags from
those bits and the stored 80-bit values. The 32-bit pointer format retains
selectors under a non-deprecated synthetic selector policy. The 64-bit
pointer-format restore loads full pointers and clears selectors. The model
rejects MXCSR bits outside the existing virtual CPU writable mask `0xffff`.

Standard `xsave` and `xrstor` methods use a 64-byte-aligned 832-byte area.
The requested mask is intersected with the provided XCR0, whose permitted
values are 1, 3 and 7. Component 0 holds x87, component 1 XMM, and component 2
YMM upper halves beginning at byte 576. MXCSR is saved or restored when either
component 1 or 2 is selected. The model uses the conservative always-in-use
XINUSE policy that Intel SDM sections 13.6 and 13.8.3 allow. Standard XSAVE
sets each selected XSTATE_BV bit while preserving all unrequested bits and
other header bytes. XRSTOR initializes selected components when their saved
XSTATE_BV bit is clear. It validates the standard header and selected MXCSR
before changing state. Invalid alignment, XCR0, header and MXCSR input leave
the model and buffers unchanged.

The original codec was separate from `CpuState`. It has no guest-memory
permission or partial-write model, no x87 arithmetic or exception delivery,
no compacted save area, and no instruction decoding. The subsequent checked
memory and live-state integration is described below. CPUID/XCR0 advertising
remains unchanged pending independent feature acceptance.

Eight model tests use independent saved-image bytes and architectural fields,
including nonzero TOP, MMX aliasing, both pointer formats, invalid restores,
selected and unselected component masks, initialization effects and conservative
XINUSE immediately after restore. An independent primary-source code review
identified the XINUSE case. The implementation was corrected to the permitted
conservative policy, and the regression test covers all masks under the three
allowed XCR0 values.

## Checked guest-memory transfers for extended state

The `ExtendedState` guest-memory adapters use the normal checked
`GuestMemory` boundary. `fxsave_guest` validates alignment and the full
modeled canonical span, then writes bytes 0–415 in one checked operation
without requiring read permission. Reserved bytes 416–463 and the
software-owned tail 464–511 remain untouched under the existing synthetic
codec policy. `fxrstor_guest` reads bytes 0–415 into a local image and
restores the codec only after successful access and invalid-MXCSR checks.
The YMM upper halves are preserved by both legacy operations.

`xrstor_guest` first validates the 64-byte-aligned base, XCR0 and the
standard header (bytes 512–535). It then reads only selected, present x87,
XMM and YMM payloads, plus MXCSR whenever SSE or AVX is selected. An absent
selected component initializes without reading its payload, and an
unselected component is left unchanged. Intel SDM Vol. 1 §13.13 permits
implementations to access additional bytes of selected components even
when initializing them; the model adopts the documented minimal-access
policy. It never reads a skipped component merely to reconstruct a whole
image. Invalid header, MXCSR, alignment, canonical address, overflow or
memory access leaves the state unchanged. The checked memory boundary
retains normal guest access errors. Hardware fault precedence and exact
access granularity outside the modeled fields are unresolved.

On Apple M1 Max at base `098efeb4`, twelve independent integration tests
exercise write-only legacy save, read-only restore, mapped and unmapped
unused tails, split-region success and late access errors, header validation
even for a zero mask, selected/unselected/initial components and mandatory
MXCSR, canonical-span crossing and address overflow. Together with the
existing eight image-codec and fourteen x87-stack tests, the final native
run passed 34 tests, with zero failures or ignored tests. A separately
filtered software demand-backed memory unit test also passed, checking
legacy data and a preserved software tail across two pages. Two independent
public-source reviews found no concrete issue in the implemented adapters.
This test does not execute Metal or any x86 guest instruction.

XSAVE guest saving remains pending because disjoint selected writes need a
checked scatter operation with sparse allocation preflight to preserve the
synthetic transactional policy. The byte-area XSAVE codec is already tested;
no capability bit is promoted by the adapters.

## Live FXSAVE and FXRSTOR instruction execution

`CpuState` now owns all eight physical 80-bit x87 payloads and the five
instruction/data pointer, selector and opcode fields. Existing XMM, YMM
upper-half and MXCSR storage remains authoritative for interpreter and DBT;
the checked state codec operates on a temporary snapshot. Both engines use
that snapshot for FXSAVE/FXRSTOR, and a restore commits the extended state
only after checked memory access and validation. FNINIT resets the x87
control/status/tag words, pointers, opcode and selectors while preserving
all physical payloads and SIMD state. Native DBT offsets for the original
register fields remain unchanged, and the existing helper path is counted
as a shared semantic instruction.

The new memory-only `0F AE /0` and `/1` forms preserve effective legacy
REX.W. Without it the save area contains the 32-bit pointer layout; with
it the area uses 64-bit pointers. Both layouts transfer all sixteen XMM
registers and leave YMM upper halves unchanged. Legal address-size and
FS/GS/REX address extensions use the existing memory operand rules. Register
encodings and LOCK or mandatory 66/F2/F3 prefixes are refused under the
Intel no-mandatory-prefix policy. Save and restore are no-wait instructions;
a pending x87 exception does not by itself prevent these transfers.

The checked access contract described above is retained. The Intel-style
synthetic codec saves the pointer fields even in cases where the AMD Vol. 5
instruction description allows a narrower pointer update policy. Actual x86
hardware behavior is unmeasured. Intel hardware also raises #UD if FXSR is
clear; Xenora deliberately allows direct testing of its implemented FXSAVE
forms while the conservative CPUID bit is withheld, consistent with its
existing SIMD subset and its independent-acceptance policy. No feature bit
is promoted. XSAVE/XRSTOR/XGETBV, remaining x87 guest opcodes, pending #MF
delivery and the guest Windows CONTEXT serialization of x87 data are separate
work. Internal CPU snapshots and cooperative thread contexts carry the new
fields through the existing whole-CpuState copies.

On 2026-12-02, native ARM64 tests at base `80e128c14` executed all four
LLVM-assembled FXSAVE/FXRSTOR forms using both guest engines. The eight new
`cpu_fxstate_execution` tests checked independently constructed 512-byte
images, the nonzero TOP and physical tag/payload mapping, all sixteen XMM
lanes, no-wait and FNINIT behavior, legal prefix/addressing, reserved MXCSR
and checked memory faults, native/shared cached execution, and two distinct
CPU contexts alternating at every instruction boundary. All eight passed.
Nine focused loader targets, including the existing capability, SIMD state,
extended state, x87 and integer-form suites, reported 95 passed, zero failed
and zero ignored. The generated registry check and native LLVM fixture
freshness check passed, including the four new rows in `fxstate.txt`.
The native loader unit suite passed 841 tests with zero failures and seven
ignored, and strict loader Clippy passed. Strict workspace Clippy found two
`needless_range_loop` diagnostics at lines 33 and 47 of the unchanged
`tests/acceptance/tests/v9_mubuf_fixtures.rs`. Both diagnostics were reproduced
in an untouched archive of `80e128c14` using the specific acceptance target.
The upstream diagnostics were reported on PR #2513. No complete workspace
pass is claimed for this candidate.
Two independent primary-source reviews checked the semantics and independent
literal expected bytes. This is class A local synthetic CPU evidence, not
native x86 hardware or independent feature admission.

## Isolated x87 stack and exact conversions

The `cpu::x87_stack` model extends the same `ExtendedState`. It handles
FLD of binary32 and binary64 bit patterns, exact signed FILD input, raw
80-bit FSTP and FNCLEX using integer operations. Widening preserves signed
zero, finite payload precision, infinities and quiet NaN payloads. A
narrower denormal is normalized into an exact 80-bit value and raises the
sticky denormal flag. An input signaling NaN raises invalid, and when masked
is quieted with its sign and payload retained. FILD is exact through the
signed 64-bit endpoints independently of x87 precision-control settings.

Stack push and pop update TOP and the physical tag word. A push examines
the next physical slot, including noncontiguous occupied tags. A stack fault
takes priority over input FP exceptions, raises invalid and the sticky
stack-fault flag, and sets C1 for overflow or clears it for underflow.
Masked stack faults transfer the documented indefinite payload. Unmasked
stack faults and signaling-NaN loads preserve the register file and TOP.
Intel's FLD instruction description explicitly completes the push for
an unmasked denormal source. The model returns `UnmaskedException` for
both situations but the caller must distinguish the completed push and
defer guest exception delivery to the next waiting instruction. Existing
pending exception flags and control masks stop waiting operations. FNCLEX
clears exception flags, stack fault, summary and busy while preserving TOP,
control and payloads. Undefined condition-code bits are retained as a
synthetic policy.

FSTP of an 80-bit destination copies the stored payload under the Intel
instruction-specific contract, which excludes the invalid exception for a
signaling NaN or unsupported encoding when storing extended precision.
Equivalent AMD hardware behavior for raw noncanonical restored operands
is unresolved. Narrowing stores and arithmetic are modeled separately below.
Guest FWAIT, instruction and data pointer updates, memory access ordering and
actual guest exception delivery remain separate work. The 14 model tests cover
literal expected 80-bit encodings, stack and tag wraparound, exception priority, masked and unmasked
behavior, pending flags, FNCLEX and an Intel-policy raw restored signaling
NaN. Two independent source reviews checked the candidate before execution.

### Internal x87 register transfers

The stack model also supports FLD ST(i), FST/FSTP ST(i), FXCH, FFREE,
FDECSTP/FINCSTP, FCHS and FABS. The public logical register type accepts
only indices zero through seven. Register loads and stores preserve raw
80-bit payloads and full tags; FLD captures the original source before TOP
changes and FSTP addresses the destination before the original top is
marked empty. The transfer policy follows the Intel extended-register
instruction descriptions. AMD's FST instruction exception table does not
explicitly exclude unsupported and signaling-NaN operands in the same way,
so equivalence for those restored raw encodings remains unmeasured.

All modeled operations first check the previous pending exception. Stack
underflow raises IE and SF and clears C1; overflow raises IE and SF and
sets C1. An empty FLD source takes priority over an occupied push slot
according to Intel's general exception order and AMD table 6-19. Masked
underflow copies or pushes the indefinite value; masked FXCH instead
replaces each empty operand with indefinite before exchanging the pair,
including aliased ST(0). Unmasked faults leave stack payloads, tags and
TOP unchanged while recording the exception. FFREE marks only its logical
tag empty, TOP rotation changes only TOP and C1, and FCHS/FABS operate on
the raw sign bit. Undefined flags are preserved by the synthetic policy.

These are data and status semantics only. The eventual guest dispatcher
owns instruction pointers, actual pending exception delivery and retirement.

On 2026-12-02, native ARM64 tests at `b8a0280e` passed 65 focused cases
with zero failures or ignored cases. Twelve new independent tests covered
raw register and tag transfers, wrapped TOP, aliases, all empty exchange
combinations, masked and unmasked stack faults, pending exceptions,
rotations and sign changes. Workspace format and strict loader Clippy
passed. Two independent public-source reviews checked the scope and raw
transfer policy. The evidence is class A for the local model only.

Public sources (class B): [Intel SDM Vol. 2A individual instructions](https://cdrdv2-public.intel.com/812383/253666-sdm-vol-2a.pdf),
[Intel Vol. 1 table 8-10 and exception order](https://cdrdv2-public.intel.com/835781/325462-sdm-vol-1-2abcd-3abcd-4.pdf#page=231),
[AMD APM Vol. 1 tables 6-19 and 6-21](https://docs.amd.com/api/khub/documents/sfvvekC9mDflu6vd3R0NXA/content#page=371)
and [AMD APM Vol. 5](https://www.amd.com/content/dam/amd/en/documents/processor-tech-docs/programmer-references/26569.pdf).

### Checked x87 stack and control transfers

The `cpu::x87_stack` guest-memory adapters connect the existing FLD binary32/64,
FILD signed 16/32/64 and FSTP extended-payload operations to the checked
`GuestMemory` boundary. The complete encoded operand is read before the
load operation. A newly unmasked floating-point exception returns a
deferred outcome, retaining the model's sticky status and any completed
push. In particular, unmasked denormal FLD still pushes its exact value.
A previous pending exception stops a waiting operation before the local
memory access. FSTP stages the state, writes exactly ten bytes and commits
the pop only after a successful checked store. A synthetic internally
suppressed store commits only the model's exception state and accesses no
destination bytes. The guest-memory layer retains ordinary write-fault
metadata and reports the first inaccessible byte.

FLDCW reads exactly two bytes and preserves the raw control word under the
existing state-image policy. Newly unmasked sticky flags set exception
summary (ES) and busy (B) immediately, while actual exception delivery is
deferred to the next waiting boundary. FNSTCW and FNSTSW write exactly two
bytes without checking an earlier pending exception; FWAIT checks only
pending state, and existing FNCLEX clears it. No instruction or data
pointer is changed here. Intel SDM Vol. 3A §6.9 leaves relative priority
within execution faults implementation-dependent, and Vol. 3B §25.18.11
describes differing historical split-store effects. The adapter's pending
check, memory-access order, suppressed-store access and fault atomicity
are documented Xenora policies, not physical-hardware claims.

At base `098efeb4`, twelve new original integration tests cover exact
operand widths, signed values, write-only and split permissions, raw
signaling-NaN FSTP, stack overflow/underflow priority, pending and deferred
exceptions, FLDCW unmasking and no-wait status, canonical and overflow
addresses and unchanged state on memory fault. Two independent public
source reviews identified the FLDCW ES/B effect, which was corrected and
checked by FNSTSW before FWAIT. The final native Apple M1 Max focused run
passed 34 integration tests (including the existing xstate and stack tests)
with zero failures or ignored tests. A filtered unit test also passed,
verifying unmapped-write direction metadata on a failed FSTP. Scoped Clippy
completed without findings in the new paths; existing loader warnings remain.
These are adapters for the isolated `ExtendedState` and do not execute
guest opcodes. Broader x87 arithmetic, narrowing stores and actual deferred
exception delivery remain pending coordinated dispatch. No feature bit has
been promoted.

A separate native integration archive combined this adapter with the
#2503 numeric/capability model, #2528 ordinary VEX address-size correction
and #2534 extended-state memory adapter on the exact upstream #2475
gate-fix head `39ededc4`. That local composition passed workspace formatting,
strict Clippy and all 3,982 native workspace tests with zero failures
and 147 ignored cases. The composition excluded the #2516 AVX-width
candidate, whose two obsolete negative expectations remain under
coordination, and the later MASKMOVDQU/MMX candidates. The gate-fix PR
remains unmerged, so this result does not establish the direct current-main
status of any of the component PRs or independent feature acceptance.


## Isolated x87 arithmetic and narrowing stores

The integer-only `cpu::x87_arithmetic` module implements four binary
operations on raw 80-bit extended floating-point values: addition,
subtraction, multiplication and division. It retains the extended exponent
range for all three valid precision-control choices (24, 53 and 64 bits)
and rounds in the four directions selected by the x87 control word. It
reports newly raised exception bits and whether the magnitude rounded up.
An unmasked pre-computation exception suppresses the result; an unmasked
range exception can deliver a scaled register result with a pending
exception, and a precision exception can deliver the rounded result.
Reserved precision control and opposite-sign NaNs with equal payloads
are rejected explicitly. The model follows the AMD interpretation of
arithmetic pseudo-denormal operands as exponent-one values with the denormal
exception. It uses exact integer products and quotient remainder bits.

The same integer-only arithmetic model now computes FSQRT and FRNDINT.
FSQRT keeps the extended exponent range and obeys the three valid precision
controls and all four rounding modes. The normalized square-root radicand
fits in 128 bits; an extra guard bit and a sticky remainder distinguish exact
roots, halfway values at reduced precision and inexact rounding without host
floating-point arithmetic. FRNDINT rounds to an integral binary80 value with
rounding control alone, including when PC contains the reserved encoding.
It preserves signed zero and existing integral values throughout the extended
range. Operand invalid exceptions take precedence over denormal input, and
unmasked invalid or denormal exceptions suppress the result. Precision
exceptions deliver the rounded register result even when unmasked. C1 is
represented by the magnitude increment from truncation. Guest dispatch owns
stack updates and deferred exception delivery.

On 2026-12-02, native ARM64 tests at base `32a086c0a` passed 57 focused
cases across the unary, binary, conversion, stack and state-image suites
with zero failures or ignored cases. Seven independent unary tests checked
exact extreme roots, all PC/RC combinations, reduced-precision ties and
adjacent inputs, exponent carry, signed zero and special operands, exception
priority and delivery, and signed FRNDINT ties. Workspace format and strict
loader Clippy passed. Independent Intel and AMD specification review verified
the rounding and exception contracts. This is class A local model evidence;
actual guest opcode execution and x86 hardware behavior remain unverified.

The separate `cpu::x87_conversion` module computes binary32 and binary64
store bits and signed 16/32/64-bit integer store bits, including truncating
FISTTP. The destination precision controls floating-point rounding,
independently of x87 register precision control. Unmasked invalid, overflow
and underflow can suppress the memory result, while an unmasked precision
exception can deliver it. The conversion tests cover target-format range
boundaries after rounding with an unbounded exponent, ties, signed zero,
NaNs, indefinite integer responses and true extended denormal inputs.
Raw pseudo-denormal payload stores are explicitly unsupported by this model
pending vendor-specific evidence. Both API results describe newly raised
exceptions; the guest stack, memory access and deferred delivery remain
responsibilities of future instruction integration. No host floating-point
mode is used. The arithmetic and conversion candidates were checked against
Intel SDM volumes 1 and 2 and AMD's x87 exception tables by independent reviewers.

### Packed x87 decimal conversions

The conversion model also supports FBLD and FBSTP packed decimal values.
The first nine memory bytes contain eighteen decimal digits, least
significant nibble first. The tenth byte carries the sign in bit seven;
FBLD ignores the remaining bits, and a normal FBSTP result clears them.
FBLD preserves negative zero and exactly converts all valid magnitudes
through 999999999999999999. Packed inputs with any nondecimal nibble have
an architecturally undefined result; the bounded model returns
`UnsupportedCase` without inventing an architectural exception.

FBSTP uses RC only, rounding once to an integral magnitude and checking
its eighteen-digit range after rounding. Out-of-range or nonfinite
operands raise invalid, yielding the documented packed indefinite value
`00 00 00 00 00 00 00 C0 FF FF` when masked and suppressing the result
when unmasked. Invalid takes priority over precision. An inexact valid
store delivers the rounded signed result and precision status even when
PE is unmasked; C1 records a magnitude increment. Signed zero is retained
when a negative fraction rounds to zero. The instruction-specific exception
list contains no denormal exception. For raw pseudo-denormal values the
model applies AMD's effective exponent-one interpretation with that no-DE
list; actual restored-payload hardware behavior is unmeasured. The earlier
binary floating-point and integer store policies are unchanged.

The returned ten-byte value is a conversion result. Guest stack overflow,
underflow, actual memory access, pop, instruction pointers and deferred
exception delivery belong to the future opcode integration.

On 2026-12-02, native ARM64 tests at `320dd2ed1` passed 57 focused cases
with zero failures or ignored cases. Seven independent new tests covered
all digits at every nibble position, all reserved sign-byte patterns,
signed zeros, malformed input, all PC/RC combinations, precise decimal
range boundaries, special operands and exception masks. Workspace format
and strict loader Clippy passed. Two independent primary-source reviews
checked the conversion contract. The evidence is class A for the local
model; no actual guest opcode or hardware result is claimed.

Public sources (class B): [Intel SDM Vol. 1 §4.7, fig. 4-9 and table 4-4](https://cdrdv2-public.intel.com/843827/253665-sdm-vol-1-dec-24.pdf#page=96),
[Intel Vol. 2A FBLD/FBSTP descriptions](https://cdrdv2-public.intel.com/812383/253666-sdm-vol-2a.pdf#page=475),
[AMD APM Vol. 1 §6.3.2.3](https://docs.amd.com/api/khub/documents/sfvvekC9mDflu6vd3R0NXA/content#page=338)
and [AMD APM Vol. 5](https://www.amd.com/content/dam/amd/en/documents/processor-tech-docs/programmer-references/26569.pdf).

## Guest capability policy

The fixed guest `cpu::cpuid` function now delegates to
`cpu::capabilities::GuestCapabilities::baseline`. It returns the same
synthetic vendor identity, existing baseline feature values and unmodeled
leaves as before. The module validates explicit hypothetical accepted
feature profiles, including dependencies for the x87/SSE/AVX instruction
families, the supported and enabled extended state masks and the size and
component layout enumerated by CPUID leaf 0xD. The modeled XGETBV fails
when OSXSAVE is clear and refuses a nonzero index when OSXSAVE is available.
Its Windows processor-feature function derives availability from the same
bits and XCR0, including Microsoft feature 60 (BMI2), and requires OSXSAVE
and enabled SSE/YMM state for usable AVX and AVX2.

The production system-information service still has its older fixed feature
answers and does not report BMI2. Connecting that service and guest XGETBV
requires coordinated changes to the remaining runtime and decoder paths.
Only the baseline is used by guest CPUID, and no feature bit has changed.
The hypothetical profiles test the policy contract and do not establish
execution support or independent feature acceptance.

## Isolated x87 comparison semantics

The `x86_float::x87_compare` model compares two nonempty binary80 payloads
using their sign, exponent and full 64-bit significand. Both signs of zero
compare equal. Normals, denormals and infinities use exact numerical order,
independent of the x87 precision and rounding controls. A raw pseudo-denormal
has effective biased exponent 1 and raises the denormal operand exception;
unsupported encodings raise invalid operation. Ordered FCOM/FCOMI/FTST and
quiet FUCOM/FUCOMI semantics distinguish quiet NaNs, signaling NaNs and
unsupported formats. Invalid operands and quiet-NaN handling take priority
over denormal operands. An unmasked operand exception suppresses the relation.
The output provides newly raised exception bits and the replacement bits for
C3/C2/C0 or ZF/PF/CF when the relation is available.

This model follows AMD's documented denormal handling for both status-word
and integer-flag comparisons. The specific Intel FCOMI/FUCOMI exception list
omits the denormal exception while Intel's general x87 operand rules and AMD's
instruction entries describe it. Actual hardware behavior is unmeasured.
The caller must handle stack underflow, previous pending exceptions, C1,
OF/SF/AF for integer-flag comparisons, sticky status updates, pops and
memory or guest exception delivery. The module is independent of guest
opcode dispatch and does not change reported CPU capabilities.

Two independent reviews used public primary specifications. One reviewer
checked the comparator against the exact instruction contracts and the other
wrote independent literal known answers. On 2026-12-02, the native ARM64
`cargo test --locked --target aarch64-apple-darwin -p xenora-loader --test cpu_x87_compare`
run at base `404c9d360` passed all four tests, with zero failures or ignored
cases. The test covers 22 numerical pairs under five control words, 16
masked/unmasked denormal pairs, 19 NaN or unsupported encoding pairs with
exception priority, and all four flag mappings. These are class A local
synthetic results on Apple Silicon; independent guest integration and x86
hardware validation are pending.

### FXAM operand examination

The comparison module also models FXAM. It examines the raw ST(0) payload
and its empty tag, returning the seven documented C3/C2/C0 encodings for
unsupported, NaN, normal, infinity, zero, empty and denormal. C1 is the raw
sign bit, including when the tag indicates empty. Empty overrides the
payload class; nonempty zero/normal/infinity and signaling or quiet NaNs
follow the binary80 integer-bit and exponent rules. The general encoding
rules classify pseudo-denormals as denormals. This is specification-derived
and does not establish hardware behavior for every restored encoding.
FXAM generates no operand or stack exception. The caller checks a previous
pending exception and replaces only the four condition bits.

Native ARM64 tests on 2026-12-02 at `320dd2ed1` passed 43 focused cases
with zero failures or ignored cases, including two new independent FXAM
groups for all seven classes, both signs, empty precedence and every
biased exponent with representative integer-bit patterns. Workspace
format and strict loader Clippy passed. Two independent primary-source
reviews checked the class and flag contracts. This is class A evidence for
the local model, while guest execution and hardware behavior remain unverified.

FXAM-specific public sources (class B): [Intel SDM Vol. 2A table 3-42](https://cdrdv2-public.intel.com/812383/253666-sdm-vol-2a.pdf#page=565),
[Intel Vol. 1 §8.2.2 and table 8-3](https://cdrdv2-public.intel.com/843827/253665-sdm-vol-1-dec-24.pdf#page=216),
and [AMD APM Vol. 1 table 6-15](https://docs.amd.com/api/khub/documents/sfvvekC9mDflu6vd3R0NXA/content#page=358).

Comparison-specific public sources (class B):

- [AMD64 APM Vol. 1, §§6.3.3.3 and 6.8.3](https://docs.amd.com/api/khub/documents/sfvvekC9mDflu6vd3R0NXA/content#page=368), comparison priority and exception handling.
- [AMD64 APM Vol. 5, latest public document](https://www.amd.com/content/dam/amd/en/documents/processor-tech-docs/programmer-references/26569.pdf) and the publicly mirrored AMD publication rev. 3.13 ([FCOMI](https://kib.kiev.ua/x86docs/AMD/AMD64/26569_APM_v5-r3.13.pdf#page=269), [FUCOMI](https://kib.kiev.ua/x86docs/AMD/AMD64/26569_APM_v5-r3.13.pdf#page=351)), instruction-level exception lists.
- [Intel SDM Vol. 1 §8.2.2](https://cdrdv2-public.intel.com/874240/325462-090-sdm-vol-1-2abcd-3abcd-4.pdf#page=220) and [Vol. 2A comparison entries](https://cdrdv2-public.intel.com/868140/253666-089-sdm-vol-2a.pdf#page=439), raw encoding and condition codes.

Public architectural sources (class B specification evidence):

- [Intel Software Developer's Manual](https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html), Volumes 1 and 2 (CPUID, XGETBV, FXSAVE/FXRSTOR, XSAVE/XRSTOR and the individual SIMD/x87/MMX instruction entries).
- [AMD64 Architecture Programmer’s Manual, Vol. 1, §5.5](https://docs.amd.com/api/khub/documents/sfvvekC9mDflu6vd3R0NXA/content#page=317) for MMX/x87 alias and EMMS state effects.
- [Microsoft IsProcessorFeaturePresent](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-isprocessorfeaturepresent) for feature identifiers and runtime availability.

## Baseline MMX packed integer operations

Intel SDM Vol. 1 Table 9-2 lists 47 original MMX mnemonic names. MOVD,
MOVQ and EMMS are the move and state-control forms; the remaining 44 are
packed integer operations. The `x86_mmx::MmxPackedOp::from_op` entry admits these
44 original compute operations only, covering wrapping and saturating addition and
subtraction, signed multiply and multiply-add, comparisons, bitwise logic,
packing, low/high unpacking and uniform shifts. Eight shift names also
have an unsigned immediate-count form. The memory-source metadata is four
bytes for the three low-unpack operations and eight bytes for the other
baseline register/memory forms. High unpack reads the full eight-byte
source even though it uses the high four bytes.

The core reuses the existing SSE lane-local semantics for its low 64-bit
result. Packing places the two 64-bit sources together before the SSE
narrowing primitive so that the old destination lanes precede the source
lanes. High unpack moves the high 32 bits into the SSE high-half input
positions before interleaving. The register adapters read physical MMX
payloads before committing the destination, set the upper sixteen alias
bits to ones, reset TOP and mark the x87 tag file full using the existing
state model. Invalid physical indices leave the state unchanged. The
adapter expects pending-exception, encoding and checked-memory admission
by its eventual instruction caller.

Two independent Intel and AMD public source reviews confirmed the baseline
family, operand widths, layout and alias effects. On Apple M1 Max at
`3bf82f8b`, the eleven new tests and existing eight extended-state and
25 vector tests passed (44 total, zero failures or ignored tests). The
new known-answer tests cover every baseline compute mnemonic and reject
other registry operations, with explicit saturation, signed-product and
multiply-add overflow, count boundaries, lane ordering, both physical
register alias modes and invalid-register preservation. Expected values
are literal independent lane calculations; no SSE production helper
produces the expected result.

Actual MMX instruction decoding remains absent. The baseline move forms,
pending #MF and memory dispatch require coordinated CPU/decoder integration.
The later packed additions are modeled below. Mixed GPR/XMM moves,
conversions and AMD-specific extensions remain separate work. No guest
capability bit has been promoted.

## SSE through SSSE3 packed MMX register extensions

The extension model represents the 28 later packed compute mnemonics with
MMX register or 64-bit memory sources. Their introducing feature families
are explicit metadata for future admission. The original MMX-only `from_op`
contract is unchanged. `MmxPackedOp::from_extension_op` covers the 26
operations without an immediate control; `MmxImmediateOp` covers the other
two. All 28 read an eight-byte memory source when the encoding uses memory.
The feature labels follow Intel. AMD also documents the extended MMX bit
in extended CPUID leaf `80000001h` EDX bit 22; that alternative discovery
path is outside the current guest policy.

| Feature | Packed MMX additions |
| --- | --- |
| SSE | PAVGB/W, PMAXUB/SW, PMINUB/SW, PMULHUW, PSADBW, PSHUFW |
| SSE2 | PADDQ, PSUBQ, PMULUDQ |
| SSSE3 | PABSB/W/D, PALIGNR, PHADDW/D/SW, PHSUBW/D/SW, PMADDUBSW, PMULHRSW, PSHUFB, PSIGNB/W/D |

The implementation reuses the existing integer lane primitives for the
64-bit results. Horizontal instructions combine adjacent elements of the
original destination in the low result half and those of the source in the
high half. PSHUFB uses each mask byte's low three bits as an index and its
high bit to zero the result, ignoring bits 3–6. PSHUFW uses four independent
two-bit word selectors from its immediate. PALIGNR joins the old destination
as the high 64 bits and the source as the low 64 bits, shifts by the unsigned
byte count and takes the low result; counts of sixteen or more return zero.
The register adapters use the physical x87 aliases and their checked index
and tag transitions. No guest decoder, pending exception, guest-memory
access, mixed-register move/conversion or reported capability is changed.

On 2026-12-02, native ARM64 tests at base `32a086c0a` passed 58 focused
cases across the extension, baseline MMX, existing vector and extended-state
suites, with zero failures or ignored. Fourteen new independent tests cover
all 28 mnemonics, all 256 controls for both immediate instructions and every
PSHUFB byte control value, arithmetic edge cases, physical MMX alias effects,
feature classification, memory widths and invalid-index preservation. Native
workspace formatting and strict loader Clippy also passed. Two independent
public-spec reviews checked the semantic scope. These are class A
local synthetic model results; independent guest instruction acceptance and
native x86 hardware verification remain pending.

Public specifications (class B): [Intel SDM Vol. 1, §§10.4.4, 11.4.2,
12.6](https://cdrdv2-public.intel.com/843827/253665-sdm-vol-1-dec-24.pdf)
and [Vol. 2B individual packed instruction entries](https://www.intel.com/content/dam/www/public/us/en/documents/manuals/64-ia-32-architectures-software-developer-vol-2b-manual.pdf), plus [AMD APM Vol. 5](https://www.amd.com/content/dam/amd/en/documents/processor-tech-docs/programmer-references/26569.pdf#page=15).

## Reproduce and local evidence

Run on native Apple Silicon:

```sh
fixtures/pe/cpu-extensions/build.sh --check
CARGO_BUILD_JOBS=2 cargo test --locked --target aarch64-apple-darwin -p xenora-loader \
  --test cpu_extensions --test cpu_simd_state --test cpu_xstate_model --test cpu_x87_stack \
  --test cpu_features --test cpu_capabilities --test cpu_x87_arithmetic --test cpu_x87_conversion \
  --test x86_avx --test x86_avx2 --test x86_avx_forms --test runtime_sysinfo \
  --test guest_msvc_wide_ostream_insert
```

On 2026-12-01, Apple M1 Max, macOS 27.2.1, Rust 1.100.0 and native Clang
23.1.6, the initial run used `origin/main` at `b113b5bac`. After rebasing
onto `7dcd9317`, the fixture rebuild compared all three guest images byte for
byte and the focused test suite was repeated. The next focused run rebased
onto `9f91c6501`, where the prior wide-ostream regression also passed. `file`, `lipo -archs` and `otool -L`
identified the compiler, linker and Rust tools as ARM64 host executables.
The earlier focused suite passed 84 tests and the subsequent suite passed
86 tests, both with zero failures and zero ignored. The latter total includes
the upstream-added AVX2 width test, the wide-ostream baseline control and 31
new tests. On the first model PR base `590631df7`, the nine CPU-focused integration
suites passed 85 tests with zero failures and zero ignored; the wide-ostream
control was left to the full workspace run. Eight exercise the isolated state-image model, and 14 exercise
the x87 stack and conversion model. This is class A local execution evidence for these synthetic
cases and this host. Independent feature acceptance and comparison with x86
hardware remain pending. Xbox hardware and commercial game execution are
unsupported.

On the earlier base `7dcd9317`, full workspace testing reported 3,371 passed,
one failed and 135 ignored. The one failure was the existing wide-ostream
fixture unresolved import, reproduced on an untouched base archive. Workspace
format and strict Clippy also failed on unchanged source warnings on that
base. The rebased candidate at `9f91c6501` passed workspace format, strict
workspace Clippy, generated x86/status/runtime inventory checks, claims and
dependency audits, and both fixture reproduction checks. The wide-ostream
control also passed locally. The full workspace run at `9f91c6501` reported
3,300 passed, 142 failed and 139 ignored. All 142 failures were in the unchanged
`runtime_services` suite, whose fixtures exceeded the import descriptor limit.
Upstream commit `d59e4f0e8` grouped fixture imports by module, preserving the
descriptor limit. On the latest base `590631df7`, workspace formatting and
strict Clippy passed, along with the generated x86 table, status, runtime
inventory, claims and dependency audits and all three fixture reproduction
checks. The full native workspace command then succeeded on `590631df7`
with 3,483 passed, zero failed and 139 ignored tests. All 174 runtime-service
tests passed, as did the wide-ostream control. No ignored GPU test is counted
as native GPU verification.

On 2026-12-02 the arithmetic, conversion and capability models were
integrated into the loader crate at base `098efeb4` on the same native
Apple M1 Max host. The nine focused integration suites passed 87 tests,
with zero failures and zero ignored. A subsequently added independent
range-exception witness checked the inexact scaled register results for
all three precision settings and all four rounding directions. The
arithmetic suite then passed 15 tests with zero failures or ignored tests.
The conversion and capability suites passed 13 and 11 tests respectively.
The existing executed CPUID golden-leaf tests and the updated reciprocal
witness passed. Scoped formatting passed. Strict workspace Clippy reported
15 pre-existing errors in unchanged loader paths, and workspace formatting
identified differences in unchanged files. These upstream gates are being
addressed in PR #2475. A scoped Clippy run reported no finding in the new
models or their tests, but retained the existing loader warnings. The
first sandboxed workspace run stopped at 27 WinHTTP loopback tests denied
by host sandbox permissions (1,354 passed, 27 failed, 52 ignored). An
unrestricted native rerun reached the existing reciprocal test
`unsupported_and_misencoded_forms_are_refused`, which expects the now
supported VEX.256 RCPPS bytes to be rejected. It reported 3,211 passed, one
failed and 73 ignored up to that stopping point. The three model targets
all passed (15 arithmetic, 13 conversion, 11 capabilities). PR #2475 is
addressing the stale reciprocal expectation as well as the format and lint
failures. No feature advertising or guest x87 instruction execution has
changed.

The maintainer reconciled #2503 with main `3bf82f8b9` at head `031c3b554`.
The loader CPU model and test sources were unchanged by that merge. The
final nine focused tests suites passed 88 tests with zero failures or
ignored tests. Workspace formatting still reports the same 18 unchanged
paths, and strict workspace Clippy still stops on the upstream loader
library and test diagnostics. PR #2475 has been independently verified on
its own exact head but remains unmerged at this checkpoint. A separate
original guest feature witness added Microsoft PF60 to the existing
executed-CPUID comparison on untouched `098efeb4`; the test failed because
CPUID leaf 7 EBX bit 8 is set in both engines while the current
`IsProcessorFeaturePresent` service returns zero. The capability model
returns the expected true value for PF60; actual runtime adapter
integration remains outside the current issue scope until its owner
coordinates the change.
