# x86-64 instruction registry

The static PE probe, the interpreter and the native ARM64 dynamic binary translator (DBT) decode guest code through one function, `x86_decode::decode`. Its tables are generated from `crates/loader/x86/instructions.toml`.

| Part | File | Role |
| --- | --- | --- |
| Registry | `crates/loader/x86/instructions.toml` | Opcode map, opcode, ModRM digit, operand encoding, size, immediate, flag effects, lane-wise execution rules and public reference. Data only. |
| Generator | `crates/loader/generate_x86.py` | `validate`, `generate` and `--check`. Rejects overlapping encodings, opcodes that are prefixes, contradictory operand rules, a fixed r/m field on a form that could take memory, malformed lane-wise execution rules, unknown vocabulary and flags both written and undefined. |
| Tables | `crates/loader/src/x86_table.rs` | Generated static decode and execution tables. No metadata is parsed at run time. |
| Semantics | `crates/loader/src/x86_exec.rs`, `x86_simd.rs`, `x86_strings.rs`, `x86_avx.rs`, `x86_float.rs`, `softfloat.rs` | Rust primitives for integer, vector and floating-point forms. Lane-wise packed integer operations select their primitive through generated rules. Every instruction is all-or-nothing. |
| Lowering | `crates/loader/src/dbt.rs` | ARM64 for the forms `is_native` accepts. Every other form calls the shared semantics and is counted in `DbtMetrics::interpreter_fallbacks`. |

## Adding a form

1. Add the form, and its operation if new, to the registry with an Intel SDM or AMD APM reference. A form that is one exact ModRM byte, not a whole digit, takes `register_only = true` and `rm = N`.
2. Run `python3 crates/loader/generate_x86.py generate`.
3. Implement the operation in `x86_exec.rs`. Leave flags the manuals call undefined unchanged.
4. Add assembly text to `crates/loader/tests/x86/assemble.py`, run it with `generate`, and extend the reference in `tests/x86_integer.rs` or `tests/x86_vector.rs`. A declared form without a fixture fails `every_declared_form_is_executed_by_a_fixture`.
5. Lower it natively only if the ARM64 result and flags match. The same tests require native forms never to call the helper, and helper forms always to.

A declared form is decodable, not implemented. Count a form as supported only when the tests above cover it. The ARM64 fixture-verification CI job re-runs `assemble.py --check`, so a checked-in fixture cannot drift silently from the public LLVM assembler output.

## Lane-wise packed integer rules

A `[[lane_binary]]` row is execution metadata for a lane-wise packed integer operation. It names the operation, lane width, one reviewed primitive kind and, when exact, the ARM64 NEON base word and source-order inversion. The generator emits that row into `x86_table.rs`; `x86_simd.rs` uses it to select the shared lane primitive, while `dbt.rs` uses the same row to decide the exact NEON lowering. This removes duplicate per-operation registration for simple arithmetic, bitwise logic, comparisons, min/max, averaging and low multiplication.

The closed primitive set is deliberately narrow. Packing, unpacking, horizontal arithmetic, byte shuffles, variable/immediate shifts, blends, AES, string compares, floating-point operations and AVX-only semantics remain handwritten until their own rule families can represent the whole behavior. A lane row alone is never evidence of implementation: decode forms and independent fixtures still prove coverage.

## Independence

The references in `tests/x86_integer.rs` and `tests/x86_vector.rs` read only LLVM assembly text. They do not use the encodings, registry, decoder or production semantics, and work bit by bit or on byte arrays. They were written by the same contributor as the implementation, so independent review is still required.

## Guest flags

The DBT stores CF, ZF, SF, OF, PF and AF in `CpuState::flags`. It tracks each flag separately and skips storing one only when a later instruction in the block overwrites that flag before anything reads it and before any point where the block can fault or stop: a terminator, a memory operand, PUSH, POP, LEAVE, an operation that can fault, or a VEX-encoded form. SETcc, CMOVcc and Jcc read only the flags of their condition code. Every flag is live at the end of a block, so the guest state at every fault, budget stop and block boundary is unchanged.

FS and GS overrides together are architecturally undefined; GS applies, in both engines.

## Vector state

Legacy RCPPS, RCPSS, RSQRTPS and RSQRTSS run in both engines. Intel specifies a relative-error bound of at most `1.5 * 2^-12`, not a bit pattern: the implementation uses round-to-nearest IEEE division and reciprocal square root, which stay inside that bound but are not bit-identical to any particular x86 implementation. MXCSR rounding is ignored and no SIMD floating-point exception is raised. Zero and denormal sources answer signed infinity, tiny results flush to signed zero, NaNs are quieted, and a negative finite source other than `-0.0` answers the indefinite encoding for RSQRT. The VEX forms remain refused.

XMM registers live in `CpuState::xmm`, lane 0 in the low bits, and MXCSR in `CpuState::mxcsr`. A mandatory 0x66, F3 or F2 prefix selects a form. In the 0F 38 and 0F 3A opcode maps a declared 0x66 form takes that prefix as mandatory; where no such form exists in 0F 38, 0x66 remains an operand-size override for an unprefixed general form such as MOVBE. F2 selects CRC32 and takes precedence over 0x66, which remains an operand size there. A 16-byte memory operand must be aligned unless its form says otherwise, and a violation exits with `GeneralProtection` before any memory access. Non-temporal stores are ordinary stores. PREFETCHNTA, PREFETCHT0, PREFETCHT1 and PREFETCHT2 decode their memory operand but access no guest memory, change no architectural state and fault on no address; the cache-locality hints themselves are not simulated. Register operands and LOCK are #UD. Hardware ignores operand-size and repeat prefixes here, while Xenora's decoder keeps its conservative rule and refuses legacy prefixes on forms that do not declare them.

