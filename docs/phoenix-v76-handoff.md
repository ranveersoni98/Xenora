# Phoenix V76 handoff

The campaign started from `fix/wave101-109-recovery` at
`578c829f13d3ee87d9987c9ccae890f81a9f41de` in the separate
`feat/phoenix-v76-reforged` worktree. PR #3098 was merged into wave101 at
`196366b0b0ebb71340756a69d85077b90b3bf03e` and fast-forwarded into
this campaign branch. Its research and LZMS attribution corrections were
committed before merge at `40b498a6975bac14dcb93e5d9b48295560a3bb37`.
The original local base matched the fetched remote head on December 10, 2026.
`origin/main` was
`c2e29ca42eaa8e817034815fa9584316569aa48c`; their merge base was
`8c1afc1abd51651f1f077f4e2593e7839741c095`.

## Current P0 evidence

| Gate | State | Evidence and limit |
| --- | --- | --- |
| Authored fixture boot | PASS | Release `xenora run --experimental --pe fixtures/pe/phoenix-d3d12-dxgi-present.exe --graphics-backend metal --startup-report --trace --max-steps 500000 --wall-seconds 15` exited 0 on Apple M5, macOS 27.3. |
| Authored fixture native draw and presentation | PASS | The local CLI run reported three frames, one draw in the last frame, native draw completion and native frame presentation. The focused `metal_phoenix_d3d12_dxgi_present_verifies_per_frame_metal_pixels_and_ordering` test also passed with native Metal pixel readback on this host. |
| Original synthetic opening scene and interactive menu | PASS | An independently authored PE32+ fixture under `fixtures/pe/p0-intro-menu/` draws nine guest-controlled frames. Local reference and native Metal acceptance tests check changing pixels, input-driven menu selection, scene transition and handle cleanup. This is a bounded synthetic session, not a real-time 60-second gate. Independent acceptance remains pending. |
| Maintainer workload boot, first pixels, intro, menu and input | NOT RUN | The previously supplied log is an observational failure checkpoint without a binary-to-revision identity. No new run has been performed in this worktree. |

The earlier maintainer log ends with a rejected shader resource view plane.
It also contains repeated pixel-shader verifier failures for an uninitialized
vector register. Neither observation identifies a public-contract root cause
by itself. The shader path now has an opt-in `XENORA_DIAG_UNINITIALIZED_VGPR`
diagnostic for stage, byte offset and register. It does not relax verification.
The plane-one stencil shader resource view is now admitted only for the
single-sample typeless depth/stencil Texture2D form. Stencil shader loads
remain explicitly unsupported. An independently authored depth/stencil
fixture and independent review are still needed. Do not treat successful
window presentation as verified pixels.

## Local checks

| Command | Result |
| --- | --- |
| `CARGO_BUILD_JOBS=2 cargo check --locked --workspace --offline --all-targets` | PASS after PR #3098 was integrated and the stencil descriptor change was applied. |
| `CARGO_BUILD_JOBS=2 cargo build --locked --release --offline -p xenora` | PASS after PR #3098 integration. |
| `CARGO_BUILD_JOBS=2 cargo test --locked --offline -p xenora --test phoenix_d3d12_dxgi_present metal_phoenix_d3d12_dxgi_present_verifies_per_frame_metal_pixels_and_ordering -- --include-ignored` | PASS: one native Metal pixel and ordering test. |
| `fixtures/pe/p0-intro-menu/build.sh --check` | PASS: checked the original PE fixture reproducibly. |
| P0 intro/menu focused reference and native Metal acceptance tests | PASS locally, one test each. The fixture author ran these; independent acceptance is pending. |
| `file`, `lipo -archs`, `otool -L` on the release CLI and session worker | Both host executables are ARM64 Mach-O; the CLI links Apple system frameworks. |
| `cargo fmt --all -- --check` | FAIL on existing repository-wide formatting differences. |

Logs are under ignored `artifacts/phoenix-v76/`. The release CLI SHA-256 is
`3da9a0ceb91d8cae0934cdc9f608e4139df6dfc1345104163db32479ae189aa6`;
the session worker SHA-256 is
`597db54028a4e7f581864c0d177f5b41ee2afcb7c2db1f255d5d36f866632671`.
No independent reviewer acceptance, commercial application compatibility, or
Xbox hardware verification is claimed.

## Next work

1. Review the new diagnostic log for the exact register and group repeated
   shader failures by independently reproducible instruction shape.
2. Add an original depth/stencil plane-one SRV fixture from public D3D12
   contracts, then implement and independently verify shader-load behavior.
3. Extend the authored intro/menu fixture to sustained real-time rendering,
   streaming and the 60-second gate. Keep each acceptance gate separate.
