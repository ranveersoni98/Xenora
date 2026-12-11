#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
cd "$(dirname "$0")/.."

export MTL_DEBUG_LAYER=1
export MTL_SHADER_VALIDATION=1
export MTL_SHADER_VALIDATION_REPORT_TO_STDERR=1
export MTL_SHADER_VALIDATION_ABORT_ON_FAULT=1
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4}
# The full semantic-review batch is much larger than the individual GPU tests.
# Cold Apple Silicon runs can exceed two minutes; keep the default bounded but
# allow slower hosts to raise it without editing the script.
export XENORA_SEMANTIC_TIMEOUT=${XENORA_SEMANTIC_TIMEOUT:-300s}

. scripts/lib/timeout.sh

cargo test --locked -p xenora-metal --features gpu-tests --test native_compute --no-run
timeout 30s cargo test --locked -p xenora-metal --features gpu-tests --test native_compute -- \
    --nocapture --test-threads=1

# Software-masked SIMD reductions and logical segment isolation (#654).
cargo test --locked -p xenora-metal --features gpu-tests --test masked_float_reductions --no-run
timeout 30s cargo test --locked -p xenora-metal --features gpu-tests --test masked_float_reductions -- \
    --nocapture --test-threads=1

# Translated pixel sampling: packed channels, dependent reads and explicit mip levels.
cargo test --locked -p xenora-metal --features gpu-tests --test pixel_sample_mask --test pixel_sample_lod --no-run
timeout 30s cargo test --locked -p xenora-metal --features gpu-tests --test pixel_sample_mask --test pixel_sample_lod -- \
    --include-ignored --nocapture --test-threads=1

# Direct and hosted point-sampler address modes, including border colours.
cargo test --locked -p xenora-metal --test sampler_address_modes --no-run
timeout 30s cargo test --locked -p xenora-metal --test sampler_address_modes -- \
    --ignored --nocapture --test-threads=1
cargo test --locked -p xenora --lib --no-run
timeout 30s cargo test --locked -p xenora --lib hosted_sampler -- \
    --ignored --nocapture --test-threads=1
timeout 30s cargo test --locked -p xenora --lib production_translated_adapter -- \
    --ignored --nocapture --test-threads=1

# Packed and aligned block-compressed uploads must return the expected Metal pixels.
cargo test --locked -p xenora-metal --features gpu-tests --test packed_bc_upload --no-run
timeout 30s cargo test --locked -p xenora-metal --features gpu-tests --test packed_bc_upload -- \
    --nocapture --test-threads=1

# Placement heap buffers/textures, MTLResidencySet residency, and cleanup (#2035).
cargo test --locked -p xenora-metal --features gpu-tests --test heap_resources --no-run
timeout 30s cargo test --locked -p xenora-metal --features gpu-tests --test heap_resources -- \
    --nocapture --test-threads=1

# Original multi-group compute dispatch on native Metal and through guest services (#2898).
cargo test --locked -p xenora-metal --features gpu-tests --test guest_compute_dispatch --no-run
timeout 120s cargo test --locked -p xenora-metal --features gpu-tests --test guest_compute_dispatch -- \
    --nocapture --test-threads=1
cargo test --locked -p xenora-loader --features gpu-tests --test guest_compute_dispatch --no-run
timeout 120s cargo test --locked -p xenora-loader --features gpu-tests --test guest_compute_dispatch -- \
    --nocapture --test-threads=1

# Metal ray tracing builds and traces against an independent CPU reference (#2868).
cargo test --locked -p xenora-metal --features gpu-tests --test raytracing --no-run
timeout 120s cargo test --locked -p xenora-metal --features gpu-tests --test raytracing -- \
    --nocapture --test-threads=1

# Original guest BLAS/TLAS witness, including CPU and Metal parity (#2888).
cargo test --locked -p xenora-loader --features gpu-tests --test guest_raytracing --no-run
timeout 120s cargo test --locked -p xenora-loader --features gpu-tests --test guest_raytracing -- \
    --nocapture --test-threads=1