## VEX-encoded instructions

C4 and C5 always start a VEX prefix in 64-bit mode. The registry lists VEX forms as `[[vex]]` entries with their vector length, W, VEX.vvvv use and memory width. A form shares its operation with a legacy form that has the same lanes, so `Insn::vex` tells them apart, and `x86_avx.rs` executes it. Rules, from the Intel SDM Vol. 1, 14.1 and Vol. 2A, 2.3 and 2.4:

- A VEX-encoded instruction clears its destination above the vector length. A legacy SSE instruction keeps bits 255:128, which live in `CpuState::ymm_high`.
- Memory operands may have any alignment. VMOVAPS, VMOVAPD, VMOVDQA, VMOVNTPS, VMOVNTPD, VMOVNTDQ and VMOVNTDQA need that of the operand, 16 or 32 bytes.
- 66, F2, F3, LOCK or REX before VEX, an opcode map other than 1 to 3, a vector length or W without a form, and VEX.vvvv other than 1111b on a form without that operand are illegal instructions. A REX that a segment override makes ineffective is refused too.
- Scalar forms ignore VEX.L, where the manual says so.

Implemented: VMOVAPS, VMOVAPD, VMOVUPS, VMOVUPD, VMOVDQA, VMOVDQU, VLDDQU, VMOVNTPS, VMOVNTPD, VMOVNTDQ, VMOVNTDQA, VMOVSS, VMOVSD, VMOVD, VMOVQ, VMOVLPS, VMOVLPD, VMOVHPS, VMOVHPD, VMOVHLPS, VMOVLHPS, VMOVMSKPS, VMOVMSKPD, VMOVDDUP, VMOVSLDUP, VMOVSHDUP, bitwise logic, VBROADCASTSS, VBROADCASTSD, VBROADCASTF128, VINSERTF128, VEXTRACTF128, VPERM2F128, VPERMILPS, VPERMILPD, VLDMXCSR, VSTMXCSR, VZEROUPPER, VZEROALL, and the VEX form of every other legacy instruction in the registry that has one. AVX2 adds 256-bit forms for packed integer arithmetic, comparisons, min/max, saturation, packing, unpacking, horizontal arithmetic, absolute value, byte shuffles and the immediate shuffles VPSHUFD, VPSHUFHW and VPSHUFLW. These operations process each 128-bit half separately. AVX2 also adds VPERMD, VPERMPS, VPERMQ, VPERMPD, VPERM2I128, VINSERTI128, VEXTRACTI128, VPBROADCASTB, VPBROADCASTW, VPBROADCASTD, VPBROADCASTQ, VBROADCASTI128, VPBLENDD, the per-lane variable shifts VPSLLVD, VPSLLVQ, VPSRLVD, VPSRLVQ and VPSRAVD, and the 256-bit uniform shifts VPSLLW, VPSLLD, VPSLLQ, VPSRLW, VPSRLD, VPSRLQ, VPSRAW and VPSRAD, both by an immediate byte and by the uniform count of the xmm second source — an xmm operand even in the 256-bit forms, so both halves shift by the same count. VPSLLDQ and VPSRLDQ shift each 128-bit lane separately by their immediate byte count; bytes never cross the lane boundary. VPMOVMSKB at 256 bits gathers every byte lane's sign bit into the general register, the low half's into bits 0-15 and the high half's into bits 16-31. VTESTPS and VTESTPD reduce the sign bits of the first and second source into ZF and CF: ZF when no lane has both signs set, CF when every set sign of the second source meets a set sign of the first, over 4-byte lanes for VTESTPS and 8-byte lanes for VTESTPD; the remaining flags are cleared. VPBLENDVB at 256 bits selects each byte lane from the first or second source by the sign bit of the matching lane of the control register named in the immediate's high nibble, independently in each 128-bit half. HADDPS, HSUBPS, HADDPD and HSUBPD pair adjacent lanes of the first source into the low result lanes and of the second source into the high ones, per 128-bit half, and ADDSUBPS and ADDSUBPD subtract the even lanes and add the odd lanes; all six compose the packed addition and subtraction rules lane by lane. The variable shifts take the value from VEX.vvvv and the counts from the ModRM operand, as the operation sections name SRC1 and SRC2, and a count at least as wide as the element zeroes a logical shift and sign-fills an arithmetic one. VPBROADCASTB, VPBROADCASTW, VPBROADCASTD, VPBROADCASTQ, VBROADCASTSS and VBROADCASTSD accept both a register and a memory source; VBROADCASTF128 and VBROADCASTI128 take only a memory source, as the manual specifies. The scalar BMI1 and BMI2 bit-manipulation forms ANDN, BEXTR, BLSI, BLSMSK, BLSR, SHLX, SHRX, SARX, RORX, BZHI, MULX, PDEP and PEXT are implemented in both operand widths, with the flag rules of the manual (the shifts, RORX, MULX, PDEP and PEXT write no flags; BLSMSK clears ZF). MULX takes its multiplicand from the ModRM r/m operand and the implicit multiplier from RDX, writing the high product to the ModRM register and the low product to VEX.vvvv; if the first two operands name the same register, that register keeps the high half. PDEP deposits consecutive low VEX.vvvv bits into the set positions of the ModRM mask; PEXT compresses the masked VEX.vvvv bits into low positions. The ARM64 DBT lowers both forms directly with a bounded loop over the runtime mask's lowest set bits rather than falling back to the interpreter. The ARM64 DBT also lowers TZCNT and LZCNT directly through bit reversal/count-leading-zero sequences with exact operand-width clamping and CF/ZF rules. The ARM64 DBT also lowers POPCNT directly through a fixed straight-line SWAR reduction with exact operand-width masking, partial-register writes and flag behavior. The ARM64 DBT lowers ANDN directly with exact bitwise-clear operand order and flag behavior. The ARM64 DBT lowers BLSI, BLSMSK and BLSR directly, including their unusual VEX.vvvv destination and distinct source-dependent CF rules. The ARM64 DBT lowers BEXTR and BZHI directly with exact control-byte window and index semantics. When the host advertises the AArch64 CRC extension, the DBT lowers SSE4.2 CRC32 directly through CRC32CB/CH/CW/CX with x86 source-width and destination-write rules; other hosts keep the shared interpreter fallback. The DBT also lowers the legacy XMM PTEST form directly with scalar qword conjunctions and exact ZF/CF/cleared-flag behavior; VEX forms remain outside that lowering. FMA3 is implemented as the six families VFMADD, VFMSUB, VFNMADD, VFNMSUB, VFMADDSUB and VFMSUBADD, each in the 132, 213 and 231 orderings, with VEX.W selecting single or double precision and VEX.L selecting 128 or 256 bits for the packed forms. PCLMULQDQ computes the carry-less product of one qword from each source; imm8[0] selects a qword of the first source and imm8[4] one of the second, as SDM Table 4-13 names them, and every other immediate bit is ignored. The six legacy AES-NI forms AESENC, AESENCLAST, AESDEC, AESDECLAST, AESIMC and AESKEYGENASSIST execute in both engines in the SDM order shift rows, substitute bytes, optional column mix and round-key XOR; AESIMC is only InvMixColumns and AESKEYGENASSIST uses SubWord of X1 and X3 with the zero-extended immediate as RCON. They write no flags and leave state unchanged when a memory source faults. Refused are VRCPPS, VRSQRTPS and their scalar forms, EVEX AES. VMASKMOVPS and VMASKMOVPD load or store each single- or double-precision lane only when the sign bit of its mask lane is set, never accessing a masked lane, so a fault in an enabled lane still raises while masked lanes suppress theirs. VPMASKMOVD and VPMASKMOVQ load or store each dword or qword lane only when the sign bit of its mask lane is set, never accessing a masked lane, so a fault in an enabled lane still raises while masked lanes suppress theirs, as the manual specifies; the generator accepts the store form’s mask in VEX.vvvv with the value in the ModRM register. MASKMOVDQU and its VEX form store the bytes of the source register to the memory at the implicit RDI address, the sign bit of each mask byte deciding; a masked byte is never accessed, so its fault is suppressed, and the non-temporal hint is an ordinary store in a flat model. F16C adds `VCVTPH2PS` and `VCVTPS2PH` at both vector lengths: widening ignores DAZ and reports no denormal exception, narrowing ignores FTZ, and both use an exact integer rounding path. `imm8[2]` selects MXCSR.RC; otherwise `imm8[1:0]` selects the rounding mode. The CPUID F16C bit stays clear until the implementation has independent acceptance.
- A 256-bit form of a legacy operation computes both halves as that operation does. The exceptions of both halves are collected before any is reported. VDPPS computes the low half first, as the operation section of the Intel SDM lists them, and stops there on an unmasked exception.
- Scalar forms take the bits above the result from VEX.vvvv.
- The VEX compares have 32 predicates. Their reserved immediate bits 7:5 are ignored, as are bits 7:3 in the legacy forms, which is a local rule.
- VBLENDVPS, VBLENDVPD and VPBLENDVB name the selecting register in bits 7:4 of the immediate and ignore bits 3:0.
- A shift by an immediate writes the register of VEX.vvvv.
- VEX.W selects RAX and RDX as the lengths of VPCMPESTRI and VPCMPESTRM.
- The scalar forms accept either VEX.L. The manual marks them as ignoring it, and advises against setting it.
- A fused multiply-add rounds once: the product of the two unpacked significands is exact, the addend is aligned in a 125-bit window below the leading bit of the larger term, and the shared rounding path supplies overflow, underflow, tininess, flush-to-zero and precision. A separately rounded multiply followed by an add is not accepted.
- The operation sections do not say which NaN a fused multiply-add returns when several operands are NaN. This takes the first NaN in the order of the sources, quieted, as the two-operand forms do. It is a local rule, so `tests/x86_fma.rs` asserts only that a lone NaN is returned quieted and that any signaling NaN raises invalid.
- A fused multiply-add reports no denormal operand when its result is a NaN, as the two-operand forms do.

