# Vertical acceptance

Vertical acceptance runs original guest programs through Xenora's production
crates and checks what they computed. The milestones are numbered V1 to V8.
The code is in [`tests/acceptance`](../../tests/acceptance). Every result is
synthetic: no Xbox hardware, commercial title or comparison with x86 hardware
is involved, and no milestone has had independent review yet.

## Running

The workloads run as ordinary tests:

```sh
cargo test --locked -p xenora-acceptance
```

The same workloads write machine-readable evidence:

```sh
cargo run --release -p xenora-acceptance -- v1 --report artifacts/acceptance/v1.jsonl
```

Each line is one JSON object with the milestone, fixture, case, engine, runtime
configuration, GPU backend, expected and actual results, cleanup, limitations,
status, failure class and detail, blocker URL, source commit, dirty-tree flag,
host architecture, macOS version, processor and build profile. The runner exits
with status 1 if any record failed.

## Statuses

| Status | Meaning |
| --- | --- |
| `pass` | Matched the independently derived expectation. |
| `fail` | Did not match. The gate fails. |
| `blocked` | Failed exactly as a tracked missing contract predicts. The case is not verified. |
| `resolved` | A blocked case now succeeds. The gate fails until the blocker marker is removed. |

A blocker names its issue, the failure class and text the failure must contain,
such as the bytes of the missing instruction. Any other failure of the same
case is reported as `fail`.

## V1: dual-engine CPU execution

[`fixtures/pe/acceptance-cpu`](../../fixtures/pe/acceptance-cpu) is an original
freestanding x86-64 program in C. The harness enters its dispatcher with the
Win64 calling convention and a halting return address.

| Workload | Coverage |
| --- | --- |
| `integer` | 8 to 64-bit arithmetic, 128-bit multiply and add, division, shifts, rotates, bit scans |
| `branches` | Jump table, loops, signed and unsigned comparisons |
| `calls` | Recursion, indirect calls, stack arguments, a 2 KiB frame |
| `addressing` | Scaled indexing, unaligned access, `REP STOSB`/`MOVSQ`, locked operations |
| `scalar-float` | Scalar SSE arithmetic and conversion, signed zero, subnormals, the x86 default NaN |
| `sse2` | Packed integer and single-precision operations |
| `avx2` | 256-bit integer and single-precision operations |
| `fma` | Fused results that differ from separately rounded ones |
| `state` | MXCSR rounding modes, carry and borrow chains, status flags, the direction flag |

Each workload runs on one edge-value input set and three seeded sets, on four
engines: the interpreter, a cold DBT, the same DBT warm, and a DBT with block
linking disabled. A case passes only if

- the output words equal those of
  [`cpu_oracle.rs`](../../tests/acceptance/src/cpu_oracle.rs), which computes
  them on the host without Xenora's decoder or semantics;
- the Win64 nonvolatile registers, RSP, the MXCSR control bits and the
  direction flag come back unchanged; and
- every engine ends with the same exit reason, retired instruction count, CPU
  state and guest memory as the interpreter.

Six controlled faults check the classification, that RIP names the faulting
instruction, and that earlier stores are committed while later ones are not:
an unmapped read, a write to read-only data, execution of a data page, a divide
by zero, a misaligned `MOVAPS` and `UD2`.

The fixture is rebuilt and compared byte for byte with
`fixtures/pe/acceptance-cpu/build.sh --check`, which needs a native ARM64 clang
and lld-link.

### Blocked V1 cases

| Cases | Issue |
| --- | --- |
| `vex256-logic`, `vpmovzxbw-ymm`, `vpmovsxbw-ymm`, `vpalignr-ymm`, `vpblendw-ymm` | [#1602](https://github.com/ranveersoni98/Xenora/issues/1602): AVX2 256-bit forms are illegal instructions |
| `pushfq` | [#1603](https://github.com/ranveersoni98/Xenora/issues/1603): `PUSHFQ` is an illegal instruction |

### Not covered by V1

Exceptions, threads, imports, x87 and MMX, self-modifying code and comparison
with physical x86 hardware.
