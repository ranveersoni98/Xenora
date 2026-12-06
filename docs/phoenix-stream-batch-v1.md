# Phoenix: streaming, aliasing and native shader work

Reference snapshots inspected (design comparison only; no code vendored):
- https://github.com/gamingwithhomie/larp/blob/33974a0ba4cc8adea01966f8301bd421e673e2d6/crates/larp-hle/src/modules/dstorage.rs — request layout, file/memory source, completion ordering.
- https://github.com/gamingwithhomie/larp/blob/33974a0ba4cc8adea01966f8301bd421e673e2d6/crates/larp-hle/src/modules/dstorage/destinations.rs — future destination-lifetime tracking.
- https://github.com/lobomfz/VIctory-xmem/blob/8c4e6633098326b94873f86140974306824b0cce/crates/victory-hle/src/modules/xmem/bind.rs — mapping lifecycle; do not infer replacement/unmap ABI.
- https://github.com/VGLALALA/ReVictory-RDNA3/blob/9e02f5213fe87d38d1837003e6244e035b13b74e/crates/victory-shader/src/dxil.rs — distinguish public envelope from opaque console extras.
- https://github.com/ReTerryDavis/ReVIctory/blob/985d218aefff00dcafc3327a280ad5cad5a252fc/crates/victory-loader/src/stream_limits.rs — title-specific patches are deliberately excluded; use runtime-owned budgets.
- https://github.com/Lesloo/longroad/blob/f1b255c090e9671365033f7b421c43868ba6a446/crates/longroad-shader/src/emit/wave32.rs — lane uniformity and barrier analysis, not an MSL implementation.
- https://github.com/Androtim/MiniVI/blob/a85e32f256833cf932aa4b217b16bdea1a263a55/crates/victory-shader/src/emit/lower/post_dom.rs — CFG post-dominator analysis for later shader lowering.

This batch implements bounded synchronous-at-submit file/memory transfers and RFC 1950 zlib, retained file backing, status failure propagation, generic explicit stream admission, cross-page alias regression, and DXIL envelope discrimination. It does not implement BCPack, page-list destinations, asynchronous IO, remapping of live aliases, native XDAT/XBCH extraction, new RDNA2 instruction semantics, or new Metal dispatch. No title offsets, shader replacements, or executable modifications.

Next gates: record request metadata; confirm first successful file transfer and status marker; validate native shader stage, exact code range and resource ABI from authorized fixtures; decode into existing RDNA2 IR; reject unsupported instructions; check EXEC masks, wave width, LDS, barriers and resource bindings; run authored native Metal compute and graphics tests; require actual guest command submission and completion before reporting a frame.
