# Phoenix V78 Hypervelocity handoff

## Revision and scope

This campaign started at merge `8d2d24147ca627fe46639c65f61e6019239b0bc6` on `fix/wave101-109-recovery`. The lead synchronized the clean worktree before research or production edits. The tested production revision is `8c9d976c57047e0594943b2ad41ed39229f93b7e`, verified on the remote before this documentation update. The final documentation-only branch tip is reported in the maintainer handoff after its push, because a commit cannot contain its own SHA. The maintainer's `$PE`, environment file, executable and assets were neither executed nor inspected by Codex. Commercial game execution remains unsupported and no Xbox hardware access occurred.

Two research workstreams completed before four isolated implementation workstreams began. [Public GitHub audit](research/phoenix-v78-github-audit.md), [issue coverage CSV](research/phoenix-v78-github-issues.csv), [Apple platform report](research/phoenix-v78-apple-performance.md), [master decision record](architecture/phoenix-v78-hypervelocity-master-report.md) and [machine-readable work ledger](architecture/phoenix-v78-work-items.csv) contain the evidence and dispositions. Raw local baseline and gate logs remain under ignored `artifacts/v78/`.

## Public source coverage and limitations

The eleven requested URLs were all checked on 2026-12-10. R01 larpcity/larp was sampled; R02 gamingwithhomie/larp redirects to R01. R03 utkarshxdev/xcl-mac and R04 paveledits/ScarlettMac have exhausted small issue trackers, but their Rosetta/Wine/CrossOver paths are excluded. R05 ReVictory-RDNA3's tracker was exhausted. R06 VIctory-xmem was sampled. R07 ReVIctory has issue tracking disabled. R08 longroad's small tracker was exhausted. R09 MiniVI redirects to MiniXS and was sampled. R10 victory-bogdy's tracker was exhausted. R11 larp-amd is an R01 fork with partial open issue coverage and exhausted closed coverage. The audit records pinned revisions, URLs, license metadata and exact limitations. Linked pull request discussion and older pages of large trackers were not exhausted. No upstream emulator code was copied. Repository license labels do not clear individual files for adaptation.

The actual host reports Apple M5, macOS 27.3, Xcode 27.2, ARM64, 16 GiB RAM and 16 KiB VM pages. These are direct host queries (evidence class H), not assumed M5 capabilities. Runtime Metal queries and unknown feature rows are in the Apple report. Baseline benchmark timings were collected on battery, so they are exploratory and do not satisfy the project's AC-power protocol; no speedup is claimed.

## Integrated batches

| Lead commit | Workstream and effect | Local validation | Measurement limit |
| --- | --- | --- | --- |
| `769550dea` | Research and baseline work ledger | CSV schema and `git diff --check` | No production change. |
| `26e75910f` | I4: LZ4 compressed blocks decode into the bounded output buffer without a separate block buffer/copy; original mixed-block fixture added | `cargo test --locked -p xenora-streaming` and strict package Clippy passed in lead checkout | Throughput and peak memory not measured; independent acceptance pending. |
| `b68a25235` | I2: reject floating inline constants in integer VOPC compares and misaligned multiword MUBUF loads | Decoder tests and focused independent compare/branch test passed in lead checkout | Full semantic review remains failing on separate mutation/oracle mismatch. |
| `4d72e7472` | I3: correct standard-tile BC block bit positions in native Metal detile kernel | Both formerly failing native byte-readback tests passed in lead checkout with API and shader validation requested | Full GPU gate status and independent tiling review tracked below; no speed metric. |
| `9b8b8e291` | I1 audit outcome recorded; no DBT code changed because no defect or measured improvement was proved | Three focused tests passed in isolated checkout | Broader alias-lifetime and memory-ordering audit remains. |

Documentation commits after the batches update the changelog and work ledger. No implementation workstream pushed independently; the lead reviewed and integrated commits in scope, then pushed the integration branch without force.

## Open defects and next owner

1. **P0, independent semantic review:** `cargo test --locked -p xenora-semantic-review --lib compiler_is_no_more_permissive_than_the_reference_for_each_single_bit_mutation` still fails at byte 27 bit 1 after the decoder fix. The compiler admits `v_add_nc_u32_e64` while the independent reference rejects it. ISA/testing owners should derive the opcode contract from a public primary source and an independent fixture. Do not narrow a valid operation or weaken mutation counting to make the gate pass.
2. **P0, graphics virtual memory:** `cargo test --locked -p xenora-loader --test runtime_file_types wave98_unknown_native_vm_descriptor_is_unchanged` fails: service success versus expected `E_NOTIMPL`. The test descriptor is field-identical to the currently accepted native shape. Graphics/claims owners need a public distinguishing contract before changing admission. Do not use a title-specific workaround.
3. **P1, sustained performance:** no protocol-compliant AC-power before/after benchmark, CPU translation throughput, guest-service overhead, streaming throughput, frame pacing distribution or peak memory comparison was recorded. Performance tooling/graphics owners should use original fixtures, record warm/cold state and thermal conditions, and preserve output hashes.
4. **P1, compatibility completeness:** typed-buffer descriptor metadata has not been accepted as end-to-end draw-time read/write support. Depth, sampler, resource lifetime and format combinations need independent operation-level matrices and native readbacks, not creation-only checks.