cargo test --locked -p xenora-loader --features gpu-tests --test dbt_render --no-run
timeout 30s cargo test --locked -p xenora-loader --features gpu-tests --test dbt_render -- \
    --nocapture --test-threads=1

# A synthetic guest loop is checked on the CPU and its words are dispatched to Metal (#147).
# Checked-in MUBUF multi-word and atomic fixtures against hand-derived words (#2511).
cargo test --locked -p xenora-acceptance --test v9_mubuf_fixtures --no-run
timeout 30s cargo test --locked -p xenora-acceptance --test v9_mubuf_fixtures -- \
    --ignored --nocapture --test-threads=1
<<<<<<< HEAD
# Checked-in VOP1 fixtures against the hand-derived unary, rounding, conversion
# and fract/frexp folds (#526).
cargo test --locked -p xenora-acceptance --test v9_vop1_fixtures --no-run
timeout 30s cargo test --locked -p xenora-acceptance --test v9_vop1_fixtures -- \
=======
# Checked-in VOP2 fixtures against the hand-derived binary32, integer, VCC,
# binary16 and legacy-multiply folds (#526).
cargo test --locked -p xenora-acceptance --test v9_vop2_fixtures --no-run
timeout 30s cargo test --locked -p xenora-acceptance --test v9_vop2_fixtures -- \
>>>>>>> 388bdeeae (acceptance: verify 29 VOP2 forms on CPU and Metal)
    --ignored --nocapture --test-threads=1
# Checked-in SOPC fixtures against hand-derived compare results (#2514).
cargo test --locked -p xenora-acceptance --test v9_sopc_fixtures --no-run
timeout 30s cargo test --locked -p xenora-acceptance --test v9_sopc_fixtures -- \
    --ignored --nocapture --test-threads=1
# Checked-in VOP3 integer and multiply fixtures against the hand-derived fold (#2518).
cargo test --locked -p xenora-acceptance --test v9_vop3_integer_fixtures --no-run
cargo test --locked -p xenora-acceptance --test v9_vop3_arithmetic_fixtures --no-run
timeout 30s cargo test --locked -p xenora-acceptance --test v9_vop3_integer_fixtures -- \
    --ignored --nocapture --test-threads=1
# Checked-in data-share fixtures against collision-free lane inputs (#2521).
cargo test --locked -p xenora-acceptance --test v9_ds_fixtures --no-run
cargo test --locked -p xenora-acceptance --test v9_ds_st64_cvt_fixtures --no-run
cargo test --locked -p xenora-acceptance --test v9_vop3_carry_fixtures --no-run
cargo test --locked -p xenora-acceptance --test v9_vop3_unary_float_fixtures --no-run
cargo test --locked -p xenora-acceptance --test v9_vop3_compare_more_fixtures --no-run
cargo test --locked -p xenora-acceptance --test v9_ds_wide_fixtures --no-run
cargo test --locked -p xenora-acceptance --test v9_vop3_compare_fixtures --no-run
cargo test --locked -p xenora-acceptance --test v9_ds_atomic_fixtures --no-run
timeout 30s cargo test --locked -p xenora-acceptance --test v9_ds_fixtures -- \
    --ignored --nocapture --test-threads=1
# Checked-in scalar-memory fixture for the three SMEM loads (#2522).
cargo test --locked -p xenora-acceptance --test v9_smem_fixture --no-run
timeout 30s cargo test --locked -p xenora-acceptance --test v9_smem_fixture -- \
    --ignored --nocapture --test-threads=1
# Checked-in VOPC fixtures against hand-derived compare masks (#2613).
cargo test --locked -p xenora-acceptance --test v9_vopc_fixtures --no-run
timeout 30s cargo test --locked -p xenora-acceptance --test v9_vopc_fixtures -- \
    --ignored --nocapture --test-threads=1
# Checked-in SOP2 scalar-ALU fixtures against the documented hand-derived masks (#2566).
cargo test --locked -p xenora-acceptance --test v9_sop2_fixtures --no-run
timeout 30s cargo test --locked -p xenora-acceptance --test v9_sop2_fixtures -- \
    --ignored --nocapture --test-threads=1
