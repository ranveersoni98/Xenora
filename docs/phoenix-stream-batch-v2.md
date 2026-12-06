# Phoenix streaming v2

Separate queue descriptor accounting from active transfer staging. A queue can admit its declared capacity without allocating its aggregate payload. Each transfer is still limited by V1 MAX_COPY and executes synchronously at Submit. Share one pinned file source per live file object; queued requests retain their own Arc. This avoids one host descriptor per request. Keep explicit submit and cancellation semantics. No silent auto-submission or arbitrary budget increase. Add completion counters and a 4159-request authored regression.

Numeric XDAT / XBCH v3 / FSSM 0x101 census is a separate bounded diagnostic parser. It does not modify authored container interpretation or enable native execution. Stage-specific I/O, resource mapping, wave lowering, Metal binding and dispatch remain to be implemented and validated.

Design references (pinned, not vendored):
- https://github.com/gamingwithhomie/larp/blob/33974a0ba4cc8adea01966f8301bd421e673e2d6/crates/larp-hle/src/modules/dstorage.rs#L530-L664 — active staging versus queue metadata, completion ordering.
- https://github.com/ReTerryDavis/ReVIctory/blob/985d218aefff00dcafc3327a280ad5cad5a252fc/crates/victory-hle/src/modules/dstorage.rs — staging admission and scheduler.
- https://github.com/VGLALALA/ReVictory-RDNA3/blob/9e02f5213fe87d38d1837003e6244e035b13b74e/crates/victory-shader/src/native.rs — numeric directory and native-record format evidence.
- https://github.com/lobomfz/VIctory-xmem/blob/8c4e6633098326b94873f86140974306824b0cce/crates/victory-hle/src/modules/xmem/bind.rs — mapping lifecycle; no speculative live remap in this batch.
- https://github.com/Lesloo/longroad/blob/f1b255c090e9671365033f7b421c43868ba6a446/crates/longroad-shader/src/emit/wave32.rs — future wave and barrier analysis.
- https://github.com/Androtim/MiniVI/blob/a85e32f256833cf932aa4b217b16bdea1a263a55/crates/victory-shader/src/emit/lower/post_dom.rs — future CFG analysis.
