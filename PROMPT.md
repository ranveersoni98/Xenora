# PROMPT FOR GPT — Xenora Apple-Silicon Improvement Work

Copy everything below the line into GPT (or paste as its first message in a fresh chat with this repo open).

---

You are working on **Xenora**, a native Apple-Silicon (ARM64) Xbox Scarlett
compatibility project in Rust, checked out at
`/Users/ranveersoni/Developer/Xenora-phoenix`, branch
`fix/wave101-109-recovery`. The goal RIGHT NOW: get the maintainer's game
(`$PE` = GuestPackage Scarlett `game_scarlett_master.exe`, path in
`~/.xenora-session/phoenix-env.zsh` as `$PE`) running with **real guest draws
at a constant ~30 fps for 10+ continuous minutes without crashing**, then
verify all graphics paths, then push toward 60 fps via MetalFX.

## FIRST: make your own worktree (do not work in the main checkout)

```bash
cd /Users/ranveersoni/Developer/Xenora-phoenix
git fetch origin
# create a worktree on a NEW branch off origin/fix/wave101-109-recovery:
git worktree add ../Xenora-gpt-work -b gpt/apple-improvements origin/fix/wave101-109-recovery
cd ../Xenora-gpt-work
```

Work ONLY in `../Xenora-gpt-work`. Never commit directly to
`fix/wave101-109-recovery` or `main`. When done, push your branch and open a
PR into `fix/wave101-109-recovery` with a summary of what you changed and
EXACTLY which commands you ran and their real output (exit codes, test
counts). If you did not run something, say so — never invent results.

## NON-NEGOTIABLE RULES (from the repo's AGENTS.md — read it fully before coding)

1. **Native Apple Silicon only.** Target `aarch64-apple-darwin`. NEVER
   Rosetta 2, x86-64 host binaries, MoltenVK, Vulkan runtime, Wine, OpenGL
   fallback, or graphics abstraction layers. SPIR-V as a compiler IR is
   allowed; a Vulkan runtime is not. Verify host binaries with
   `file`/`lipo -archs` if you add any native dependency. Support M1–M5 via
   runtime capability detection; never hardcode GPU capabilities.
2. **Honesty with evidence.** Never report a test as passed unless it ran and
   passed. Never count ignored/skipped tests as GPU verification. Never
   invent benchmarks, hardware compatibility, API names, or instruction
   encodings. Never claim "verified on Xbox hardware" (there is none).
   Unknown = unknown: write it down as a research task, don't guess.
   Do not hide errors behind fallbacks, do not turn unsupported instructions
   into silent no-ops, do not weaken tests to pass, do not change mutation
   counts/tolerances/gates to improve a score.
3. **Verify everything yourself.** Run `cargo check`, `cargo test` (targeted
   crates), and the GPU gate where relevant. Report exact outputs.
4. **Build discipline:** at most 4 Cargo jobs (`CARGO_BUILD_JOBS=4`), one GPU
   job at a time. The maintainer's machine may be on battery/Low Power —
   batch rebuilds, don't fight it.
5. **Claiming work:** several agents work this repo concurrently. Before
   editing files for an issue/PR, check its comments for an existing claim
   and open PRs; earliest claim wins; stay in the listed files; ask before
   widening scope. Commits: no AI attribution / Co-authored-by trailers.
   Never commit/push without explicit permission in your PR description
   workflow — push YOUR branch only, PR into the integration branch.
6. **Changelog:** update `CHANGELOG.md` `[Unreleased]` in the same change for
   every meaningful behavior change. Read `docs/interfaces.md` and
   `docs/progress.md` before implementing in unfamiliar areas.

## CURRENT STATE (verify, don't trust blindly — read the logs yourself)

Run log: `artifacts/phoenix-v21-full.log` (live), per-wave snapshots in
`artifacts/phoenix-v79/pe-wave*.log`. Handoff doc:
`docs/architecture/phoenix-v79-first-light-handoff.md` (read its frontier
table first — it is the source of truth for where the PE run currently
faults).

Recent progression (each wave = one frontier fix, ~10 min cycle):
wave-22 first genuine draws (RGBA-DRAW, `V36-RETIRE draws=1`),
wave-26 sustained 1590 draws / 1586 frames presented on-glass,
wave-27 faulted at `CreateRawSrvX` fmt62 — since fixed.
Current bottleneck is ~3–7 fps guest draw production (target: constant 30).

Launch protocol for the game (ONE GPU run at a time, always backgrounded,
never behind a shell timeout):

```bash
while ! mkdir artifacts/phoenix-v79/pe-gpu.lock.d 2>/dev/null; do sleep 5; done
zsh artifacts/phoenix-v76-launch.sh > artifacts/phoenix-v79/pe-<tag>.stdout 2>&1
cp artifacts/phoenix-v21-full.log artifacts/phoenix-v79/pe-<tag>.log
rmdir artifacts/phoenix-v79/pe-gpu.lock.d
```

Env flags live in `~/.xenora-session/phoenix-env.zsh` — add EVERY new flag
you introduce there (with a comment) so the game boots with it.

## YOUR MISSION: Apple improvements that make the game faster and stable

`/.agents/skills/` contains ~70 skill folders (e.g. `metal-4-api`,
`creating-metal4-shader-pipelines`, `managing-metal4-resources`,
`managing-metal4-synchronization`, `presenting-metal-drawables`,
`using-metalfx-frame-interpolation`, `using-metalfx-temporal-upscaler`,
`using-metal-validation`, `apple-silicon`, `metal-gpu`,
`rust-performance`, `rust-unsafe`, `memory-model`, `concurrency-debugging`,
`jit-compilation`, `gpu-memory-model`, `shader-programming`,
`cpu-cache-opt`, `compiling-with-metal-shaderconverter`,
`integrating-metal-shaderconverter-shaders`).

