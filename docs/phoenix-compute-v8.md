# Phoenix V8 — compute admission and native program validation

This batch targets Slot 62 and the matching public compute creation contract, ACCC/FSPX extraction, and gfx1030 decoder diagnostics. It does **not** implement compute command execution, static sampler lowering, or wave64 translation. Returning a genuine unsupported HRESULT is not a successful PSO creation. XG copy uses narrowed UINT pitch fields; diagnostic values now match actual execution. V7 must already be installed.

Evidence: V7 run at 1,154,606,709 guest steps, 4,199 DirectStorage successes, three root serialization/creation successes, one XG copy, zero frames. Terminal method offset 0x1f0; Slot 67 fallback returned E_NOTIMPL first. Earlier shader records are wave64, and cannot safely be fed to a wave32 fixture ABI.

Reference reading (original implementation; no imported source):
- https://github.com/gamingwithhomie/larp/blob/main/crates/larp-gpu/src/pipeline.rs — extended compute method ABI.
- https://github.com/ReTerryDavis/ReVIctory/blob/main/crates/victory-gpu/src/pipeline.rs — compute prefix and method layout.
- https://github.com/VGLALALA/ReVictory-RDNA3/blob/main/crates/victory-shader/src/native.rs — ACCC/FSPX directory and program registers.
- https://github.com/lobomfz/VIctory-xmem/blob/main/crates/victory-gpu/src/device.rs — slot 62 mapping.
- https://github.com/Lesloo/longroad/blob/main/crates/longroad-shader/src/emit/wave32.rs — wave-size lowering requires semantic validation, not a flag flip.
- https://github.com/Androtim/MiniVI/blob/main/crates/victory-shader/src/emit/lower/post_dom.rs — CFG post-dominance; required for structured control flow.

Next execution gates: actual root ABI and descriptor bindings; per-stage ISA failures; wave64 mask/lane semantics; guest compute and graphics PSO creation; Dispatch and Draw execution; native Metal command completion and real guest presentation. No title-specific patches, fake success or guessed compatibility percentage.
