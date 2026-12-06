# Phoenix graphics V4

V3 log: 1,221,987,639 steps, 4,199 completed DirectStorage requests, 0 reported failed transfers, 0 frames. V3 raw descriptor admitted. Terminal XG failure: 1x1 RGBA8 (format 28), flags 0x300000, layout 0, one layer/mip/sample. XG creation returned E_NOTIMPL; subsequent null dereference. Root creation rejected 0x801 (938) and 0x1 (31). Numeric shader extraction reported VS 384 bytes and PS 256 bytes, both wave64; executable lowering remains unverified.

V4 uses a shared experimental layout policy for this single-texel descriptor and existing R8. For unknown layout and 0/4 KiB requested alignment it selects the existing 4 KiB standard mode; explicit 64 KiB uses the existing 64 KiB mode. This is an experimental host layout choice, not measured Xbox ABI evidence. Resource sizing and texture-computer sizing must agree. The strict R8 borrowed SRV is deliberately unchanged. Root object creation admits the public IA bit while retaining all existing structural validation. No fake shader handles, no arbitrary flags, no fabricated frame, no executable patching.

Design references (independent implementation; no vendored code):
- https://github.com/gamingwithhomie/larp/blob/d7f8ad668bff0e1f1770e1aeb8ab02bf4a37e9ad/crates/larp-hle/src/modules/xg.rs
- https://github.com/ReTerryDavis/ReVIctory/blob/985d218aefff00dcafc3327a280ad5cad5a252fc/crates/victory-hle/src/modules/xg.rs
- https://github.com/VGLALALA/ReVictory-RDNA3/blob/9e02f5213fe87d38d1837003e6244e035b13b74e/crates/victory-hle/src/modules/xg.rs
- https://github.com/lobomfz/VIctory-xmem/blob/8c4e6633098326b94873f86140974306824b0cce/crates/victory-hle/src/modules/xg.rs
- https://github.com/Lesloo/longroad/blob/f1b255c090e9671365033f7b421c43868ba6a446/crates/longroad-hle/src/modules/xg.rs
- https://github.com/Androtim/MiniVI/blob/a85e32f256833cf932aa4b217b16bdea1a263a55/crates/victory-hle/src/modules/xg.rs

The reference projects share a texture layout model and select layout by resource usage; they do not establish the private console flags or exact layout of the observed texture. Further work: native shader resource mapping, wave64 lowering, descriptor lifetime and Metal command execution. Those are not claimed fixed here.