# Checked-in SOPK immediate and SOP1 unary fixtures against the documented masks (#2569).
cargo test --locked -p xenora-acceptance --test v9_scalar_immediate_unary_fixtures --no-run
timeout 30s cargo test --locked -p xenora-acceptance --test v9_scalar_immediate_unary_fixtures -- \
    --ignored --nocapture --test-threads=1





# Checked-in binary32 rounding fixture against the directed IEEE replay (#2583).
cargo test --locked -p xenora-acceptance --test v9_rounding_fixture --no-run
timeout 30s cargo test --locked -p xenora-acceptance --test v9_rounding_fixture -- \
    --ignored --nocapture --test-threads=1

# Checked-in VOP1 conversion fixtures against the documented conversion rules (#2578).
cargo test --locked -p xenora-acceptance --test v9_convert_fixtures --no-run
timeout 30s cargo test --locked -p xenora-acceptance --test v9_convert_fixtures -- \
    --ignored --nocapture --test-threads=1



# Checked-in VOP3P integer and dot-product fixtures against the documented replay (#2574).
cargo test --locked -p xenora-acceptance --test v9_vop3p_integer_fixtures --no-run
timeout 30s cargo test --locked -p xenora-acceptance --test v9_vop3p_integer_fixtures -- \
    --ignored --nocapture --test-threads=1

cargo test --locked -p xenora-loader --features gpu-tests --test mixed_workload --no-run
timeout 30s cargo test --locked -p xenora-loader --features gpu-tests --test mixed_workload -- \
    --nocapture --test-threads=1

cargo test --locked -p xenora-loader --features gpu-tests --test runtime_x15 --no-run
timeout 30s cargo test --locked -p xenora-loader --features gpu-tests --test runtime_x15 -- \
    test_fixture_c_service_to_metal_framebuffer --exact --nocapture --test-threads=1

cargo test --locked -p xenora-loader --features gpu-tests --test graphics_d3d12 --no-run
timeout 30s cargo test --locked -p xenora-loader --features gpu-tests --test graphics_d3d12 -- \
    --nocapture --test-threads=1

# Guest draws sample textures bound through descriptor tables (#303).
cargo test --locked -p xenora-loader --features gpu-tests --test graphics_textures --no-run
timeout 30s cargo test --locked -p xenora-loader --features gpu-tests --test graphics_textures -- \
    --nocapture --test-threads=1

# Native fences, compiled guest frames, submission lifetimes and threaded draws.
for target in graphics_fences guest_graphics_fences guest_graphics_path \
    guest_textured_path hosted_graphics_path shared_resource_lifecycle \
    threaded_guest_application translated_guest_path; do
    cargo test --locked -p xenora-loader --features gpu-tests --test "$target" --no-run
    timeout 30s cargo test --locked -p xenora-loader --features gpu-tests --test "$target" -- \
        --nocapture --test-threads=1
done

# Command-order resource clears and whole-resource copies with native draws.
for target in clear_render_target copy_resource; do
    cargo test --locked -p xenora --test "$target" --no-run
    timeout 30s cargo test --locked -p xenora --test "$target" -- \
        --ignored --nocapture --test-threads=1
done

# The native app interface runs the trusted fixture's guest draw on Metal.
cargo test --locked -p xenora-ffi --features gpu-tests --test native_frame --no-run
timeout 30s cargo test --locked -p xenora-ffi --features gpu-tests --test native_frame -- \
    --nocapture --test-threads=1

# The persistent frame loop runs the guest on its own thread and renders on Metal.
cargo test --locked -p xenora-ffi --features gpu-tests --test frame_loop --no-run
timeout 30s cargo test --locked -p xenora-ffi --features gpu-tests --test frame_loop -- \
    --nocapture --test-threads=1

