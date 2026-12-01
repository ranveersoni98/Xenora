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

The standard save-area model and eventual guest instruction integration are
follow-up work. In particular, the current CPU has only x87 control, status
and tag words. It still needs physical 80-bit register payloads, the register
stack and pointer/opcode fields, MMX alias semantics, rounding and exception
handling. FXSAVE uses a 16-byte-aligned legacy region of 512 bytes. Standard
XSAVE for an x87+SSE+AVX model needs a 64-byte-aligned region of 832 bytes,
including its 64-byte header and YMM high halves. The decoder and DBT must
apply alignment, memory permissions, component selection and precise failure
behavior before capability promotion.

Public architectural sources (class B specification evidence):

- [Intel Software Developer's Manual](https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html), Volumes 1 and 2 (CPUID, XGETBV, FXSAVE/FXRSTOR, XSAVE/XRSTOR and the individual SIMD/x87/MMX instruction entries).
- [Microsoft IsProcessorFeaturePresent](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-isprocessorfeaturepresent) for feature identifiers and runtime availability.

## Reproduce and local evidence

Run on native Apple Silicon:

```sh
fixtures/pe/cpu-extensions/build.sh --check
CARGO_BUILD_JOBS=2 cargo test --locked --target aarch64-apple-darwin -p xenora-loader \
  --test cpu_extensions --test cpu_simd_state --test cpu_features \
  --test x86_avx --test x86_avx2 --test x86_avx_forms --test runtime_sysinfo
```

On 2026-12-01, Apple M1 Max, macOS 27.2.1, Rust 1.100.0 and native Clang
23.1.6 on `origin/main` at `b113b5bac`, the fixture rebuild compared all
three guest images byte for byte. `file`, `lipo -archs` and `otool -L`
identified the compiler, linker and Rust tools as ARM64 host executables.
The focused suite passed 62 tests, zero failures and zero ignored, including
nine new tests. This is class A local execution evidence for these synthetic
cases and this host. Independent feature acceptance and comparison with x86
hardware remain pending. Xbox hardware and commercial game execution are
unsupported.

Workspace formatting reported pre-existing changes in `advapi.rs`,
`events.rs` and `services.rs`, and strict workspace Clippy was blocked by
pre-existing empty-line-after-doc-comment warnings in the ISA and texture
crates. The new tests are formatted separately. GPU tests were not run.