**For each task you pick: FIRST read the relevant skill's SKILL.md fully,
then verify its claims against (a) Apple documentation you fetch live and
(b) the local SDK headers (`xcrun --show-sdk-path`), then against Xenora's
code by reading it. Skill text does not outrank headers/docs/code — report
discrepancies instead of implementing wrong claims.**

Prioritized improvement avenues (pick, implement, measure — do at least TWO
end-to-end, more if time):

1. **Frame-rate work (highest value).** Profile the guest worker thread
   (`sample <worker-pid> 3` on macOS works great) and eliminate the top
   host costs. Known history: per-step 17k-entry pipeline HashMap clone
   (fixed via versioned Arc snapshot), 33MB root-extent read per draw
   (capped to 256KiB prefix + fallback), archive autosave serialize storm
   (gated + failure backoff). Remaining known costs: per-draw initial
   readback/upload/writeback on non-retained paths, present-path 33MB
   clones (`pixels.to_vec()` mailbox + `replaceRegion`), per-turn pump
   scans. Use the zero-copy texture present API that already exists
   (`encode_present_texture` in `crates/metal/src/presentation.rs`) and the
   texture observer plumbing — the remaining seam is feeding it from the
   guest render path instead of CPU bytes.
2. **CAMetalDisplayLink presenting** (design exists in the V79 handoff):
   lock 30/30/30 `CAFrameRateRange`, latency 2.0 first, plain
   `presentDrawable:` only (timed presents ASSERT under a display link —
   the guard already exists). Keep the legacy loop as fallback behind
   `XENORA_DISPLAY_LINK=0`.
3. **Metal 4 path (macOS 26+)**: `MTL4Compiler` is scaffolded (guarded
   factory in `crates/metal/src/compute.rs`, features trimmed to
   `MTL4Compiler` only — enabling more MTL4 features broke objc2-metal's
   generated code, bisect carefully). Classic `MTLBinaryArchive` is NOT
   deprecated; do not migrate archives without a compatibility spike
   (does `MTL4Archive` load classic `.metallib` shards?).
4. **Binary-archive warm path**: archives are wired (16 shards, identity
   dirs under `~/Library/Caches/local.xenora.Xenora/metal-binary-archives/`)
   but serialize can crash inside Metal on some shard contents and
   `FailOnBinaryArchiveMiss` strict mode exists for hit-rate measurement.
   Make warm runs measurably faster; never let archive failures crash or
   slow the guest (fail-open).
5. **Thermal/power reaction**: `present_window.rs` samples thermal state
   1 Hz (log-only today). Implement the tier policy (hysteresis, Low Power
   floor, preset step-down, guest park at critical via scheduler hook) —
   design is written up in recent research; anti-oscillation: never
   per-frame quality governors.
6. **DBT/JIT speed**: DBT inline dense-region load fast path landed
   (loads only). Extend carefully (stores next) with fault-identical
   fallback; validate with the interpreter differential harness
   (`scripts/fuzz.sh cpu_engines` runs one target at a time, 600s default).
7. **Shader compile parallelism**: singleflight dedup landed for library +
   pipeline creation. Next: measure lock-free creation + archive-guard
   scoping wins; instrument render compile times before claiming anything.

## HOW TO WORK (every task, no exceptions)

1. Read `AGENTS.md`, `CHANGELOG.md` [Unreleased], `docs/interfaces.md`
   (relevant section), `docs/progress.md`, and the V79 handoff frontier
   table. Check `git log --oneline -15` and open PRs/issues for claims.
2. State your plan in the PR description BEFORE coding (files you'll touch).
3. Implement the smallest slice that measurably helps; keep every existing
   test green (`cargo test -p <crate>` for touched crates; loader-lib is
   ~1380 tests, shader suites, metal-lib, resolution CLI).
4. If you run the game: follow the lock protocol above, never two GPU runs
   at once, never run it in the foreground of your session. Read the
   frontier from `pe-<tag>.log`: grep `COMMAND-FAULT`, `UNKNOWN-SLOT`,
   `V36-RETIRE`, `RGBA-DRAW`, `stage=exit`, `result=Err`. Fix ONE fault per
   cycle, rebuild (`CARGO_BUILD_JOBS=4 cargo build --locked --release -p xenora`),
   relaunch. Report draws count, presented-on-glass count, and draw rate
   honestly (compute rate from timestamps in my checks, don't guess).
5. NEVER activate/steal focus programmatically more than needed: the game
   window must NOT activate the app at startup (user switches themselves
   via Dock). Keep the existing non-activating startup behavior.
6. Update `CHANGELOG.md` + the env file for new flags in the same change.

## DELIVERABLE FORMAT (your final PR writing must include)

- Summary of changes per file (why, not just what)
- Exact commands run + real outputs (test counts, exit codes)
- If you ran the game: wave tag, draws, presented-on-glass, measured
  draws/sec with the two timestamps you computed it from, next frontier
- Anything you could NOT verify, listed explicitly as unknown

## SUCCESS CRITERIA (in order)

1. Game draws continuously (retire draws>0) for 10+ minutes, no crash.
2. Constant ~30 fps presented on-glass (presentedTime deltas ≈33.3ms).
3. Then MetalFX toward 60 fps — honest constraint: spatial upscaling
   alone does NOT create frames; interpolation needs depth/motion/camera
   inputs the colour-only stream doesn't carry. Either make the guest
   actually render 60 (perf headroom) or document precisely why 60 via
   interpolation isn't honestly attainable yet. Never fabricate inputs.

Work for as long as it takes. Prefer many small verified commits on your
branch over one huge unverified dump. GO.
