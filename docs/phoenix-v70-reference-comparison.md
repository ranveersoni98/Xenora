# Phoenix V70 reference comparison (bounded, evidence-class U)

Date: 2026-12-09. Method: GitHub REST API repository metadata (availability,
license SPDX, fork parent, push date, size) plus `git/trees` file listings and
raw file headers for three repositories. No code was copied. README/demo
claims were not treated as compatibility evidence.

## Repository availability and licenses

| Repository | Accessible | License (API) | Fork of | Notes |
|---|---|---|---|---|
| utkarshxdev/xcl-mac | yes | GPL-2.0 | no | 243 files; `crates/xcl/src/gpu/rdna2*.rs`, `hle/d3d12x/alloc_pool.rs`, `present.rs` |
| paveledits/ScarlettMac | yes | GPL-2.0 | no | metadata only this pass |
| VGLALALA/ReVictory-RDNA3 | yes | GPL-3.0 | no | 535 files; `crates/larp-gpu` (descriptor/pipeline/memory/shader_cache) |
| gamingwithhomie/larp | no response | — | — | API returned no repository (renamed/private); `larpcity/larp` exists as parent of iceboerg00/larp-amd |
| lobomfz/VIctory-xmem | yes | GPL-3.0 | no | 619 files; `crates/victory-gpu`, `crates/victory-hle/src/modules/xmem.rs` |
| ReTerryDavis/ReVIctory | yes | GPL-3.0 | no | metadata only this pass |
| Lesloo/longroad | yes | GPL-3.0 | no | metadata only this pass |
| Androtim/MiniVI | no response | — | — | API returned no repository |
| ByBogdy/victory-bogdy | yes | GPL-3.0 | no | metadata only this pass |
| iceboerg00/larp-amd | yes | GPL-3.0 | larpcity/larp | fork; treat ancestry as the parent project |
| aykhanium/MacBox | yes | GPL-3.0 | no | metadata only this pass |
| 0xjohnnydev/MacBoxGDK | no response | — | — | API returned no repository |

License consequence: Xenora is GPL-3.0-or-later. GPL-3.0 repositories are
adaptable with attribution and recorded source commit. The two GPL-2.0
repositories must not be copied or adapted unless their LICENSE text grants
"or later" rights; the API SPDX id alone does not settle that. Nothing was
adapted in this pass regardless.

## Architectural comparison (headers/trees only, evidence class U)

- **Guest memory (xmem).** VIctory-xmem serves `xmem.dll` "from host memory"
  using host `VirtualAlloc2`/`MEM_RESERVE_PLACEHOLDER` (windows_sys) with 2 MiB
  page and address-bit honoring. Xenora equivalent: `GuestMemory` region map
  with per-kind byte budgets (`crates/loader/src/memory.rs`). Difference:
  their host API is Windows; Xenora is native macOS ARM64 and cannot use it.
  The transferable idea is only the constraint list (alignment, page size,
  address-bit limits), which Xenora already models in its allocator.
- **Descriptor heaps.** larp-gpu documents view descriptors at 32 bytes and
  sampler descriptors at 16 bytes (RDNA2 sizes), handles as plain addresses.
  Xenora matches (8-dword view slots, 4-dword sampler slots,
  `PHOENIX_V44_DESCRIPTOR_DWORDS`). Difference: larp-gpu performs "offline
  translation" clamping to a probed heap null slot
  (`host::probe_view_limit`, `emit::set_view_heap_limit`); Xenora instead
  rejects out-of-range slots at draw resolution. Clamping to a real null
  descriptor would change invalid-slot behavior and needs its own evidence
  before adoption; Xenora currently keeps strict rejection.
- **Shader translation.** xcl-mac has `gpu/rdna2.rs` + `rdna2_spec.rs` +
  `rdna2_xbox.rs` (already noted in `docs/phoenix-native-v9.md` for VOP3
  literal framing). Xenora's decoder is generated from the pinned AMD XML
  snapshot plus authored semantics; no equivalence is claimed either way.
- **Pipeline creation/caching.** larp-gpu and victory-gpu both split pipeline
  code into `make/host/created/blobs` (larp) and `make/host/prepared/library`
  (victory) modules with a shader cache. Xenora has one explicit-ABI path
  (`phoenix_v46_create_explicit`) plus prepared-pipeline caching in
  `crates/metal`. The split suggests separating blob preparation from host
  object creation; Xenora currently couples them in Slot86, which made the
  COM-capacity failure mode (prepare succeeds, object allocation fails)
  possible. No code taken.
- **COM/object lifetime.** No repository header read this pass establishes a
  different lifetime model; Xenora's refcount-driven destroy on Release
  (`destroy_rdna2_pipeline`) matches the D3D12 contract shape.

## Xenora gaps this comparison does not close

Descriptor null-slot clamping, host-API memory reservation, and any
demo-claimed compatibility remain unverified for Xenora. The comparison only
identifies prior-art shapes; each adoption would need its own public-spec
evidence, authored fixtures, and license review per AGENTS.md.
