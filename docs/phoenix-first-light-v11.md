# Phoenix V11 — FIRST LIGHT (partial implementation)

## V10 evidence
- 1,206,594,525 entry steps; terminal COM trap, device slot 108 (0x360).
- 4,199 DirectStorage transfers, 275,147,564 output bytes; no failures/cancellations.
- 15 root blobs created of 15 requests; no XG rejection; 14 XG copies.
- 42 ordinary compute and 42 precompiled compute PSO requests failed; six graphics PSO requests failed. Zero guest frames.
- Mixed integer VOP3/VOP2 operands were the predominant first decode errors. Remaining observed opcode words include 0xf4080202 and 0xc80a0002 (not given invented semantics). SCC1 branch encoding is implemented.

## Implemented in this batch
- Extended allocation query at slot 108, DESC1 72-byte stride and allocation info records 24-byte stride, both sret layouts, checked alignment and offsets, no output/input overlap, explicit unknown-format rejection. Standard conservative MSAA allocation model; private swizzle not verified. Slot25 uses the same MSAA policy.
- Mixed SGPR/VGPR/immediate integer VOP3 shift/add/bitwise semantics; VOP2 mixed shifts; SCC1 control. Existing fixture limitations still apply.
- Native root/resource record metadata retained, explicit SGPR initialization with overlap checks. No guess at guest descriptor addresses.
- Wave64 reference mask/ballot/reduction/exchange and native Metal threadgroup exchange primitives. Explicit complete 64-thread group policy. Bounded native integer ALU compiler that emits executable MSL from actual decoded RDNA2 instructions for the supplied fixture ABI, plus native GPU readback tests. Conservative CFG postdominator analysis is a foundation, not complete divergent control flow lowering.
- Distinct native-program ABI details and exact next failing word windows logged, no success-only PSOs.

## Still outstanding (not claimed complete)
General RDNA2 coverage; full native compute and graphics shader resource ABI; image/interpolation extensions; runtime wave64 control-flow and memory lowering; actual guest PSO creation, dispatch and draw; mesh and indirect execution; complete guest texture binding and synchronization; real PresentX planes, cinematic, audio/video decoding and menu integration. Existing input infrastructure should be linked rather than rewritten. No claim of a guest frame or cinematic until observed.

## References (independently implemented; no third-party source imported)
- https://github.com/utkarshxdev/xcl-mac/blob/edfc2354b71a4613ac97bb5d7585f3159c7393f9/crates/xcl/src/hle/d3d12x/device_x.rs — slot108 and record widths.
- https://github.com/ReTerryDavis/ReVIctory/blob/985d218aefff00dcafc3327a280ad5cad5a252fc/crates/victory-gpu/src/device.rs — slot108 cross-check.
- https://github.com/VGLALALA/ReVictory-RDNA3/blob/9e02f5213fe87d38d1837003e6244e035b13b74e/crates/victory-shader/src/native.rs — FSSM root/resource metadata.
- https://github.com/Lesloo/longroad/blob/f1b255c090e9671365033f7b421c43868ba6a446/crates/longroad-shader/src/emit/wave32.rs — cross-half synchronization constraints.
- https://github.com/Androtim/MiniVI/blob/a85e32f256833cf932aa4b217b16bdea1a263a55/crates/victory-shader/src/emit/lower/post_dom.rs — CFG and post-dominator concept.
- https://github.com/gamingwithhomie/larp/blob/ddee671b4c932397466df3bd12fb7217029664ab/crates/larp-gpu/src/pipeline/make.rs — first-use pipeline readiness (future integration).
- https://github.com/lobomfz/VIctory-xmem/blob/8c4e6633098326b94873f86140974306824b0cce/crates/victory-hle/src/modules/xmem/bind.rs — mapping lifetime (future integration).
- https://github.com/paveledits/ScarlettMac/blob/1fb9f2c270be00f86016901be3f6c38b527ec338/docs/compatibility.md — black-frame and display-plane validation (future integration).
