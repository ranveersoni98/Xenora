# Phoenix V9 — native shader framing and resource recovery

Baseline 741aee959bca693f2536ca2234c1a8bc94540c78. V8 log: 42 ordinary compute PSO calls returned E_NOTIMPL; 14 root signatures created; 3 root serializer bounds failures; 4199 completed storage operations; no guest frames. Terminal failure: XG texture computer rejected DXGI 41 (R32_FLOAT), followed by null object dereference. Large root tables had 197 or 261 ranges. The decoder's leading 0xd580xxxx failures are VOP3 V_NOP markers, not ordinary ALU operations.

Original implementation: decode scalar/vector no-ops with correct instruction length, including literal selectors in unused VOP3 fields; preserve branch boundaries; lower NOPs without touching registers; remove only decoded unreachable NOP padding after ENDPGM. Expand the bounded root codec to 512 ranges per table while keeping payload, cost, overlap and overflow validation. Admit standard 4-byte typed one-texel texture layout candidates and preserve exact format in metadata, without pretending that sampling is supported. Increase the shader bytecode bound to 4096 bytes without raising lifting fuel. Validate FSPX total size. No CrossOver, Rosetta, Wine, DXIL-to-D3DMetal or external binary dependency.

Reference reading (no copied code):
- https://github.com/utkarshxdev/xcl-mac/blob/main/crates/xcl/src/gpu/rdna2.rs — VOP3 literal framing; XCL uses a different host runtime architecture.
- https://github.com/paveledits/ScarlettMac/tree/main/runtime-preview/perf/patches — wave64 cross-half reductions, queue ordering, bounded row-band texture upload; not imported.
- https://github.com/VGLALALA/ReVictory-RDNA3/blob/main/crates/victory-shader/src/native.rs — stage metadata and container structure.
- https://github.com/gamingwithhomie/larp/blob/main/crates/larp-hle/src/modules/xg.rs — texture layout and upload contracts.
- https://github.com/lobomfz/VIctory-xmem/blob/main/crates/victory-hle/src/modules/xmem/bind.rs — alias ownership and mapping.
- https://github.com/ReTerryDavis/ReVIctory/blob/main/crates/victory-hle/src/modules/xg.rs — independent texture model.
- https://github.com/Lesloo/longroad/blob/main/crates/longroad-shader/src/emit/wave32.rs — safe cross-half semantics.
- https://github.com/Androtim/MiniVI/blob/main/crates/victory-shader/src/emit/lower/post_dom.rs — postdominance and control-flow recovery.

Remaining executable gates: actual shader resource ABI, wave64 lane/mask semantics, static-sampler binding, compute PSO/Dispatch, graphics PSO, Metal resource residency and draw/queue completion. Do not mark any as complete based on a decode count or HRESULT fallback. Typed texture views are admission-only. V9 changes no guest executable bytes.