Every VEX form runs on the shared semantics in both engines. `tests/x86_f16c.rs` runs 882 exact-fraction vectors over all four LLVM-assembled F16C forms in both engines, plus focused checks for rounding selection, ignored FTZ and DAZ, denormal-source flags and illegal VEX.W/VEX.vvvv. CPUID reports neither AVX nor OSXSAVE, and XGETBV is refused. An exception context holds the low halves only, like the Windows `CONTEXT` without extended state, so restoring one leaves the upper halves as they are.

`tests/x86_avx.rs` covers the rules of encodings, and runs the forms of `tests/x86/avx.txt` against a reference that works on byte arrays from assembly text. `tests/x86_avx_forms.rs` runs those of `avx_forms.txt` against the references and committed vectors of the legacy forms.

## String compares

`x86_strings.rs` implements PCMPESTRI, PCMPESTRM, PCMPISTRI and PCMPISTRM by the steps of the Intel SDM Vol. 2B, 4.1. Their memory operand may have any alignment. REX.W selects RAX and RDX instead of EAX and EDX as the explicit lengths. Immediate bit 7 is reserved and ignored, which is a local rule. The reference in `tests/x86_vector.rs` states each aggregation as an operation on strings instead.

## Floating point

`softfloat.rs` follows the Intel SDM (Vol. 1, 4.8, 4.9 and 11.5) without host floating point. Expected values come from exact fractions in `tests/x86/float_reference.py`. Some behaviour is implemented one way but not asserted, because the sections used leave it open or it was not found there:

