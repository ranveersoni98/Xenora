# Horizontal image instruction experiments

This offline package prepares discriminating measurements for five unresolved
RDNA2 image instructions. It generates instruction payloads and classifies
externally collected readbacks; it does not execute AMD instructions or add
Metal instruction support. No AMD execution evidence has been collected. This package changes no
production decoder, translator or coverage status. The separate
[fork checkpoint summary](../research/fork-graphics-shaders-2026-12-01.md)
records the larger contribution and its remaining integration work.

## Run locally

From the repository root, using Python 3.11 or later:

```sh
python3 scripts/probes/horizontal_images.py plan --output artifacts/horizontal-plan.json
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/probes -p 'test_horizontal_images.py' -v
```

The planner can also write to standard output by omitting `--output`. Output
files are created exclusively: an existing file is never overwritten. The
parent directory must already exist. The generated plan has `status: not_run`.
The unit tests use synthetic observations to test the analyser; they are not
AMD measurements or native Metal validation.

An external hardware runner can populate the capture schema printed in the
plan. Analyse its JSON with:

```sh
python3 scripts/probes/horizontal_images.py analyze capture.json --output artifacts/horizontal-analysis.json
```

A unique match among the listed models is called `hypothesis_match`. Ambiguous,
unrecognized, missing or invalid observations do not produce a successful
analysis exit status. A match does not authenticate the capture, certify an
instruction, or update the coverage registry. Device identity, descriptors and
execution provenance are supplied by the runner and need independent review.

## Five selected forms

The payloads use DIM2D, UNORM=1, DMASK=1, VADDR=v0, VDATA=v16,
SRSRC=s[0:7], no sampler and no extension/status/cache flags. For mip forms,
v2 supplies the level after v0=x and v1=y. These are eight-byte instruction
fragments, not complete shaders or a validated hardware launch ABI.

| Form | Opcode | Little-endian instruction bytes |
| --- | ---: | --- |
| IMAGE_LOAD_BY2 | 66 | `08 11 08 f1 00 10 00 00` |
| IMAGE_LOAD_BY4 | 67 | `08 11 0c f1 00 10 00 00` |
| IMAGE_LOAD_MIP_BY2 | 74 | `08 11 28 f1 00 10 00 00` |
| IMAGE_LOAD_MIP_BY4 | 75 | `08 11 2c f1 00 10 00 00` |
| IMAGE_STORE_BY2 | 82 | `08 11 48 f1 00 10 00 00` |

AMD's [machine-readable ISA](https://gpuopen.com/machine-readable-isa/) establishes
these identities and bit fields. The RDNA2 XML SHA-256 remains
`d671ecbc36543674ab59e9b2feffd56718fd2137e7ad913c314f2e2508b9f4f7`,
matching the [checked-in snapshot](../../crates/isa/data/rdna2.jsonl).
The ordinary LOAD, LOAD_MIP and STORE control encodings were independently
checked with native ARM64 LLVM 23.1.6 targeting gfx1030. LLVM does not assemble
the five horizontal mnemonics in that version. Ordinary-control agreement is
not a horizontal-instruction execution oracle.

## What the experiment distinguishes

The proposed resource is R32_UINT, identity channel selection, a 256×32 base
level and a complete nine-level mip chain. Every texel has a distinct raw tag
identifying its mip, row and column. Each instruction runs at x=4 through 11,
y=2; mip forms run at both level 0 and level 2. This gives 56 cases.
The listed footprints remain in bounds for every proposed model.

The analyser records which of v16..31 changed and maps returned tags directly
to source coordinates. It does not derive observations from a guessed mapping.
It then compares three candidate coordinate anchors, each with every element
permutation:

- Consecutive texels starting at x.
- An N-wide group starting at x rounded down to a multiple of N.
- An N-wide group starting at N*x.

These hypotheses are not exhaustive. Changed-register counts outside the
candidate model, unexpected values and different mappings across cases remain
observable and cannot be promoted to support. The captured register window is
an experimental bound, not a proven maximum result span. DMASK=1 alone does not
establish how many registers these instructions write.

Loads and stores are measured independently. Each store starts from a fresh
resource with its own initialization control. Its source registers contain
different tags; the whole mip chain is read back through ordinary image loads.
This exposes wrong addresses, source ordering and unintended writes. A
horizontal-load/store round trip could conceal two cancelling errors and is
not used as evidence.

## Hardware work still required

A future runner needs public, reviewed descriptor and launch-ABI construction
for an actual gfx103x device. Record the device and driver, complete executed
kernel, raw eight-word resource descriptor, waits/completion procedure and
pre-instruction state. Use one active lane in an isolated dispatch and preserve
all captured words. Check initialized resource data through ordinary loads
before each run; load cases may share a control only while that resource remains
unchanged. Reset before every store. Record the whole affected allocation
and any additional register guards available to the runner.

Resource format, channel selection and mip range are descriptor properties;
the instruction payload does not establish them. The analyser checks its
bounded capture schema but cannot independently prove the uploaded descriptor,
actual execution or absence of writes outside the captured region. Keep raw
artifacts alongside any analysed report. Each case records the SHA-256 of its
complete kernel; preserve that kernel as an external artifact. Comparing supplied
instruction bytes with the plan is not proof that those bytes executed.

Before implementing a form, review these observations independently and settle
its coordinate anchor, element ordering, written register span and wait rules.
Wider masks, formats, dimensions, faults and operand modes require separate
work. No observation on a desktop RDNA2 device establishes Xbox behavior.
The source [fork inventory](https://github.com/dev-erik/Xenora/blob/227edde969c06a2646ea9f98a2721c8cbd47e050/docs/shaders/memory-final-forms.md)
and [deeper source review](https://github.com/dev-erik/Xenora/blob/227edde969c06a2646ea9f98a2721c8cbd47e050/docs/research/s3-final24-deep-review.md)
record the preceding research. Their implementation counts belong to that fork
checkpoint and do not describe the upstream branch.

## Verification scope

The test suite checks explicit synthetic answers, alternative mappings,
inconsistent mip behavior, unexpected store writes, preserved sentinel
collisions and malformed captures. Run it with the command above. These checks
exercise offline analysis and cannot establish actual AMD behavior.

The instruction fields were independently compared with the pinned AMD snapshot;
ordinary controls were assembled with native ARM64 LLVM 23.1.6 for gfx1030.
Specification and code-quality reviews of the original offline package resolved
their findings before this extraction. No instruction acceptance is implied.