## Final verification and gates

The lead built `target/release/xenora` with `CARGO_BUILD_JOBS=2 cargo build --locked --release -p xenora` at source commit `8c9d976c5`. The command exited 0. `file` reported `Mach-O 64-bit executable arm64`; `lipo -archs` returned `arm64`; `otool -L` listed native Apple frameworks and system libraries. This build path is local to `/Users/ranveersoni/Developer/Xenora-phoenix/target/release/xenora`. A final documentation-only commit does not alter the binary. The final remote SHA is verified in the closing checkpoint.

The broad `CARGO_BUILD_JOBS=2 scripts/test-gpu.sh` command exited 101. Its native compute target passed **167 tests**, failed zero, with four ignored; the two pre-change compressed-texture failures are resolved in that target. The script later stopped at `xenora-loader --test graphics_d3d12`: `test_d3d12_indexed_draw_errors` failed with `InvalidGpuAddress` while 11 sibling tests passed. The V77 handoff also listed this graphics failure; the full script did not reach every later target. The focused validation-enabled detile rerun passed two tests in the lead checkout. Neither result certifies every GPU path.

`CARGO_BUILD_JOBS=2 scripts/demo.sh` exited 0: the three original RDNA-to-Metal fixtures matched their reference and known answers. This is synthetic local validation, not Xbox execution.

The pre-change `cargo fmt --all -- --check` failed on widespread formatting. The pre-change independent semantic review had 83 passed, two failed and 13 ignored. After I2, the focused compare/branch test passed but the independent mutation test still failed (byte 27 bit 1). The pre-change Cabinet witness tests had six passed and one ignored. `python3 scripts/audit/status.py --check` and `python3 scripts/audit/runtime_inventory.py --check` passed after integration. Exact raw command output is under ignored `artifacts/v78/`.

| Gate | State | Evidence or limit |
| --- | --- | --- |
| G0 synchronized baseline | PASS | Clean fast-forward to `8d2d24147`, then research commit. |
| G1 eleven repositories | BLOCKED | All URLs disposed; large trackers and linked PR discussions sampled, not exhausted; R07 issues disabled. |
| G2 Apple research | PASS | Official source index and runtime host matrix in Apple report. |
| G3 master report | PASS | Report and CSV work ledger committed before implementation. |
| G4 before measurements | BLOCKED | Five correctness-gated compute fixtures timed on battery; required AC-power and broader metrics absent. |
| G5 V77 audit | BLOCKED | Cabinet witnesses reproduced; known descriptor, semantic and native texture failures measured; full V77 suite not reproduced. |
| G6 four workstreams | PASS | I1 audit/deferred, I2 and I3 focused fixes, I4 bounded LZ4 change; all reported limits. |
| G7 integration | PASS | Nonoverlapping commits cherry-picked; generated status and runtime inventory checks passed. |
| G8 native release | PASS | Release build exited 0; `file`, `lipo` and `otool` verified ARM64 host binary and native dependencies. |
| G9 format/lint/targeted | FAIL | Workspace formatting fails on baseline; streaming strict Clippy and relevant focused tests pass; workspace Clippy not run. |
| G10 full workspace | NOT RUN | Full all-target build and workspace tests were not completed; known independent mutation and graphics tests still fail. |
| G11 independent semantics/GPU | FAIL | Mutation test fails; native compute GPU target passes, but full GPU script fails at indexed-draw error test. |
| G12 resource and sampler matrix | BLOCKED | Exact BC detile/readback passes; complete format and sampler matrix not run. |
| G13 original guest draw/dispatch | BLOCKED | Existing native graphics tests ran within GPU script and the three synthetic RDNA-to-Metal demos passed; full multi-frame acceptance not completed. Proprietary workload not tested. |
| G14 sustained workload | NOT RUN | No sustained original workload or pacing distribution measured. |
| G15 equivalent after benchmark | NOT RUN | No protocol-compliant before/after benchmark or speedup claim. |
| G16 report/handoff | PASS | Reports, ledger, changelog and this handoff identify open failures and limits. |
| G17 direct push | PASS | Reviewed production commits pushed directly and remote source SHA `8c9d976c57047e0594943b2ad41ed39229f93b7e` verified; final documentation-only tip is verified after this commit. |
| G18 maintainer handoff | PASS | Tested binary and exact source revision stated; `$PE` neither executed nor inspected. |

`BLOCKED` means some specified evidence exists but the gate is not complete. The maintainer may run their own authorized `$PE` against this verified build if they choose. Codex cannot predict its outcome and makes no game-execution claim.