- a denormal dividend over zero raises divide-by-zero only, not also denormal-operand;
- flush-to-zero also flushes a tiny result that is exact, raising underflow and precision;
- DAZ applies before conversion to an integer.

An unmasked overflow records precision only when rounding with an unbounded exponent is inexact (Intel SDM Vol. 1, D.4.2.3, Table D-16). The known-answer cases in `tests/cpu_known_answers.rs` assert this.

DPPS and DPPD raise the exceptions of all multiplications, then those of each addition before the next, which is where the operation sections of the Intel SDM call the handler, so an intermediate result can raise a denormal-operand exception or be zeroed by DAZ. `tests/x86/dot_vectors.txt` covers all 256 immediates of both from exact fractions. An addition of two different NaNs, and multiplications that would stop differently one by one, are not asserted.

None of it has been compared with x86 hardware.

## Byte-order memory moves

MOVBE loads or stores a 16-, 32- or 64-bit general register with the byte order of the memory operand reversed. Both documented forms run in both engines: `0F 38 F0 /r` loads and `0F 38 F1 /r` stores. They are memory-only, so a register r/m operand and LOCK are illegal. The operand-size prefix selects 16 bits and REX.W selects 64 bits; a 32-bit register write clears its upper half. No flags change. CPUID leaf 1 ECX bit 22 is set because the complete documented instruction is implemented.

The DBT lowers MOVBE to ARM64 byte-reverse instructions after the memory access or before the store, with the same fault boundaries as the shared semantics. `tests/x86_integer.rs` covers loads and stores at all three widths against its text-only independent reference, but the implementer also wrote those expectations. Nothing has been compared with x86 hardware.

## Locked instructions

XADD and CMPXCHG exist for 8-, 16-, 32- and 64-bit register and memory destinations. CMPXCHG8B and CMPXCHG16B exist for 8- and 16-byte memory operands. The LOCK prefix (F0) is accepted on exactly the forms the registry marks, and only when the destination is memory: ADD, ADC, AND, DEC, INC, NEG, NOT, OR, SBB, SUB, XOR, XCHG, XADD and CMPXCHG at every width, CMPXCHG8B and CMPXCHG16B, and BTC, BTR and BTS with an immediate. That is the list the Intel SDM gives (Vol. 2, "LOCK"), without bit tests of memory by a register index, which are not implemented. LOCK anywhere else is an illegal instruction, as the SDM specifies for a register destination or an instruction that cannot be locked.

These rules hold for both engines and are what a guest scheduler has to preserve:

- **Ordering.** Each engine runs one guest instruction at a time on one host thread, and an instruction either completes or changes nothing. A locked instruction is therefore indivisible and totally ordered with every other guest access, and LOCK changes no result: the locked and unlocked encodings leave identical state. A scheduler that switches guest threads only between instructions keeps this. One that runs guest threads on several host threads does not, and must first make each locked instruction atomic against every access to its operand, with x86's ordering rather than ARM64's weaker one. Nothing here provides or tests that.
- **Alignment.** A locked operand may have any alignment and may span two mapped regions. The exception is CMPXCHG16B, which needs a 16-byte aligned operand with or without LOCK and is a general-protection fault otherwise (Intel SDM Vol. 2A, CMPXCHG8B/CMPXCHG16B).
- **Compare failure.** CMPXCHG compares the accumulator with the destination as CMP would and sets all six status flags from it. On a match it stores the source and leaves the accumulator alone. On a mismatch it loads the destination into the accumulator and stores the destination's old value back, so the destination is written either way and a mismatch on memory that cannot be written still faults. With a 32-bit register destination both stores clear the upper half of that register, following the SDM's operation text.
- **Paired compare.** CMPXCHG8B (`0F C7 /1`) compares EDX:EAX with an 8-byte operand. CMPXCHG16B, the same form with REX.W, compares RDX:RAX with a 16-byte one. Only ZF is written. On a match the instruction stores ECX:EBX or RCX:RBX and writes no register. On a mismatch it loads the operand into the pair and writes the operand back. A 32-bit load into EDX:EAX clears bits 63:32 of RAX and RDX. A register operand is an illegal instruction. CPUID reports both instructions (CX8 and CMPXCHG16B).
- **Faults.** If any byte of the operand cannot be read or written, the instruction faults before memory, registers or flags change.
- **Lowering.** The DBT lowers unlocked CMPXCHG only when its destination is a register, selecting both architectural results before either register commits so aliases and the no-accumulator-write rule on equality are preserved. Every memory destination and every locked form runs on the shared semantics; locked forms are not lowered to ARM64 atomic instructions, which could only be judged against concurrent guest threads.