# Interactive guest execution with dynamic input handling and rendering (Gate 4, #276).
cargo test --locked -p xenora-ffi --features gpu-tests --test interactive --no-run
timeout 30s cargo test --locked -p xenora-ffi --features gpu-tests --test interactive -- \
    --nocapture --test-threads=1

# Persistent GPU resources, dynamic texture updates, and resource retirement (Gate 5, #279).
cargo test --locked -p xenora-ffi --features gpu-tests --test resources --no-run
timeout 30s cargo test --locked -p xenora-ffi --features gpu-tests --test resources -- \
    --nocapture --test-threads=1

# Audio PCM streaming and sandboxed virtual filesystem integration (Gate 6, #284).
cargo test --locked -p xenora-ffi --features gpu-tests --test audio_vfs --no-run
timeout 30s cargo test --locked -p xenora-ffi --features gpu-tests --test audio_vfs -- \
    --nocapture --test-threads=1

# Session input router published into a running native frame loop (Campaign F, #942).
cargo test --locked -p xenora-ffi --features gpu-tests --test input_router_gpu --no-run
timeout 30s cargo test --locked -p xenora-ffi --features gpu-tests --test input_router_gpu -- \
    --nocapture --test-threads=1

# Verify both the persistent CLI session and the hosted runner's final Metal frame.
cargo test --locked -p xenora --test persistent_session_cli --no-run
timeout 30s cargo test --locked -p xenora --test persistent_session_cli -- \
    default_metal_backend_draws_every_frame_natively --ignored --exact --nocapture --test-threads=1

# The threaded session exercises scheduled guest work and native frame exports.
cargo test --locked -p xenora --test threaded_session_cli --no-run
timeout 30s cargo test --locked -p xenora --test threaded_session_cli -- \
    threaded_metal_draws_and_exports_every_frame_for_positional_and_replay --ignored --exact --nocapture --test-threads=1

cargo test --locked -p xenora --test run_program --no-run
timeout 30s cargo test --locked -p xenora --test run_program -- \
    startup_report_ends_in_verified_metal_frame --ignored --exact --nocapture --test-threads=1

# XTRE headless graphics startup on the existing native Metal adapter.
cargo test --locked -p xenora-xtre --test graphics_startup --no-run
timeout 30s cargo test --locked -p xenora-xtre --test graphics_startup -- \
    --ignored --nocapture --test-threads=1

# XTRE persistent authored session on the existing native Metal adapter.
cargo test --locked -p xenora-xtre --test persistent_session --no-run
timeout 30s cargo test --locked -p xenora-xtre --test persistent_session -- \
    --ignored --nocapture --test-threads=1

# Vertical acceptance V5: guest scenes and backend scenes on native Metal.
cargo test --locked -p xenora-acceptance --test v5_graphics --no-run
timeout 60s cargo test --locked -p xenora-acceptance --test v5_graphics -- \
    --ignored --nocapture --test-threads=1

# Vertical acceptance V6: persistent interactive sessions on native Metal.
cargo test --locked -p xenora-acceptance --test v6_interactive --no-run
timeout 60s cargo test --locked -p xenora-acceptance --test v6_interactive -- \
    --ignored --nocapture --test-threads=1

# Vertical acceptance V7: repeated Metal workloads in one process.
cargo test --locked -p xenora-acceptance --test v7_reliability --no-run
timeout 120s cargo test --locked -p xenora-acceptance --test v7_reliability -- \
    --ignored --nocapture --test-threads=1

# Vertical acceptance V8: the Metal benchmark groups verify their results
# (quick mode; their timings under validation are not performance evidence).
cargo test --locked -p xenora-acceptance --test v8_performance --no-run
timeout 60s cargo test --locked -p xenora-acceptance --test v8_performance -- \
    --ignored --nocapture --test-threads=1

# Native Metal known answers of the independent semantic review, including SOP2 scalar ALU
# and VOPC compares.
cargo test --locked -p xenora-semantic-review --no-run
timeout "$XENORA_SEMANTIC_TIMEOUT" cargo test --locked -p xenora-semantic-review -- --ignored --nocapture --test-threads=1
