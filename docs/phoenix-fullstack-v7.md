# Phoenix V7: full-stack recovery gates

Base: `7e6893cdff2746dd30a0465b8a43b1ca7feb3e78`.

Actual changes: static-sampler records in the RTS0 model/codec (52 bytes, 64-record cap),
validated XG linear/tiled subresource copies using the existing host layout, experimental
DXGI 30 UINT layout and distinct metadata-only SRV. Static sampler execution and UINT
shader consumption remain unsupported; no success is manufactured for either.

Reference reading (independent implementation, not source imported):
- https://github.com/VGLALALA/ReVictory-RDNA3/blob/9e02f5213fe87d38d1837003e6244e035b13b74e/crates/victory-shader/src/native.rs — native stage/resource metadata.
- https://github.com/gamingwithhomie/larp/blob/d7f8ad668bff0e1f1770e1aeb8ab02bf4a37e9ad/crates/larp-hle/src/modules/xg.rs — XG copy ABI.
- https://github.com/lobomfz/VIctory-xmem/blob/8c4e6633098326b94873f86140974306824b0cce/crates/victory-hle/src/modules/xmem/bind.rs — shared backing and invalidation.
- https://github.com/ReTerryDavis/ReVIctory/blob/985d218aefff00dcafc3327a280ad5cad5a252fc/crates/victory-hle/src/modules/xg.rs — copy directions, pitch and subresource handling.
- https://github.com/Lesloo/longroad/blob/f1b255c090e9671365033f7b421c43868ba6a446/crates/longroad-shader/src/emit/wave32.rs — lane uniformity and wave-size safety.
- https://github.com/Androtim/MiniVI/blob/a85e32f256833cf932aa4b217b16bdea1a263a55/crates/victory-shader/src/emit/lower/post_dom.rs — CFG region analysis.

Acceptance gates (not percentages):
1. CPU/DBT: workspace CPU tests, differential flag/memory/exception and concurrent execution witnesses; no change to CPU semantics for an upstream XG null return.
2. Runtime: import binding, TLS, supported services and explicit unsupported diagnostics; no fabricated GDK results.
3. Memory: alias/remap/release regressions, checked texture upload and sparse residency; no new bypass of permissions.
4. D3D12 initialization: device, queue, fence, root codec and actual HRESULTs; static sampler metadata is not execution.
5. D3D12 resource initialization: successful XG copy and UINT descriptor creation with actual bytes, bounds and distinct format.
6. RDNA2/MSL: native program extraction is not translation. Need real stage ABI, resource identities, wave64 semantics and instruction lowering with differential tests.
7. Metal pipeline: executable VS/PS from guest programs, correct stage I/O, sampler and resource binding, render target state; no placeholder PSO.
8. GPU execution: guest command recording/submission, resource synchronization, completed draw, readback and real present. Authored fixtures are separate from guest results.
