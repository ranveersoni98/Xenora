# gfx1030 Wave32 bounded FLAT/GLOBAL memory

The flat memory subset was selected as a candidate. Xenora uses the public
[AMD RDNA 2 ISA](https://docs.amd.com/v/u/en-US/rdna2-shader-instruction-set-architecture)
and its existing pinned AMD XML generator for the FLAT encoding. The lowering
uses device memory reads and writes from the
[Metal Shading Language Specification](https://developer.apple.com/metal/Metal-Shading-Language-Specification).
The implementation and fixture were authored in Xenora. No code, tables, dependencies
or game material from other emulator projects were imported.

The fixture exercises the documented bounded memory contract: the high word of
the 64-bit per-lane address pair selects the input aperture (zero) or the
output aperture (one), the low word is a lane-affine byte offset proven aligned
and in range at compile time, and v0 is the immutable dispatch lane index.
Loads outside the input words read zero; every store footprint is disjoint
across lanes. Neither aperture resembles AMD hardware flat addressing, which
the contract documents as out of scope.

The companion `flat-global-forms.s` encoding-only fixture covers all eight
FLAT/GLOBAL forms and the highest representable VGPR spans. Its addresses are
uninitialized, so it is exercised by the decoder and LLVM, not dispatched.

## Reproduce the encoding

From the repository root with native ARM64 LLVM 23.1.6:

```sh
scripts/assemble-fixture.sh --check
```
