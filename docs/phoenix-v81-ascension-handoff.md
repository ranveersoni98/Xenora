# Phoenix V81 startup and graphics handoff

The checkout started at `90250edf0060501d8525369d33e5f0040ce64e95`. The final changes are local on that same revision. No independent acceptance or Xbox hardware comparison took place. Commercial game execution remains unsupported.

## Latest run and next steps

The traced run was stopped deliberately. Presentation resumed after restoring the Standard16 heap caller at `0x151f75fb4` from the V79 handoff. Four sampled draws to target 7519 had the same uniform black hash `fe9ce3c77ab8a325`. No cinematic, interactive menu or physical input response was demonstrated.

**Start here, in order**

1. Trace the raw pipeline topology subobject for the two deferred handles `0x3ce560000` and `0x3ce570000` in this run. Both failed primitive topology validation. The list sets topology 0x11 before the dropped draws. Pipeline topology and list topology are separate fields. Check `pipeline_stream.rs`, `graphics_pipeline.rs`, `services/d3d12_device/pso.rs` and `graphics/guest_exec.rs`. Verify rectangle completion and varying interpolation against larp `primitive.rs` and `emit/rect.rs` before admitting the pipeline. Do not just label it a triangle.
2. Rebuild once before launching. The tested release predates typed V36 output vectors, flat P0 admission, equivalent sampler sharing and per-target retirement. Check for actual `PHOENIX-MRT-COMMIT` events and trace the composite inputs. The run created 49,940 distinct handles (47,005 single-target and 2,935 five-target). Creation does not prove execution. Of 3,412 ListDxilDraw calls, 2,274 emitted list drop markers. Successful guest five-target writeback remains unverified.
3. Recheck the 204 unmatched sampler rejections after the equivalent-expression fix. Resolve the 204 kind-5 root rejections and 102 unproven descriptor indices at offset 0x78 using producer evidence. Eight unbound scalar loads, six relocation failures and two pixel decode failures remain. The offline census covers only the first 512 distinct captures. Check the remaining Wave64 admission failures separately.
4. Extend resource coverage beyond linear, single-mip, non-aliased CPU-backed targets. V36 multi-target depth, partial scissor, retained targets and guest-backed writeback remain unsupported. Check ordering and visibility before enabling them. The Wave64 compute test is independent of the guest graphics draw path.
5. Follow startup callbacks and fence consumers beyond dispatcher result 1. The log contains 4,226 storage request markers, 11 submits and 11 status polls. Verify completion, dispatch dependencies, media, audio and input separately. No performance conclusion follows from traced runs.

**Evidence** lives under ignored `artifacts/phoenix-v81/`. See `mrt-final.summary`, `mrt-build.log`, `mrt-sha`, `replay2.log`, `wave-gpu.log`, `shader-wave.log` and `retire.log`. The latest focused runs passed 166 shader tests (one ignored), 21 loader tests and four native Metal tests. The mixed-format [29, 28, 28, 28, 28] test uses readback and re-upload for the consuming pass. The Wave64 test checks sparse packed and full-width output across 64 lanes. The integrated release built as ARM64. Final edits have focused coverage only. Keep executable paths private and filter raw logs before sharing. The launcher and backup are local and untracked.

## Earlier implementation and evidence

- **Decoder and translation, local synthetic tests.** Full and packed color exports cover multiple render targets (MRT0 through MRT7). The last export carries DONE. The translator preserves explicit indices, rejects duplicates and disabled rows, and handles the full eight-bit mask without arithmetic overflow. Partial channel masks are recorded only. The Phoenix V36 graphics path now emits indexed packed and full-float colors. The standalone wave compute packet still carries a single color.
- **Native Apple Silicon, local synthetic GPU test.** The prepared Metal pipeline rendered a translated five-output pixel program. The test checked all four pixels of each 2×2 attachment against red, green, blue, yellow and magenta in order. The separate two-target test passed. Neither test passed through guest command recording.
- **Diagnostics.** With `XENORA_SLOT86_TRACE`, failed graphics decoding reports the decoder error and byte length. Suppressed ListDxilDraw calls report the list and both suppression flags. These messages count calls at that site only.
- **Tests.** The scalar emitter tests now check the actual temporary names. The loop test still requires an unproven loop value and checks the complete expression for multiplication by a known finite operand.