The SDM cases for these forms in `tests/cpu_known_answers.rs` were written before this implementation, by another contributor. `tests/x86_atomic.rs` adds the LOCK rules, both compare outcomes at every width, unaligned operands and faults. It also holds hand-derived results and flags for every other lockable form at every width (#451); those, like the implementation, are by one contributor. `tests/x86_cmpxchg_pair.rs` covers CMPXCHG8B and CMPXCHG16B (#971): each half of the compare, both outcomes with and without LOCK, addressing and segment bases, alignment, noncanonical addresses, faults on read-only and unmapped bytes, and a retry loop. The implementer also derived those expectations. None of it has been compared with x86 hardware, and nothing here establishes multi-thread behaviour.

## Memory ordering and fences

Guest memory accesses are totally ordered today. Each engine runs one guest instruction at a time on one host thread, and every load and store of an instruction completes before the next instruction starts. There is no store buffer and nothing is reordered, so a load always sees the latest earlier store. That is stronger than the ordering the Intel SDM (Vol. 3A, "Memory Ordering") gives a real processor, where a store may sit in a buffer while later loads from other locations run.

MFENCE, LFENCE and SFENCE (`0F AE` with a register ModRM byte and digit 6, 5 or 7; the SDM states that the r/m field is ignored) are therefore accepted and change no register, flag or memory. In the DBT each now lowers to one ARM64 `DMB ISH`. That full inner-shareable barrier is deliberately stronger than the x86 LFENCE and SFENCE subsets and is the barrier MFENCE needs; the conservative lowering prepares the translation layer for concurrent execution without claiming its instruction-level serialization semantics. The interpreter keeps the same architectural state because every access already completes before the next instruction. Non-temporal stores are ordinary stores, so SFENCE has no weakly ordered store to wait for either. The memory forms that share those digits, the XSAVE family and CLFLUSH, stay rejected.

This holds only while guest threads do not run on several host threads. ARM64 orders memory more weakly than x86, so an engine that ran guest threads in parallel would still have to restore x86's ordering for ordinary accesses and make locked read-modify-write instructions atomic. Emitting the fence barriers is necessary preparation, not multi-thread TSO evidence. Nothing here provides or tests parallel scheduling. `tests/cpu_known_answers.rs` holds the single-thread cases: a store, a fence and a later load in program order, and no change to any other state. None of it has been compared with x86 hardware.

## x87 state and FNINIT

FNINIT (`DB E3`) is the only x87 instruction. It exists because the mingw-w64 C runtime runs it once before `main`, in `_fpreset`, and a program built with that runtime could not start without it.

`CpuState::x87` holds the control, status and tag words. FNINIT sets them to the values the Intel SDM gives (Vol. 2A, "FINIT/FNINIT"): control `037F` (every exception masked, 64-bit precision, round to nearest), status `0` and tag `FFFF` (every register empty). It changes nothing else, and both engines run the same shared code for it; nothing is lowered to ARM64. The host's floating-point state is never read or written.

What this does not include:

- **No other x87 instruction.** FNSTCW, FLDCW, FNCLEX, FWAIT (so FINIT, which is `9B DB E3`), every load, store and arithmetic form stay rejected. Nothing can read the three words back, so today they are only visible to a host that inspects `CpuState`.
- **No data registers.** FNINIT leaves them unchanged on a real processor and tags them empty; Xenora has none. The x87 instruction and data pointers and the last opcode, which FNINIT also clears, are not modelled either.
- **No operating-system start value.** A new `CpuState` holds the FNINIT values. An operating system may start a thread with a different control word, which is not modelled.
- **CPUID still reports no FPU.** One instruction of the feature is not the feature.

The registry key `rm = 3` makes the form match that one ModRM byte. The other register bytes of `DB /4` are different instructions (`DB E2` is FNCLEX), so the form cannot ignore the r/m field the way the fences do. `fninit_is_the_only_x87_encoding_accepted` in `tests/x86_integer.rs` tries every ModRM byte under the eight x87 opcodes, `D8` to `DF`, in both engines. A segment override or REX prefix before FNINIT is accepted and has no effect, as for other forms without operands. `prefixes_accepted_before_fninit_have_no_effect` pins that as a local rule; it was not derived from a manual statement. The 0x66, F2, F3 and LOCK prefixes are refused. Nothing here has been compared with x86 hardware.

## The address-size override prefix 67H

The 67H address-size override is implemented for ModRM memory operands and LEA, in both engines. It exists because the mingw-w64 C runtime startup reads its thread-local storage through `mov rax, gs:[eax]` — `65 67 48 8B 00` — so a program built with a current mingw-w64 runtime cannot reach `main` without it. The semantics follow Intel SDM Vol. 2A, 2.2.1.6 and Vol. 1, 3.3.7.1:

- **Truncation of the total.** The effective address — base, scaled index and displacement summed at full width, including a RIP-relative displacement resolved at decode — is truncated to 32 bits and zero-extended. The truncation applies to the total, not to any register contribution alone.
- **Segment ordering.** The truncation applies to the effective address only. An FS or GS base is added afterwards at full width, so a thread-local-storage base above 4 GiB survives.
- **RIP-relative addressing is not disabled.** The override does not select an absolute form for a ModRM byte that would be RIP-relative; the manual states the prefix does not disable RIP-relative addressing. The RIP-relative total is truncated like any other.
- **LEA computes the same truncated address** without a memory access.
- **Register-only instructions without an implicit count ignore the prefix**, and a repeated prefix is idempotent, exactly as the other legacy prefixes.
- **LOOP, LOOPE, LOOPNE and JCXZ count through ECX under the override**, as the manual's count-register rule states: the count register is RCX with the default 64-bit address size and ECX with the 32-bit one. A LOOP form decrements ECX alone and the bits above it keep their values; the test forms read ECX alone. The instruction is the same opcode either way — what the manual prints as JRCXZ, JECXZ or JCXZ is one encoding distinguished by the attribute.

What is not implemented, and refused at decode rather than answered with wrong width or wrong registers:

- **String instructions** under the override, which would address through ESI, EDI and ECX instead of RSI, RDI and RCX.
- **Accumulator offset forms** (`A0` to `A3`) under the override, where the offset itself shortens from eight bytes to four.
- **VEX after the override**, rejected exactly as after the other legacy prefixes the decoder refuses there.

`tests/cpu_addrsize.rs` pins the truncation, the segment ordering with a GS base above 4 GiB, the base-plus-index-plus-displacement total wrapping past 2^32, LEA, the register-only and repeated-prefix cases and the three refusals, in both engines, with expectations derived from the manual text. The count-register rule is pinned by the `jecxz` and `addr32 loop` known-answer cases in `tests/cpu_known_answers.rs`, whose vectors pre-date or were derived independently of this implementation. Nothing has been compared with x86 hardware.

## String instructions

MOVS, STOS and LODS exist for 8-, 16-, 32- and 64-bit elements, alone and with REP (F3). So do the string compares SCAS and CMPS, alone, with REPE (F3) and with REPNE (F2). The direction flag exists, with CLD and STD. `CpuState::df` holds the flag. It is not one of the six status flags the registry tracks.

- **Operations.** MOVS copies `[RSI]` to `[RDI]`. STOS stores the accumulator at `[RDI]`. LODS loads `[RSI]` into AL, AX, EAX or RAX; a 32-bit load clears bits 63:32 and the narrower ones keep the bits above them. SCAS compares the accumulator with `[RDI]`, and CMPS compares `[RSI]` with `[RDI]`, source minus destination. Each compare sets the six status flags as CMP would. MOVS, STOS and LODS change no flag.
- **One element per step.** A repeated form handles one element, decrements RCX and, while RCX is not zero, leaves RIP on the instruction. REPE also stops after an element that clears ZF, and REPNE after one that sets it (Intel SDM Vol. 2B, "REP/REPE/REPZ/REPNE/REPNZ"). Each element is a step of its own in both engines and counts against the step budget, so a repeat cannot outrun the budget and can stop part-way and resume. A zero count touches no memory, no register and no flag. Without a repeat prefix, RCX is not read. Step counts therefore count elements, not instructions, for a repeated form.
- **Direction.** RSI and RDI move up by the element size when the flag is clear and down when it is set. Each element is read whole and then written, so overlapping ranges behave as that order dictates.
- **Faults.** An element completes or changes nothing. A fault keeps the elements already done, leaves RSI, RDI and RCX at the element that faulted, and leaves RIP on the instruction. A repeated CMPS or SCAS that faults also gets back the status flags it began with, as Intel SDM Vol. 2B (REP) describes for REPE and REPNE. `CpuState::repeat_flags` keeps them while the repeat runs. It is not architectural state: it exists so that a step budget that splits a repeat cannot change the result.
- **Segments.** An FS or GS override applies to the `[RSI]` source of MOVS, LODS and CMPS. `[RDI]`, and so STOS and SCAS as a whole, take no override.
- **Prefixes.** REPNE (F2) is accepted only on SCAS and CMPS. F2 together with F3, LOCK and the address-size override that would select ECX, ESI and EDI are rejected on every string form.
- **Lowering.** The DBT runs these forms on the shared semantics, one helper call per element, and a string instruction ends its translated block. There is no bulk-copy path, so large copies are slow.

The SDM cases for these forms in `tests/cpu_known_answers.rs` were written before this implementation, by another contributor. `tests/cpu_rep.rs` adds a byte-array model for MOVS and STOS over every form, direction and count, the step accounting, faults and the segment rule. `tests/cpu_string_compare.rs` does the same for LODS, SCAS and CMPS (#988) with every repeat prefix. Its model derives the flags from 128-bit arithmetic, arranges the data so that a repeat stops at a chosen element, and also covers `strlen` and `memcmp` idioms. The implementer wrote both the model and the implementation. None of it has been compared with x86 hardware.

## Guest CPUID

CPUID (`0F A2`) returns a fixed table that never reads the host. It describes a synthetic processor: the vendor string is `Xenora guest`, not Intel's or AMD's, and leaf 1 reports no family, model or stepping.

| Leaf (EAX) | EAX | EBX | ECX | EDX |
| --- | --- | --- | --- | --- |
| 0 | 7, the highest basic leaf | `Xeno` | `uest` | `ra g` |
| 1 | 0 | 0 | CMPXCHG16B (bit 13), POPCNT (bit 23) | TSC (bit 4), CX8 (bit 8), CMOV (bit 15) |
| 7, subleaf 0 | 0, the highest subleaf | BMI1 (bit 3) | 0 | 0 |
| 0x8000_0000 | 0x8000_0001, the highest extended leaf | 0 | 0 | 0 |
| 0x8000_0001 | 0 | 0 | LAHF/SAHF (bit 0), LZCNT (bit 5) | long mode (bit 29) |
| any other | 0 | 0 | 0 | 0 |

A feature bit is set only when every instruction of that feature is implemented. That is stricter than "some of it works", and it has consequences:

- SSE and SSE2 are not reported, although most of their instructions exist. The four prefetch hints now run as no-fault no-ops, but SSE's MMX-state conversion forms are still refused because MMX is unsupported; the SSE2 witness is an architecturally invalid memory-operand MASKMOVDQU encoding. The legacy RCP and RSQRT forms execute as approximations inside Intel's published relative-error bound, but their VEX forms remain refused. SSE3 is not reported although its horizontal and add-subtract forms execute, because FISTTP, MONITOR, MWAIT, and the legacy LDDQU, MOVDDUP, MOVSLDUP and MOVSHDUP forms do not; their VEX forms execute. SSSE3 is not reported although all its XMM forms exist, because its MMX forms do not, and SSE4.1 and SSE4.2 are not although every one of their instructions exists, because software checks others first (Intel SDM Vol. 1, 12.12.2 and 12.12.3): SSE, SSE2, SSE3 and SSSE3 before SSE4.1, and SSE, SSE2, SSSE3 and SSE4.1 before the SSE4.2 string compares and PCMPGTQ. CRC32 needs only the SSE4.2 bit, which covers the whole feature and so stays clear. POPCNT has a feature bit of its own, which is reported; Intel also has an application check SSE4.2 before it, so a guest that does will not use it. BMI1 is complete — ANDN, BEXTR, BLSI, BLSMSK, BLSR and TZCNT all execute — so leaf 7 subleaf 0 now reports its EBX bit 3. Leaves 2 through 6 answer zero because Xenora models no cache descriptors, topology, monitor or power state. BMI2 is still unreported: all its defined forms now execute, but the CPUID bit stays clear pending independent acceptance, and a reserved VEX.L=1 PDEP encoding remains refused as the inline witness. Other leaf-7 features such as AVX2, ADX and SHA also stay clear with refused witnesses. The x87 FPU is not reported although FNINIT exists. MMX, FXSAVE and SYSRET are absent too.
- The table is therefore truthful about Xenora, not plausible as hardware: every real 64-bit processor reports the FPU and SSE2. A guest that tests a bit before using a feature avoids it; a guest that assumes SSE2 because it runs in 64-bit mode still gets every form that exists and an illegal-instruction exit for one that does not.
- A leaf that is not listed returns zeros, whatever the subleaf. Intel processors answer a leaf above the highest basic one with that leaf's data instead; software is expected to read the highest leaf first.

`xenora_loader::cpu::cpuid` is the one copy of the table. A runtime service that reports processor features should read it rather than keep its own list.

`tests/cpu_features.rs` pins every leaf in both engines. For each reported feature it requires the feature's whole instruction set among the fixtures that `tests/x86_integer.rs` executes. The exceptions are CMPXCHG8B and CMPXCHG16B: that reference does not model their 8- and 16-byte operands, so `tests/x86_cmpxchg_pair.rs` and the SDM known answers run them instead. RDTSC, the instruction of TSC, and RDTSCP are among those fixtures; see "Guest time-stamp counter, RDTSC and RDTSCP". For each feature software commonly tests that is not reported, it holds one instruction of that feature that both engines must refuse, or, for SSE4.1 and SSE4.2, the instruction list and the prerequisites that are not reported. To report a new feature: implement all of its instructions, remove its witness, add its instruction list to the reported set, then set the bit. The pairing of instructions with feature bits follows the Intel SDM; nothing was compared with a processor.

## Guest time-stamp counter, RDTSC and RDTSCP

RDTSC (`0F 31`) loads the guest time-stamp counter into EDX:EAX. EDX takes bits 63:32 and EAX bits 31:0, and bits 63:32 of RAX and RDX are cleared. No flag changes (Intel SDM Vol. 2B, "RDTSC"). CPUID leaf 1 reports TSC (EDX bit 4), which the SDM defines as RDTSC being supported. RDTSCP (`0F 01 F9`) produces the same counter result, additionally returning IA32_TSC_AUX in ECX with bits 63:32 of RCX cleared. Xenora, acting as the privileged environment, fixes that synthetic auxiliary value to zero and exposes no MSR write interface. CPUID leaf 0x8000_0001 reports RDTSCP (EDX bit 27) because that complete local contract is implemented.

The counter is Xenora's own. It is neither a host timer nor derived from one, so the values a guest reads cannot depend on the host's timer frequency. Issue #973 reports that frequency changing with code signing on one Apple M4 Pro; Xenora has not reproduced that.

- **Where it lives.** There is one counter per guest address space, in `GuestMemory`, and every guest thread of the process reads it. It is not in `CpuState`, because exception dispatch and scope handlers restore register states saved earlier, which would rewind a counter kept there.
- **Start value.** 0 when the address space is created.
- **Progress.** Each RDTSC or RDTSCP returns the current value, then adds 1 modulo 2^64. Nothing else advances it: no other instruction, no step or block count, and no host time. `GuestMemory::advance_time_stamp_counter_to` moves it forward to a larger value and ignores a smaller one. Only tests call it today, to start near a boundary.
- **Monotonicity.** Two reads in one address space return strictly increasing values until the counter wraps from 2^64 − 1 to 0. That holds in program order on one thread, and in scheduling order across threads. From 0, at one read per nanosecond, the wrap would take about 584 years.
- **Determinism.** The values depend only on the guest's instructions and the order in which the deterministic scheduler interleaves its threads. The interpreter and the DBT therefore read the same sequence. The DBT lowers neither RDTSC nor RDTSCP to ARM64 but calls the shared semantics in `x86_exec.rs`.
- **Frequency.** None. The counter counts RDTSC/RDTSCP executions, not time. The difference between two reads is the number of reads in between, not a duration. CPUID reports no counter frequency. The leaves that would describe one, 0x15 and 0x16, and the invariant-TSC flag in leaf 0x8000_0007 are above the highest leaves, so they read as zeros.
- **Relation to the guest clock of #204.** None. The guest clock behind `QueryPerformanceCounter` (10 MHz, in `services.rs`) and this counter never read each other. A guest that calibrates the counter against `QueryPerformanceCounter` measures how often it read RDTSC or RDTSCP. Whether guests need the counter to advance with guest time is unknown and remains a research task. A runtime that owns a guest clock could later move the counter forward with `advance_time_stamp_counter_to`.
- **Not modelled.** CR4.TSD, which restricts these instructions to privilege level 0 when set, is not modelled; they behave as with the flag clear. Nor is the model-specific register that holds the counter, any way to write it, or any way to change IA32_TSC_AUX from zero. The SDM states that neither instruction is serializing and describes RDTSCP's partial ordering; here every instruction completes before the next starts (see "Memory ordering and fences"), so those out-of-order caveats add no visible effect.

`tests/time_stamp_counter.rs` crosses the low-word rollover, from 0x7_FFFF_FFFE to 0x8_0000_0000, in both engines, including a sequence that interleaves RDTSC and RDTSCP and checks the zero ECX result. It does so once within one translated block and once with one instruction per dispatch. It also covers the start value, the wrap, a restored register state and a second thread continuing the sequence, and a guest that tests the TSC bit before reading. `tests/x86_integer.rs` runs both instructions against their text-only reference from random counter values. After every fixture instruction it checks that only those reads moved the counter. The implementer also wrote these expectations, so independent review is still required. Nothing here has been compared with x86 hardware.

## Rejected on purpose

LOCK except as described above, F2 or F3 where it is neither PAUSE nor part of a declared form, F2 combined with F3, an ignored segment override after FS or GS, 16-bit stack and branch forms, 16-bit BSWAP and MOVSXD, bit tests of memory by a register index, REPNE on MOVS, STOS and LODS, every x87 instruction except FNINIT, MMX, the VEX RCP and RSQRT forms, FISTTP, MONITOR, MWAIT, and the legacy LDDQU, MOVDDUP, MOVSLDUP and MOVSHDUP forms from SSE3, the MMX forms of SSSE3, SSE4a, VEX/EVEX AES, SHA, VEX except as described above, EVEX and XOP. The legacy PCLMULQDQ accepts every imm8 because SDM Table 4-13 ignores all bits except 0 and 4; its VEX form executes as the same carry-less product with the first source in VEX.vvvv. The DBT also refuses raw SYSCALL.


## CPU semantic expansion audit

The first AVX2 batch widens 73 existing registry rows from 128-bit-only to
128- and 256-bit operands. It adds 359 assembly cases. Opcode-slot counts
stay constant because the vector-length predicate belongs to an existing row.
The current CPU inventory omits that predicate, so its slot total alone cannot
measure this expansion.

Identification and decoding follow the generated VEX table. Interpreter and
dynamic binary translator execution use the same software vector operations.
Vector VEX forms use the DBT helper, with no direct ARM64 NEON lowering. The
scalar BMI2 SHLX, SHRX, SARX, RORX and MULX forms are the present exception:
the DBT lowers their decoded 32- and 64-bit register and memory-source forms
directly to ARM64 variable-shift, rotate-immediate or unsigned multiply
instructions, preserving the operand-width count masks, zero-extension,
implicit-RDX multiplication and destination aliasing. Assembly-text references and
explicit signed-multiply boundary values check architectural results
separately from execution. Independent acceptance of the full expanded set
remains pending.

The remaining extension work has these implementation dependencies.

- Gather needs vector-index SIB decoding and restartable per-lane destination
  and mask updates on faults.
- Masked loads and stores need enabled-element address and permission checks.
- Per-element variable shifts and whole-YMM permutations need dedicated
  operations. Existing F128 bitwise lane movement can serve integer lane moves.
- FMA3 is complete: `softfloat::fused_multiply_add` forms the exact product and
  rounds once, and `x86_float::fused` applies the three orderings and the
  alternating families. Its CPUID bit stays clear until independent acceptance.
- F16C conversions have an exact binary16 primitive and bit-exact vectors; independent acceptance and CPUID reporting remain open.
- F16C needs binary16 conversion and its DAZ, FTZ and rounding-control rules.
- BMI1 is now complete and every defined BMI2 form — SHLX, SHRX, SARX, RORX, BZHI, MULX, PDEP and PEXT — has its architectural flag rules. MULX multiplies the unsigned ModRM r/m operand by RDX into two destinations: the high product goes to the ModRM register and the low product to VEX.vvvv, with no flags written, and an identical first and second operand keeps the high half. PDEP (VEX.F2.0F38.F5) deposits consecutive low VEX.vvvv bits into the ModRM mask's set positions, while PEXT (VEX.F3.0F38.F5) compresses the masked VEX.vvvv bits into low positions. CPUID still withholds the BMI2 bit pending independent acceptance; leaf 7 subleaf 0 is now exposed with only BMI1, and leaves 2 to 6 return zeros because Xenora models no cache, topology, monitor or power state.
- XSAVE, XRSTOR and XGETBV need a coherent guest XCR0 policy, CPUID state
  enumeration, save-area validation and extended exception-context handling.

CPUID continues to withhold these incomplete feature groups. No speedup is
claimed. Direct host lowering requires measurements and semantic equivalence.
The architectural reference is the public [Intel instruction-set manual](https://cdrdv2-public.intel.com/843829/325383-sdm-vol-2abcd-dec-24.pdf).
