# Phoenix V10

Native-only continuation of V9. Actual observed failures: 54 shader probes at SOPP 0xbfa00003 (instruction prefetch); three COM root blobs larger than 4096 bytes; XG singleton 3D texture rejection. The patch implements cache hint semantics, shares the existing codec size cap with the COM consumer, and admits a candidate one-texel volume layout. Volume descriptors retain dimension and format, and are not falsely sampled as 2D textures. The volume SRV branch uses public Texture3D view dimension 8 and the existing checked envelope; exact private view ABI remains to be witnessed. General 3D swizzle and volume sampling are not implemented. Distinct-input shader diagnostics are bounded to 1024 hashes. No success-only pipeline objects, title binary patches, Wine, CrossOver, Rosetta, or D3DMetal.

Reference architecture (previously inspected in V9, with new XCL SOPP and Larp/ReVIctory volume layout checks in V10):
- https://github.com/utkarshxdev/xcl-mac/blob/main/tests/data/llvm-amdgpu/gfx10_sopp.txt — instruction-prefetch encoding.
- https://github.com/gamingwithhomie/larp/blob/main/crates/larp-hle/src/modules/xg.rs — 3D dimension and depth-aware subresource layout.
- https://github.com/ReTerryDavis/ReVIctory/blob/main/crates/victory-hle/src/modules/xg.rs — same dimension and depth distinction.
- https://github.com/paveledits/ScarlettMac/tree/main/runtime-preview/perf/patches — wave64 synchronization, queue ordering, upload batching.
- https://github.com/VGLALALA/ReVictory-RDNA3/blob/main/crates/victory-shader/src/native.rs — native stage metadata.
- https://github.com/lobomfz/VIctory-xmem/blob/main/crates/victory-hle/src/modules/xmem/bind.rs — shared memory ownership.
- https://github.com/Lesloo/longroad/blob/main/crates/longroad-shader/src/emit/wave32.rs — cross-half semantics.
- https://github.com/Androtim/MiniVI/blob/main/crates/victory-shader/src/emit/lower/post_dom.rs — control flow analysis.

Still outstanding: general native shader binding, wave64 lowering, executable PSOs, dispatch, resource residency and genuine guest presentation. A successful serialization or decoder probe is not a GPU execution claim.
