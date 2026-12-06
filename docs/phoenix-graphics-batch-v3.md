# Phoenix graphics V3

Observed: 1,221,788,381 steps; 4,199 completed storage transfers, zero reported transfer failures. The terminal raw SRV is format 39, dimension 1, flags 1, extension 0, width 160, count 38. Admit the observed extension only through the same bounded resource/descriptor provenance checks as the existing implementation. Sparse descriptors are admission-only. Preserve all prior DirectStorage logic. Root serializer diagnostics do not change its validation. Extract numeric native code with stage/range checks, but do not translate or execute unverified graphics ABI. Inspect both stages before reporting failure.

Design references (not vendored):
- https://github.com/gamingwithhomie/larp/blob/d7f8ad668bff0e1f1770e1aeb8ab02bf4a37e9ad/crates/larp-gpu/src/descriptor.rs — address-backed descriptor heaps and deferred host publication.
- https://github.com/ReTerryDavis/ReVIctory/blob/985d218aefff00dcafc3327a280ad5cad5a252fc/crates/victory-gpu/src/descriptor.rs — tracking copied descriptors and host heaps.
- https://github.com/lobomfz/VIctory-xmem/blob/8c4e6633098326b94873f86140974306824b0cce/crates/victory-hle/src/modules/xmem/bind.rs — mapping lifetime and invalidation.
- https://github.com/VGLALALA/ReVictory-RDNA3/blob/9e02f5213fe87d38d1837003e6244e035b13b74e/crates/victory-shader/src/native.rs — native record layout and wave metadata.
- https://github.com/Lesloo/longroad/blob/f1b255c090e9671365033f7b421c43868ba6a446/crates/longroad-shader/src/emit/wave32.rs — barrier and wave uniformity analysis (future lowering).
- https://github.com/Androtim/MiniVI/blob/a85e32f256833cf932aa4b217b16bdea1a263a55/crates/victory-shader/src/emit/lower/post_dom.rs — post-dominator analysis (future lowering).