## Comparison and scope

The local [larp reference](https://github.com/larpcity/larp/blob/6bf24d1f/crates/larp-shader/src/emit/lower.rs#L415-L441) at `6bf24d1f` (GPLv3) builds an eight-row map and considers compact routing for a matching dense export set. Xenora keeps its explicit direct-index contract. No source was imported. LLVM gfx1030 assembly supplied independent fixture encodings. Agreement with those fixtures is compiler evidence only.

## Earlier startup evidence

The baseline used a release build from the starting revision. The second build included the graphics translation changes and preceded the last Wave64 admission, unpack-helper and diagnostic edits. The raw launch logs, binary hashes and launcher disappeared during workspace cleanup. The observations below are retained summaries. The ignored directory `artifacts/phoenix-v81/` now holds the repeated focused checks. Both parent and worker inherited predicate tracing. The first run was stopped during pipeline warmup. Different sampling windows and concurrent builds preclude a performance comparison.

The identity gate read a nonzero identifier, returned equal_zero=0 and reached dispatcher gate-result=1. The sampled scheduler counter at image offset 0x7c21ba4 tracks the load loop's outstanding jobs. The adjacent word and flag do not establish global completion. A request, submit or poll marker alone cannot prove data visibility or delivery of a callback.

### Sampled counts

| Marker | Baseline | Second run |
| --- | ---: | ---: |
| Distinct created handles, all single-target | 40,312 | 46,237 |
| DirectStorage request markers | 4,200 | 4,200 |
| Queue submissions / status polls | 6 / 6 | 6 / 6 |
| Dynamic scalar memory root rejected | 156 | 192 |
| Dynamic sampler descriptor rejected | 156 | 192 |
| Graphics decode rejected | 156 | 156 |
| Dynamic pixel descriptor rejected | 78 | 78 |

Handles do not identify unique pipeline contents. Rejections count log occurrences. A later sample in the second run showed 2,965 target-count rejections. Pipeline state validation now admits one through eight formats and validates the last active format. The loader tests cover this change. The subsequent integrated run described above exercised the expanded pipeline preparation path.

The preserved pre-campaign sample showed uniform output at target 7507 with hash `fe9ce3c77ab8a325`. Neither measured window established a new frame hash, composite input provenance, cinematic playback, audio, physical input or a working menu. Synthetic controller pulses do not establish interaction. The launcher was subsequently reconstructed from the saved V21 script, the supplied command and observed V76 settings. The original bytes were unavailable. The local backup is `~/.xenora-session/phoenix-v76-launch.sh`. Restore it with `cp ~/.xenora-session/phoenix-v76-launch.sh artifacts/` if needed. Trace attachment formats, descriptor ownership and list bindings through submission before enabling multi-target draws.

### Validation after cleanup

Focused checks passed locally with 269 passed and six ignored, including nine graphics pipeline tests and both native readbacks. The sampler test now compares positive and negative zero with the same upper bound and independently asserts that the default upper bound differs. Workspace checking and test compilation succeeded before the final edits. The full workspace suite did not run. Formatting still reports differences in eight untouched files. Cleanup interrupted that rebuild. The subsequent integrated release succeeded.

## Reproduction

Run from the checkout on native ARM64 macOS. The reconstructed launcher preserves the previous full log with a copy-on-write clone. Use a separate timestamp for each run.

```zsh
cd ~/Developer/Xenora-phoenix
source "$HOME/.xenora-session/phoenix-env.zsh"
export CARGO_BUILD_JOBS=4
mkdir -p artifacts/phoenix-v81
cargo test --locked -p xenora-loader --lib graphics_pipeline::
cargo test --locked -p xenora-decoder -p xenora-shader -p xenora-metal --lib --test graphics --test prepared_mrt --no-fail-fast -- --nocapture
cargo check --locked --workspace
cargo fmt --all -- --check
cargo build --locked --release -p xenora --bin xenora
RUN_ID="$(date +%Y%m%d-%H%M%S)"
XENORA_PREDICATE_TRACE=1 \
zsh artifacts/phoenix-v76-launch.sh \
> "artifacts/phoenix-v81/predicate-${RUN_ID}.log" 2>&1
```
