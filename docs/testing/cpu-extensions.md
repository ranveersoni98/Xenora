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
`cpu_extensions.rs`. The distinct AVX2 integer logic, widening, alignment and
blend coverage gap belongs to [issue #1602](https://github.com/ranveersoni98/Xenora/issues/1602)
and its existing [PR #1964](https://github.com/ranveersoni98/Xenora/pull/1964).
That candidate was still open during this run.

The CPUID instruction is executed in both engines. The test compares
Microsoft `IsProcessorFeaturePresent` answers with the returned leaf 1 and 7
feature bits, checks OSXSAVE and AVX dependencies, and attempts XGETBV on both
engines. If OSXSAVE is advertised, the test requires an enabled XCR0 that is
consistent with CPUID leaf `0xD`; AVX/AVX2 runtime availability also requires
XCR0 bits 1 and 2. Today XSAVE, OSXSAVE, AVX, AVX2, x87 and MMX remain
unadvertised, and SSE/SSE2 remain unadvertised despite implemented subsets.
No feature bit is promoted by these tests. The system-information adapter
currently returns fixed answers for three reported features. Future promotion
must derive those answers from the guest's actual capability policy.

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

The model is deliberately separate from `CpuState` while decoder, DBT and
runtime file ownership is coordinated. It has no guest-memory permission or
partial-write model, no x87 arithmetic or exception delivery, no compacted
save area, and no instruction decoding. The guest still refuses the instruction
encodings listed above, and CPUID/XCR0 advertising is unchanged. Guest
integration must attach the register file to `CpuState`, route FNINIT and the
save/restore instructions together, enforce memory permissions and fault
behavior, and independently accept the result before promoting feature bits.

Eight model tests use independent saved-image bytes and architectural fields,
including nonzero TOP, MMX aliasing, both pointer formats, invalid restores,
selected and unselected component masks, initialization effects and conservative
XINUSE immediately after restore. An independent primary-source code review
identified the XINUSE case. The implementation was corrected to the permitted
conservative policy, and the regression test covers all masks under the three
allowed XCR0 values.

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
is unresolved. Narrowing stores, arithmetic, FWAIT, instruction and data
pointer updates, memory access ordering and actual guest exception delivery
remain separate work. The 14 model tests cover literal expected 80-bit
encodings, stack and tag wraparound, exception priority, masked and unmasked
behavior, pending flags, FNCLEX and an Intel-policy raw restored signaling
NaN. Two independent source reviews checked the candidate before execution.

Public architectural sources (class B specification evidence):

- [Intel Software Developer's Manual](https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html), Volumes 1 and 2 (CPUID, XGETBV, FXSAVE/FXRSTOR, XSAVE/XRSTOR and the individual SIMD/x87/MMX instruction entries).
- [AMD64 Architecture Programmer’s Manual, Vol. 1, §5.5](https://docs.amd.com/api/khub/documents/sfvvekC9mDflu6vd3R0NXA/content#page=317) for MMX/x87 alias and EMMS state effects.
- [Microsoft IsProcessorFeaturePresent](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-isprocessorfeaturepresent) for feature identifiers and runtime availability.

## Reproduce and local evidence

Run on native Apple Silicon:

```sh
fixtures/pe/cpu-extensions/build.sh --check
CARGO_BUILD_JOBS=2 cargo test --locked --target aarch64-apple-darwin -p xenora-loader \
  --test cpu_extensions --test cpu_simd_state --test cpu_xstate_model --test cpu_x87_stack \
  --test cpu_features \
  --test x86_avx --test x86_avx2 --test x86_avx_forms --test runtime_sysinfo
```

On 2026-12-01, Apple M1 Max, macOS 27.2.1, Rust 1.100.0 and native Clang
23.1.6, the initial run used `origin/main` at `b113b5bac`. After rebasing
onto `7dcd9317`, the fixture rebuild compared all three guest images byte for
byte and the focused test suite was repeated. `file`, `lipo -archs` and `otool -L`
identified the compiler, linker and Rust tools as ARM64 host executables.
The focused suite passed 84 tests, zero failures and zero ignored, including
31 new tests. Eight exercise the isolated state-image model, and 14 exercise
the x87 stack and conversion model. This is class A local execution evidence for these synthetic
cases and this host. Independent feature acceptance and comparison with x86
hardware remain pending. Xbox hardware and commercial game execution are
unsupported.

Workspace formatting reported pre-existing changes in `advapi.rs`,
`events.rs` and `services.rs`, and strict workspace Clippy was blocked by
pre-existing documentation and attribute spacing warnings in the ISA and
texture crates. The new tests are formatted separately. GPU tests were not run.
