# Phoenix graphics V5

Based on PR #2481 head 68f86be24dde5b223fb94478e91f10ca5b580b9a and the 2026-12-06 12:30 UTC run. Terminal vtable offset 0x1c8 (slot 57), IID ID3D12PipelineState, IllegalInstruction(254). Slot 67 is a related cache path. Return E_NOTIMPL with null output for a valid call; no pipeline object, no claim that the guest will actually fall back. Preserve the working ordinary PSO methods. Descriptor range flag 1 (DESCRIPTORS_VOLATILE) in nonzero register space is admitted as metadata for version 2 COM roots only, not as executable resource binding. Other flags remain rejected by existing policy. No changes to DirectStorage or XG.

Independent reference observations: each of these device modules identifies slots 57 and 67 as precompiled/cache pipeline calls and implements a failure path (MiniVI also explores cache handling). No third-party implementation is copied.
- https://github.com/gamingwithhomie/larp/blob/main/crates/larp-gpu/src/device.rs
- https://github.com/ReTerryDavis/ReVIctory/blob/main/crates/victory-gpu/src/device.rs
- https://github.com/VGLALALA/ReVictory-RDNA3/blob/main/crates/victory-gpu/src/device.rs
- https://github.com/lobomfz/VIctory-xmem/blob/main/crates/victory-gpu/src/device.rs
- https://github.com/Lesloo/longroad/blob/main/crates/longroad-gpu/src/device.rs
- https://github.com/Androtim/MiniVI/blob/main/crates/victory-gpu/src/device.rs

Pending: serializer failure reasons (enable XENORA_ROOT_SIGNATURE_TRACE=1), authentic shader resource binding, wave64 execution, Metal pipeline and guest draw. This is not a complete cache implementation or a first-frame claim.
