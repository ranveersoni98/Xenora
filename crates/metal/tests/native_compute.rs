use xenora_metal::NativeCompute;

#[path = "native/blend.rs"]
mod blend;
#[path = "support/blend_cases.rs"]
mod blend_cases;
#[path = "native/depth.rs"]
mod depth;
#[path = "support/depth_cases.rs"]
mod depth_cases;
#[path = "native/graphics_pass.rs"]
mod graphics_pass;
#[path = "native/guest_buffer.rs"]
mod guest_buffer;
#[path = "native/indexed.rs"]
mod indexed;
#[path = "support/indexed_cases.rs"]
mod indexed_cases;
#[path = "native/llvm_xcheck.rs"]
mod llvm_xcheck;
#[path = "native/offscreen.rs"]
mod offscreen;
#[path = "native/presentation.rs"]
mod presentation;
#[path = "native/render_fence.rs"]
mod render_fence;
#[path = "native/submission.rs"]
mod submission;
#[path = "native/texture.rs"]
mod texture;
#[path = "native/texture_bc_alpha.rs"]
mod texture_bc_alpha;
#[path = "native/texture_bc_channel.rs"]
mod texture_bc_channel;
#[path = "native/texture_bptc.rs"]
mod texture_bptc;
#[path = "native/texture_detile.rs"]
mod texture_detile;
#[path = "native/texture_sampling.rs"]
mod texture_sampling;
#[path = "native/timeline.rs"]
mod timeline;
#[path = "native/translated_bc1.rs"]
mod translated_bc1;
#[path = "native/translated_image_get_resinfo.rs"]
mod translated_image_get_resinfo;
#[path = "native/translated_image_load.rs"]
mod translated_image_load;
#[path = "native/translated_image_store.rs"]
mod translated_image_store;
#[path = "native/translated_render.rs"]
mod translated_render;
#[path = "native/translated_sample.rs"]
mod translated_sample;

const KERNEL_HEADER: &str = r"
#include <metal_stdlib>
using namespace metal;
kernel void fixture(device const uint *input [[buffer(0)]],
                    device uint *output [[buffer(1)]],
                    uint id [[thread_position_in_grid]],
                    uint local [[thread_index_in_threadgroup]],
                    uint group_size [[threads_per_threadgroup]]) {
";

fn fixture(body: &str) -> String {
    format!("{KERNEL_HEADER}{body}\n}}")
}

fn context() -> NativeCompute {
    NativeCompute::new().expect("native Metal device and queue")
}

/// Unwraps a native result, reporting a missing device capability apart from
/// an implementation failure. Both fail the test; neither counts as a pass.
fn native<T>(result: Result<T, xenora_metal::MetalError>) -> T {
    result.unwrap_or_else(|error| {
        if error.is_capability_unavailable() {
            panic!("CAPABILITY UNAVAILABLE on this device, not an implementation failure: {error}")
        }
        panic!("IMPLEMENTATION FAILURE: {error}")
    })
}

fn verify_words(body: &str, input: &[u32], expected: &[u32]) {
    let actual = context()
        .run_words(&fixture(body), "fixture", input)
        .expect("compiled and completed native Metal dispatch");
    assert_eq!(actual, expected);
}

const MAX_DISPATCH_GROUPS: usize = 64;

fn mixing_fixture(rounds: u32) -> String {
    fixture(&format!(
        "
        uint value = input[id] ^ (id * 0x9e3779b9u);
        for (uint round = 0u; round < {rounds}u; ++round) {{
            value ^= value << 13u;
            value ^= value >> 17u;
            value ^= value << 5u;
            value = value * 0x85ebca6bu + round;
        }}
        output[id] = value;
        "
    ))
}

fn mixing_expectation(input: &[u32], rounds: u32) -> Vec<u32> {
    (0_u32..)
        .zip(input)
        .map(|(id, &word)| {
            let mut value = word ^ id.wrapping_mul(0x9e37_79b9);
            for round in 0..rounds {
                let left = value ^ (value << 13);
                let right = left ^ (left >> 17);
                let mixed = right ^ (right << 5);
                value = mixed.wrapping_mul(0x85eb_ca6b).wrapping_add(round);
            }
            value
        })
        .collect()
}

fn mixing_input(words: u32) -> Vec<u32> {
    (0..words)
        .map(|id| id.wrapping_mul(0xc2b2_ae35) ^ 0xdead_beef)
        .collect()
}

fn independent_batch<'a>(
    source: &'a str,
    inputs: &'a [Vec<u32>],
) -> Vec<(&'a str, &'a str, &'a [u32], usize)> {
    inputs
        .iter()
        .enumerate()
        .map(|(slot, input)| (source, "fixture", input.as_slice(), slot))
        .collect()
}

#[test]
fn threadgroup_widths_give_identical_known_answers() {
    const WIDTHS: [usize; 16] = [
        1, 2, 3, 7, 31, 32, 33, 63, 64, 65, 96, 128, 255, 256, 512, 1024,
    ];
    const GRIDS: [u32; 7] = [1, 63, 64, 65, 1000, 4093, 4096];
    const ROUNDS: u32 = 37;
    let context = context();
    let source = mixing_fixture(ROUNDS);
    let limit = native(context.max_group_width(&source, "fixture"));
    let mut checked = 0;
    let mut skipped = 0;

    for grid in GRIDS {
        let input = mixing_input(grid);
        let expected = mixing_expectation(&input, ROUNDS);
        for width in WIDTHS {
            if width > limit {
                println!("skipped grid={grid} width={width}: device/pipeline limit is {limit}");
                skipped += 1;
                continue;
            }
            let groups = input.len().div_ceil(width);
            if groups > MAX_DISPATCH_GROUPS {
                println!(
                    "skipped grid={grid} width={width}: {groups} groups exceed {MAX_DISPATCH_GROUPS}"
                );
                skipped += 1;
                continue;
            }
            let profile =
                native(context.run_words_with_group_width(&source, "fixture", &input, width));
            assert_eq!(profile.output, expected, "grid={grid} width={width}");
            checked += 1;
        }
    }
    assert!(checked > 0);
    println!("checked {checked} configurations, skipped {skipped}");
}

#[test]
fn threadgroup_width_rejections() {
    let context = context();
    let source = fixture("output[id] = input[id];");
    let limit = native(context.max_group_width(&source, "fixture"));
    for width in [0, limit + 1] {
        let error = context
            .run_words_with_group_width(&source, "fixture", &[25], width)
            .expect_err("invalid threadgroup width must fail");
        assert_eq!(error.operation, "threadgroup width");
    }
    let error = context
        .run_words_with_group_width(&source, "fixture", &[25; MAX_DISPATCH_GROUPS + 1], 1)
        .expect_err("too many threadgroups must fail");
    assert_eq!(error.operation, "dispatch bounds");
}

fn timing_summary(samples: &mut [f64]) -> String {
    samples.sort_by(f64::total_cmp);
    let count = samples.len();
    let median = f64::midpoint(samples[(count - 1) / 2], samples[count / 2]);
    let p95 = samples[(count * 95).div_ceil(100) - 1];
    format!(
        "median={:.3} min={:.3} max={:.3} p95={:.3}",
        median * 1e6,
        samples[0] * 1e6,
        samples[count - 1] * 1e6,
        p95 * 1e6,
    )
}

#[test]
#[ignore = "manual GPU timing run"]
fn threadgroup_width_benchmark() {
    const ROUNDS: u32 = 2000;
    const WARMUPS: usize = 5;
    const SAMPLES: usize = 30;
    let context = context();
    let device = context.device_name();
    let source = mixing_fixture(ROUNDS);
    let input = mixing_input(4096);
    let expected = mixing_expectation(&input, ROUNDS);
    let limit = native(context.max_group_width(&source, "fixture"));

    let mut widths = vec![None];
    for width in [32, 64, 128, 256, 512, 1024] {
        if width > limit {
            println!("device={device} skipped width={width}: device/pipeline limit is {limit}");
        } else if input.len().div_ceil(width) > MAX_DISPATCH_GROUPS {
            println!("device={device} skipped width={width}: exceeds {MAX_DISPATCH_GROUPS} groups");
        } else {
            widths.push(Some(width));
        }
    }
    let mut timings = vec![([0.0; SAMPLES], [0.0; SAMPLES]); widths.len()];
    for round in 0..WARMUPS + SAMPLES {
        for (width, (gpu, host)) in widths.iter().zip(&mut timings) {
            let profile = native(match width {
                Some(width) => {
                    context.run_words_with_group_width(&source, "fixture", &input, *width)
                }
                None => context.run_words_profiled(&source, "fixture", &input),
            });
            assert_eq!(profile.output, expected, "width={width:?} round={round}");
            if round >= WARMUPS {
                gpu[round - WARMUPS] = profile.gpu_seconds;
                host[round - WARMUPS] = profile.host_seconds;
            }
        }
    }
    for (width, (gpu, host)) in widths.into_iter().zip(&mut timings) {
        let width = width.map_or_else(|| "default".to_owned(), |width| width.to_string());
        println!(
            "device={device} width={width} gpu_us[{}] host_us[{}]",
            timing_summary(gpu),
            timing_summary(host),
        );
    }
}

#[test]
#[ignore = "manual GPU timing comparison"]
fn submission_batching_benchmark() {
    const COMMANDS: usize = 8;
    const WARMUPS: usize = 3;
    const SAMPLES: usize = 20;
    const ROUNDS: u32 = 200;
    let context = context();
    let device = context.device_name();
    let source = mixing_fixture(ROUNDS);
    let inputs: Vec<Vec<u32>> = (0..COMMANDS as u32)
        .map(|seed| {
            mixing_input(256)
                .into_iter()
                .map(|word| word ^ seed)
                .collect()
        })
        .collect();
    let expected: Vec<Vec<u32>> = inputs
        .iter()
        .map(|input| mixing_expectation(input, ROUNDS))
        .collect();
    let commands = independent_batch(&source, &inputs);
    let mut individual_host = vec![0.0; SAMPLES];
    let mut individual_gpu = vec![0.0; SAMPLES];
    let mut batch_host = vec![0.0; SAMPLES];
    let mut batch_gpu = vec![0.0; SAMPLES];
    let mut batch_encode = vec![0.0; SAMPLES];
    let mut batch_commit = vec![0.0; SAMPLES];

    for round in 0..WARMUPS + SAMPLES {
        let mut round_host = 0.0;
        let mut round_gpu = 0.0;
        for (index, input) in inputs.iter().enumerate() {
            let profile = native(context.run_words_profiled(&source, "fixture", input));
            assert_eq!(
                profile.output, expected[index],
                "individual command {index}"
            );
            round_host += profile.host_seconds;
            round_gpu += profile.gpu_seconds;
        }

        let token = native(context.submit_words_batch(&commands));
        let profiles = native(context.wait_batch(token));
        assert_eq!(profiles.len(), COMMANDS);
        for (index, command) in profiles.iter().enumerate() {
            assert_eq!(command.output, expected[index], "batched command {index}");
        }
        if round >= WARMUPS {
            let sample = round - WARMUPS;
            individual_host[sample] = round_host;
            individual_gpu[sample] = round_gpu;
            // One command buffer carries the whole batch, so its timings are
            // repeated on every returned profile.
            batch_host[sample] = profiles[0].host_seconds;
            batch_gpu[sample] = profiles[0].gpu_seconds;
            batch_encode[sample] = profiles[0].encode_seconds;
            batch_commit[sample] = profiles[0].commit_seconds;
        }
    }

    println!(
        "device={device} commands={COMMANDS} \
         individual_host_us[{}] individual_gpu_us[{}] \
         batch_host_us[{}] batch_gpu_us[{}] batch_encode_us[{}] batch_commit_us[{}]",
        timing_summary(&mut individual_host),
        timing_summary(&mut individual_gpu),
        timing_summary(&mut batch_host),
        timing_summary(&mut batch_gpu),
        timing_summary(&mut batch_encode),
        timing_summary(&mut batch_commit),
    );
}

#[test]
fn batch_submission_matches_individual_word_results() {
    const COMMANDS: usize = 8;
    const ROUNDS: u32 = 19;
    let context = context();
    let source = mixing_fixture(ROUNDS);
    let inputs: Vec<Vec<u32>> = (0..COMMANDS as u32)
        .map(|seed| {
            mixing_input(64)
                .into_iter()
                .map(|word| word ^ seed)
                .collect()
        })
        .collect();
    let expected: Vec<Vec<u32>> = inputs
        .iter()
        .map(|input| mixing_expectation(input, ROUNDS))
        .collect();
    let commands = independent_batch(&source, &inputs);

    let token = native(context.submit_words_batch(&commands));
    assert_eq!(context.in_flight(), 1);
    assert_eq!(context.queued_commands(), COMMANDS);
    assert_eq!(context.last_batch_barriers(), COMMANDS - 1);
    let profiles = native(context.wait_batch(token));
    assert_eq!(profiles.len(), COMMANDS);
    for (index, command) in profiles.iter().enumerate() {
        assert_eq!(command.output, expected[index], "batched command {index}");
        assert_eq!(
            command.output,
            native(context.run_words(&source, "fixture", &inputs[index])),
            "individual command {index}"
        );
    }
    assert_eq!(context.in_flight(), 0);
    assert_eq!(context.queued_commands(), 0);
    assert_eq!(context.tracked(), 0);
}

#[test]
fn batch_barrier_orders_shared_output_slot() {
    let context = context();
    let write = fixture("output[0] = input[0];");
    let read = fixture("output[1] = output[0] + 1u;");
    let seed = [u32::MAX];
    let unused = [0_u32, 0];
    let commands = [
        (write.as_str(), "fixture", seed.as_slice(), 0),
        (read.as_str(), "fixture", unused.as_slice(), 0),
    ];

    let profiles = native(context.wait_batch(native(context.submit_words_batch(&commands))));
    assert_eq!(context.last_batch_barriers(), 1);
    assert_eq!(profiles.len(), 2);
    // Both profiles read the shared slot after the whole batch completes.
    assert_eq!(profiles[0].output, [u32::MAX, 0]);
    assert_eq!(profiles[1].output, [u32::MAX, 0]);
    assert_eq!(context.in_flight(), 0);
    assert_eq!(context.queued_commands(), 0);
    assert_eq!(context.tracked(), 0);
}

#[test]
fn batch_submission_rejects_bounds_without_retaining_resources() {
    let context = context();
    let source = fixture("output[id] = input[id];");
    let input = [1_u32];
    let no_commands: [(&str, &str, &[u32], usize); 0] = [];
    let Err(error) = context.submit_words_batch(&no_commands) else {
        panic!("empty batch must fail");
    };
    assert_eq!(error.operation, "batch bounds");

    let too_many: Vec<(&str, &str, &[u32], usize)> = (0..9)
        .map(|slot| (source.as_str(), "fixture", input.as_slice(), slot))
        .collect();
    let Err(error) = context.submit_words_batch(&too_many) else {
        panic!("batch above the cap must fail");
    };
    assert_eq!(error.operation, "batch bounds");

    let bad_slot = [(source.as_str(), "fixture", input.as_slice(), 1)];
    let Err(error) = context.submit_words_batch(&bad_slot) else {
        panic!("an out-of-range slot must fail");
    };
    assert_eq!(error.operation, "batch output slot");
    assert_eq!(context.in_flight(), 0);
    assert_eq!(context.queued_commands(), 0);
    assert_eq!(context.tracked(), 0);
}

#[test]
fn batch_submission_enforces_bounded_queue_depth() {
    const COMMANDS: usize = 8;
    const DEPTH: usize = 16;
    let context = context();
    let source = mixing_fixture(11);
    let inputs: Vec<Vec<u32>> = (0..COMMANDS as u32)
        .map(|seed| {
            mixing_input(32)
                .into_iter()
                .map(|word| word ^ seed)
                .collect()
        })
        .collect();
    let expected: Vec<Vec<u32>> = inputs
        .iter()
        .map(|input| mixing_expectation(input, 11))
        .collect();
    let commands = independent_batch(&source, &inputs);

    let (first, gate) = native(context.submit_words_batch_gated(&commands));
    let mut tokens = vec![first];
    for _ in 1..DEPTH {
        tokens.push(native(context.submit_words_batch(&commands)));
    }
    assert_eq!(context.in_flight(), DEPTH);
    assert_eq!(context.queued_commands(), DEPTH * COMMANDS);
    let Err(error) = context.submit_words_batch(&commands) else {
        panic!("batch past the in-flight cap must fail");
    };
    assert_eq!(error.operation, "in-flight limit");

    gate.open();
    for token in tokens {
        let profiles = native(context.wait_batch(token));
        for (index, command) in profiles.iter().enumerate() {
            assert_eq!(command.output, expected[index]);
        }
    }
    assert_eq!(context.in_flight(), 0);
    assert_eq!(context.queued_commands(), 0);
    assert_eq!(context.tracked(), 0);
}

#[test]
fn integer_multiplication() {
    let context = context();
    println!(
        "device={} api_validation_requested={} shader_validation_requested={}",
        context.device_name(),
        std::env::var("MTL_DEBUG_LAYER").as_deref() == Ok("1"),
        std::env::var("MTL_SHADER_VALIDATION").as_deref() == Ok("1")
    );

    let values = [0, 1, 2, 3, u32::MAX, 0x8000_0000, 0x4000_0000];
    let input: Vec<_> = values.into_iter().cycle().take(131).collect();
    let expected: Vec<_> = input.iter().map(|&value| value.wrapping_mul(7)).collect();
    let actual = context
        .run_words(&fixture("output[id] = input[id] * 7u;"), "fixture", &input)
        .expect("compiled and completed native Metal dispatch");
    assert_eq!(actual, expected);
    println!(
        "checked {} output words in a nonuniform grid",
        expected.len()
    );
}

#[test]
fn vector_addition() {
    verify_words(
        "output[id] = input[id] + input[id ^ 1u];",
        &[u32::MAX, 2, 0x8000_0000, 0x8000_0001, 123, 42, 0, 0],
        &[1, 1, 1, 1, 165, 165, 0, 0],
    );
}

#[test]
fn bitwise_operations() {
    let input = [0, 1, u32::MAX, 0x8000_0000, 0x1122_3344, 0x5555_AAAA];
    let expected = input.map(|value| ((value & 0x0F0F_0000) >> 8) ^ (!value & 0xFF));
    verify_words(
        "output[id] = ((input[id] & 0x0f0f0000u) >> 8u) ^ (~input[id] & 0xffu);",
        &input,
        &expected,
    );
}

#[test]
fn copy_across_distinct_bindings() {
    let input = [0x0123_4567, 0, u32::MAX, 0x8000_0000, 0x89AB_CDEF];
    verify_words("output[id] = input[id];", &input, &input);
}

#[test]
fn exactly_representable_floating_point_arithmetic() {
    let input = [0.0_f32, 0.5, -0.5, 1.25, -2.0, 1024.0];
    let expected = [0.25_f32, 1.25, -0.75, 2.75, -3.75, 2048.25];
    verify_words(
        "output[id] = as_type<uint>(as_type<float>(input[id]) * 2.0f + 0.25f);",
        &input.map(f32::to_bits),
        &expected.map(f32::to_bits),
    );
}

#[test]
fn conditional_branching() {
    verify_words(
        r"
        if (input[id] > 10u) {
            output[id] = input[id] - 10u;
        } else {
            output[id] = input[id] * 4u;
        }
        ",
        &[0, 10, 11, 3, u32::MAX, 17],
        &[0, 40, 1, 12, u32::MAX - 10, 7],
    );
}

#[test]
fn synchronized_threadgroup_memory() {
    let input: Vec<_> = (100..228).collect();
    let expected: Vec<_> = (0..input.len()).map(|index| input[index ^ 1]).collect();
    verify_words(
        r"
        threadgroup uint stored[64];
        stored[local] = input[id];
        threadgroup_barrier(mem_flags::mem_threadgroup);
        uint neighbor = local ^ 1u;
        output[id] = neighbor < group_size ? stored[neighbor] : 0u;
        ",
        &input,
        &expected,
    );
}

#[test]
fn threadgroup_atomic_addition() {
    verify_words(
        r"
        threadgroup atomic_uint sum;
        if (local == 0u) {
            atomic_store_explicit(&sum, 0u, memory_order_relaxed);
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
        atomic_fetch_add_explicit(&sum, input[id], memory_order_relaxed);
        threadgroup_barrier(mem_flags::mem_threadgroup);
        output[id] = atomic_load_explicit(&sum, memory_order_relaxed);
        ",
        &[5, 0, 2, 1, 17, 4, 3, 8],
        &[40; 8],
    );
}

#[test]
fn simdgroup_reduction() {
    let input: Vec<_> = (0..128).map(|index| 1 + (index & 1)).collect();
    // The historical M5 probe measured 32 lanes. Every pair sums to 3,
    // so a complete 32-lane SIMD group of this input sums to 48.
    verify_words("output[id] = simd_sum(input[id]);", &input, &[48; 128]);
}

#[test]
fn multiple_submissions() {
    let context = context();
    let source = fixture("output[id] = input[id] + id;");
    let first = context.run_words(&source, "fixture", &[1, 2, 3]).unwrap();
    let second = context
        .run_words(&source, "fixture", &[5, 4, u32::MAX, 2])
        .unwrap();
    assert_eq!(first, [1, 3, 5]);
    assert_eq!(second, [5, 5, 1, 5]);
}

fn pipeline_was_reused(profile: &xenora_metal::RunProfile) -> bool {
    profile.library_seconds == 0.0 && profile.pipeline_seconds == 0.0
}

#[test]
fn compute_pipeline_cache_distinguishes_source_entry_and_context() {
    let context = context();
    let source = fixture("output[id] = input[id] + 1u;");
    let second_entry =
        fixture("output[id] = input[id] * 2u;").replace("void fixture(", "void other(");
    let source = format!("{source}\n{second_entry}");
    let changed = source.replace("input[id] + 1u", "input[id] - 1u");
    let input = [0, 11, u32::MAX];

    for (msl, entry, expected) in [
        (source.as_str(), "fixture", [1, 12, 0]),
        (source.as_str(), "other", [0, 22, u32::MAX - 1]),
        (changed.as_str(), "fixture", [u32::MAX, 10, u32::MAX - 1]),
    ] {
        let cold = native(context.run_words_profiled(msl, entry, &input));
        let warm = native(context.run_words_profiled(msl, entry, &input));
        assert!(!pipeline_was_reused(&cold), "{entry}");
        assert!(pipeline_was_reused(&warm), "{entry}");
        assert_eq!(cold.output, expected, "{entry}");
        assert_eq!(warm.output, expected, "{entry}");
    }
    let separate = native(NativeCompute::new());
    let fresh = native(separate.run_words_profiled(&source, "fixture", &input));
    assert!(!pipeline_was_reused(&fresh));
    assert_eq!(fresh.output, [1, 12, 0]);

    for _ in 0..2 {
        for (msl, entry, operation) in [
            (source.as_str(), "missing", "newFunctionWithName"),
            ("not valid MSL", "fixture", "newLibraryWithSource"),
        ] {
            let error = context
                .run_words_profiled(msl, entry, &input)
                .expect_err("invalid pipeline must still fail after warming the cache");
            assert_eq!(error.operation, operation);
        }
    }
    let error = context
        .run_words_with_group_width(&source, "fixture", &input, 0)
        .expect_err("cached pipeline must still check dispatch width");
    assert_eq!(error.operation, "threadgroup width");
}

#[test]
fn compute_pipeline_cache_bounds_key_bytes_without_rejecting_maximum_source() {
    const SOURCE_LIMIT: usize = 64 * 1024;
    let context = context();
    let mut source = fixture("output[id] = input[id] ^ 1u;");
    source.push_str("\n// ");
    source.push_str(&" ".repeat(SOURCE_LIMIT - source.len()));

    for _ in 0..2 {
        let profile = native(context.run_words_profiled(&source, "fixture", &[8]));
        assert_eq!(profile.output, [9]);
        assert!(!pipeline_was_reused(&profile));
    }
    source.push(' ');
    let error = context
        .run_words_profiled(&source, "fixture", &[8])
        .expect_err("source above 64 KiB must fail before pipeline lookup");
    assert_eq!(error.operation, "source bounds");
}

#[test]
fn compute_buffer_pool_reuses_and_reinitializes_storage() {
    let context = context();
    let source = fixture("output[id] = input[id] + 1u;");
    let first = native(context.run_words_profiled(&source, "fixture", &[10, 20]));
    assert_eq!(first.output, [11, 21]);
    assert_eq!(context.buffer_allocations(), 2);
    assert_eq!(context.idle_buffer_count(), 2);
    assert_eq!(context.idle_buffer_bytes(), 16);

    let second = native(context.run_words_profiled(&source, "fixture", &[30, 40]));
    assert_eq!(second.output, [31, 41]);
    assert_eq!(context.buffer_allocations(), 2);
    assert_eq!(context.idle_buffer_count(), 2);

    // The third dispatch intentionally leaves output[1] untouched. Reusing the
    // output buffer must restore the original poison rather than expose [31].
    let partial = fixture("if (id == 0u) { output[id] = input[id] + 1u; }");
    let third = native(context.run_words_profiled(&partial, "fixture", &[50, 60]));
    assert_eq!(third.output, [51, 0xA5A5_A5A5]);
    assert_eq!(context.buffer_allocations(), 2);
    assert_eq!(context.idle_buffer_count(), 2);
}

#[test]
fn compute_buffer_pool_never_reuses_gated_in_flight_storage() {
    let context = context();
    let source = fixture("output[id] = input[id] ^ 5u;");
    let (first, gate) = native(context.submit_words_gated(&source, "fixture", &[7]));
    assert_eq!(context.buffer_allocations(), 2);
    assert_eq!(context.idle_buffer_count(), 0);

    let second = native(context.submit_words(&source, "fixture", &[11]));
    assert_eq!(context.buffer_allocations(), 4);
    assert_eq!(context.idle_buffer_count(), 0);
    gate.open();

    assert_eq!(native(context.wait(first)).output, [2]);
    assert_eq!(native(context.wait(second)).output, [14]);
    assert_eq!(context.buffer_allocations(), 4);
    assert_eq!(context.idle_buffer_count(), 4);
    assert_eq!(context.idle_buffer_bytes(), 16);

    let third = native(context.run_words(&source, "fixture", &[29]));
    assert_eq!(third, [24]);
    assert_eq!(context.buffer_allocations(), 4);
    assert_eq!(context.idle_buffer_count(), 4);
}

#[test]
fn compute_buffer_pool_is_bounded_by_count_and_bytes() {
    let context = context();
    let source = fixture("output[id] = input[id] ^ 1u;");
    for words in 1..=20 {
        let input = vec![0x1020_3040; words];
        let output = native(context.run_words(&source, "fixture", &input));
        assert_eq!(output, vec![0x1020_3041; words]);
    }
    assert_eq!(context.buffer_allocations(), 40);
    assert_eq!(context.idle_buffer_count(), 32);
    assert!(context.idle_buffer_bytes() <= 1024 * 1024);
}

#[test]
fn failed_compute_submissions_do_not_consume_pooled_buffers() {
    let context = context();
    let source = fixture("output[id] = input[id] + 1u;");
    assert_eq!(
        native(context.run_words(&source, "fixture", &[4, 5])),
        [5, 6]
    );
    let allocations = context.buffer_allocations();
    let idle = context.idle_buffer_count();

    let error = context
        .run_words("not valid MSL", "fixture", &[4])
        .expect_err("invalid source must fail");
    assert_eq!(error.operation, "newLibraryWithSource");
    let error = context
        .run_words(&source, "fixture", &[])
        .expect_err("empty input must fail");
    assert_eq!(error.operation, "dispatch bounds");
    let error = context
        .run_words_with_group_width(&source, "fixture", &[4], 0)
        .expect_err("zero width must fail");
    assert_eq!(error.operation, "threadgroup width");

    assert_eq!(context.buffer_allocations(), allocations);
    assert_eq!(context.idle_buffer_count(), idle);
}

#[test]
fn concurrent_compute_submissions_share_the_bounded_buffer_pool() {
    let context = context();
    let source = fixture("output[id] = input[id] ^ 5u;");
    let start = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (1_u32..=4)
            .map(|input| {
                let (context, source, start) = (&context, &source, &start);
                scope.spawn(move || {
                    start.wait();
                    native(context.run_words(source, "fixture", &[input]))
                })
            })
            .collect();
        for (input, worker) in (1_u32..=4).zip(workers) {
            assert_eq!(worker.join().unwrap(), [input ^ 5]);
        }
    });
    assert!(context.buffer_allocations() <= 8);
    assert!(context.idle_buffer_count() <= 8);
    assert!(context.idle_buffer_bytes() <= 1024 * 1024);
}

#[test]
fn compute_pipeline_cache_evicts_oldest_unused_key_and_keeps_pending_work_alive() {
    let context = context();
    // Seventeen entries in one source fit in Metal's input limit and exceed
    // Xenora's 16-pipeline cache. Each kernel writes a distinct result.
    let source: String = (0..=16)
        .map(|id| {
            fixture(&format!("output[id] = input[id] + {id}u;"))
                .replace("void fixture(", &format!("void entry{id}("))
        })
        .collect::<Vec<_>>()
        .join("\n");
    native(context.max_group_width(&source, "entry0"));
    let (pending, gate) = native(context.submit_words_gated(&source, "entry1", &[7]));
    for id in 2..16 {
        native(context.max_group_width(&source, &format!("entry{id}")));
    }
    native(context.max_group_width(&source, "entry0"));
    native(context.max_group_width(&source, "entry16"));
    gate.open();
    let finished = native(context.wait(pending));
    assert_eq!(finished.output, [8]);

    let recent = native(context.run_words_profiled(&source, "entry0", &[29]));
    assert!(pipeline_was_reused(&recent));
    assert_eq!(recent.output, [29]);
    let rebuilt = native(context.run_words_profiled(&source, "entry1", &[17]));
    assert!(!pipeline_was_reused(&rebuilt));
    assert_eq!(rebuilt.output, [18]);
}

#[test]
fn simultaneous_compute_submissions_share_one_pipeline_build() {
    let context = context();
    let source = fixture("output[id] = input[id] ^ 5u;");
    let start = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|input| {
                let (context, source, start) = (&context, &source, &start);
                scope.spawn(move || {
                    start.wait();
                    let token = native(context.submit_words(source, "fixture", &[input]));
                    let result = native(context.wait(token));
                    assert_eq!(result.output, [input ^ 5]);
                    usize::from(!pipeline_was_reused(&result))
                })
            })
            .collect();
        let builds: usize = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .sum();
        assert_eq!(builds, 1);
    });
}

#[test]
fn errors_propagate() {
    let context = context();
    let source = fixture("output[id] = input[id];");
    let error = context
        .run_words("not valid MSL", "fixture", &[25])
        .expect_err("invalid source must fail");
    assert_eq!(error.operation, "newLibraryWithSource");
    assert!(!error.detail.is_empty());
    let error = context
        .run_words(&source, "nonexistent_entry", &[25])
        .expect_err("missing entry must fail");
    assert_eq!(error.operation, "newFunctionWithName");
    let error = context
        .run_words(&source, "fixture", &[])
        .expect_err("empty dispatch must fail");
    assert_eq!(error.operation, "dispatch bounds");
    let error = context
        .run_words(&source, "fixture", &[0; 4097])
        .expect_err("excessive dispatch must fail");
    assert_eq!(error.operation, "dispatch bounds");
}

/// Identical outputs alone cannot show which width ran, so each thread also
/// reports the requested group width, its own group's size and its in-group
/// index (11, 11 and 10 bits).
#[test]
fn requested_threadgroup_width_is_dispatched() {
    const SOURCE: &str = r"
#include <metal_stdlib>
using namespace metal;
kernel void fixture(device const uint *input [[buffer(0)]],
                    device uint *output [[buffer(1)]],
                    uint id [[thread_position_in_grid]],
                    uint local [[thread_index_in_threadgroup]],
                    uint group_size [[threads_per_threadgroup]],
                    uint requested [[dispatch_threads_per_threadgroup]]) {
    output[id] = (requested << 21u) | (group_size << 10u) | local;
}
";
    let context = context();
    let limit = native(context.max_group_width(SOURCE, "fixture"));
    for (grid, width) in [(1000_usize, 33_usize), (4093, 64), (4096, 256), (65, 1024)] {
        if width > limit {
            println!("skipped grid={grid} width={width}: device/pipeline limit is {limit}");
            continue;
        }
        let profile =
            native(context.run_words_with_group_width(SOURCE, "fixture", &vec![0; grid], width));
        for (id, word) in profile.output.iter().enumerate() {
            // dispatchThreads trims the last group to the grid's remainder.
            let size = width.min(grid - id / width * width);
            let expected = u32::try_from((width << 21) | (size << 10) | (id % width)).unwrap();
            assert_eq!(*word, expected, "grid={grid} width={width} id={id}");
        }
    }
}

#[test]
#[ignore = "manual GPU timing run"]
fn compute_pipeline_reuse_benchmark() {
    const WARMUPS: usize = 10;
    const SAMPLES: usize = 101;
    let warm_context = context();
    let device = warm_context.device_name();
    let source = fixture("output[id] = input[id] * 7u + 3u;");
    let input = mixing_input(131);
    let expected: Vec<_> = input
        .iter()
        .map(|word| word.wrapping_mul(7).wrapping_add(3))
        .collect();
    let mut timings = [[[0.0; SAMPLES]; 4]; 2];

    for round in 0..WARMUPS + SAMPLES {
        let cold_context = context();
        // Alternate order so neither measurement always follows the other.
        let contexts = [&cold_context, &warm_context];
        for index in [round % 2, (round + 1) % 2] {
            let profile = native(contexts[index].run_words_profiled(&source, "fixture", &input));
            assert_eq!(profile.output, expected, "context={index} round={round}");
            if round >= WARMUPS {
                for (samples, seconds) in timings[index].iter_mut().zip([
                    profile.library_seconds,
                    profile.pipeline_seconds,
                    profile.host_seconds,
                    profile.gpu_seconds,
                ]) {
                    samples[round - WARMUPS] = seconds;
                }
            }
        }
    }
    for (label, [mut library, mut pipeline, mut host, mut gpu]) in
        ["fresh context", "repeated context"]
            .into_iter()
            .zip(timings)
    {
        println!(
            "device={device} {label} samples={SAMPLES} library_us[{}] pipeline_us[{}] host_us[{}] gpu_us[{}]",
            timing_summary(&mut library),
            timing_summary(&mut pipeline),
            timing_summary(&mut host),
            timing_summary(&mut gpu),
        );
    }
}


// PHOENIX_FIRST_LIGHT_V11: native hardware validation; no fixture result is
// counted as guest execution. Tests fail if Metal does not compile/execute.
#[test]
fn phoenix_v11_native_wave64_exchange() {
    use xenora_shader::native_wave64::{exchange_witness_msl,exchange_witness_reference};
    let input:Vec<u32>=(0..128u32).map(|i|i.wrapping_mul(0x9e3779b9)^0xa5a50001).collect();
    let expected=exchange_witness_reference(&input).unwrap();
    let out=context().run_words_with_group_width(&exchange_witness_msl(),"phoenix_wave64",&input,64).expect("native Wave64 exchange dispatch");
    assert_eq!(out.output,expected);
}
#[test]
fn phoenix_v11_native_rdna2_alu_dispatch() {
    use xenora_shader::native_wave64::{AluAbi,compile_alu_bytes};
    // v_lshl_add_u32 v2,v0,3,s3; s_endpgm. Mixed vector, immediate,
    // scalar source fields match the newly admitted native integer family.
    let code:Vec<u8>=[0xd7460002u32,(3u32<<18)|(131u32<<9)|256u32,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let abi=AluAbi{input_vgpr:0,lane_vgpr:None,output_vgpr:2,scalar_words:vec![(3,7)]};
    let msl=compile_alu_bytes(&code,&abi).unwrap();
    let input:Vec<u32>=(0..128u32).map(|i|i^0xdeadbeef).collect();
    let expected:Vec<u32>=input.iter().map(|v|v.wrapping_shl(3).wrapping_add(7)).collect();
    let p=context().run_words_with_group_width(&msl,"phoenix_native_alu",&input,64).expect("native decoded mixed ALU dispatch");
    assert_eq!(p.output,expected);
}

// PHOENIX_FIRST_LIGHT_V12: actual native hardware readback for raw SMEM.
#[test]
fn phoenix_v12_scalar_pointer_metal_dispatch(){
    use xenora_shader::native_wave64::{AluAbi,ScalarRegion,compile_alu_bytes_bound};
    let abi=AluAbi{input_vgpr:0,lane_vgpr:None,output_vgpr:1,scalar_words:vec![(4,0x1000),(5,0)]};
    let words=[0xf4080202u32,0xfa000040,0xbf8cc07f,0x7e020208,0xbf810000];
    let code:Vec<u8>=words.into_iter().flat_map(u32::to_le_bytes).collect();
    // v_mov_b32 v1,s8 is encoded separately and decoded, not synthesized.
    let region=ScalarRegion{guest_base:0x1000,input_word:0,words:32};
    let msl=compile_alu_bytes_bound(&code,&abi,&[region],128).unwrap();
    let input:Vec<u32>=(0..128).map(|i|i^0x12345678).collect();
    let out=context().run_words_with_group_width(&msl,"phoenix_native_alu",&input,64).expect("native scalar pointer dispatch");
    assert_eq!(out.output,vec![input[16];128]);
}

// PHOENIX_FIRST_LIGHT_V13: decode and execute binary32 inline 0.5.
#[test]
fn phoenix_v13_native_inline_float_dispatch(){
    use xenora_shader::native_wave64::{AluAbi,compile_alu_bytes};
    let code:Vec<u8>=[0x060000f0u32,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let abi=AluAbi{input_vgpr:0,lane_vgpr:None,output_vgpr:0,scalar_words:vec![]};
    let msl=compile_alu_bytes(&code,&abi).unwrap();
    let input:Vec<u32>=(0..128).map(|i|(i as f32*0.25).to_bits()).collect();
    let expected:Vec<u32>=input.iter().map(|x|(f32::from_bits(*x)+0.5).to_bits()).collect();
    let out=context().run_words_with_group_width(&msl,"phoenix_native_alu",&input,64).expect("native inline FP32 dispatch");
    assert_eq!(out.output,expected);
}

// Explicit structured mask and LDS witness. All 64 threads reach barriers;
// inactive lanes do not publish vector writes. Not guest shader execution.
#[test]
fn phoenix_v13_native_masked_lds_dispatch(){
    use xenora_shader::native_wave64::Mask64;
    use xenora_shader::wave64_execution::Execution;
    let input:Vec<u32>=(0..128).map(|i|i^0x87654321).collect();
    let mut expected=Vec::new();
    for group in input.chunks_exact(64){
        let values:[u32;64]=group.try_into().unwrap();
        let addresses=std::array::from_fn(|i|i as u32*4);
        let peer=std::array::from_fn(|i|(i as u32^32)*4);
        let mut w=Execution::new(256).unwrap();
        w.lds_write(&addresses,&values).unwrap();
        let mut result=values;
        w.enter_if(Mask64(0x55555555_aaaaaaaa)).unwrap();
        let loaded=w.lds_read(&peer,&values).unwrap();
        w.write_masked(&mut result,&loaded);
        w.enter_else().unwrap();
        let inverted=std::array::from_fn(|i|!values[i]);
        w.write_masked(&mut result,&inverted);
        w.end_if().unwrap();expected.extend_from_slice(&result);
    }
    let msl=r#"#include <metal_stdlib>
using namespace metal;
kernel void phoenix_mask_lds(device const uint* in [[buffer(0)]],device uint* out [[buffer(1)]],uint gid [[thread_position_in_grid]],uint lane [[thread_index_in_threadgroup]]) {
    threadgroup uint scratch[64]; uint v=in[gid]; scratch[lane]=v;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint mask=lane<32u?0xaaaaaaaau:0x55555555u;
    bool enabled=((mask>>(lane&31u))&1u)!=0u;
    uint result=enabled?scratch[lane^32u]:~v;
    threadgroup_barrier(mem_flags::mem_threadgroup);out[gid]=result;
}"#;
    let out=context().run_words_with_group_width(msl,"phoenix_mask_lds",&input,64).expect("native masked LDS dispatch");
    assert_eq!(out.output,expected);
}

// PHOENIX_FIRST_LIGHT_V14: execute decoded native log and partial wait on Metal.
#[test]
fn phoenix_v14_native_log_dispatch(){
    use xenora_shader::native_wave64::{AluAbi,compile_alu_bytes};
    let abi=AluAbi{input_vgpr:3,lane_vgpr:None,output_vgpr:3,scalar_words:vec![]};
    let code:Vec<u8>=[0x7e064f03u32,0xbf8c3f71,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let input:Vec<u32>=(0..128).map(|i|2.0f32.powi((i%16)-8).to_bits()).collect();
    let output=context().run_words_with_group_width(&compile_alu_bytes(&code,&abi).unwrap(),"phoenix_native_alu",&input,64).expect("native log dispatch");
    for (&a,&b) in output.output.iter().zip(&input){assert!((f32::from_bits(a)-f32::from_bits(b).log2()).abs()<0.0001);}
}

#[test]
fn phoenix_v15_native_fmac_exp_dispatch(){
    use xenora_shader::native_wave64::{AluAbi,compile_alu_bytes};
    let abi=AluAbi{input_vgpr:0,lane_vgpr:None,output_vgpr:0,scalar_words:vec![]};
    // v_fmac_f32 v0, 0.25, v0; v_exp_f32 v0,v0; s_endpgm
    let code:Vec<u8>=[0x560000ffu32,0x3e800000,0x7e004b00,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let input:Vec<u32>=(0..128).map(|i|((i%16)as f32/16.0).to_bits()).collect();
    let msl=compile_alu_bytes(&code,&abi).unwrap();
    let output=context().run_words_with_group_width(&msl,"phoenix_native_alu",&input,64).expect("V15 native fmac/exp");
    for (&a,&b) in output.output.iter().zip(&input){let x=f32::from_bits(b);assert!((f32::from_bits(a)-x.mul_add(0.25,x).exp2()).abs()<0.0001);}
}

#[test]
fn phoenix_v15_msaa_native_attachments(){
    let gpu=context();
    let color=gpu.phoenix_v15_msaa_attachment(1,1,4,false).expect("native 4x color");
    let depth=gpu.phoenix_v15_msaa_attachment(1,1,4,true).expect("native 4x depth stencil");
    drop((color,depth));
    assert!(gpu.phoenix_v15_msaa_attachment(0,1,4,false).is_err());
    assert!(gpu.phoenix_v15_msaa_attachment(1,1,3,true).is_err());
}

// PHOENIX_FIRST_LIGHT_V15

#[test]
fn phoenix_v16_cross_half_readlane_and_exec(){
    use xenora_shader::native_wave64::{AluAbi,compile_alu_bytes};
    let abi=AluAbi{input_vgpr:8,lane_vgpr:Some(4),output_vgpr:8,scalar_words:vec![]};
    // s0=v8[lane63]; EXEC&=(v4==0); v8=s0 (preserve inactive lanes).
    let code:Vec<u8>=[0xd7600000u32,0x00017f08,0x7da40880,0x7e100200,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let input:Vec<u32>=(0..128).map(|i|i^0x13579).collect();let mut expected=input.clone();expected[0]=input[63];expected[64]=input[127];
    let msl=compile_alu_bytes(&code,&abi).unwrap();let output=context().run_words_with_group_width(&msl,"phoenix_native_alu",&input,64).expect("V16 cross-half dispatch");assert_eq!(output.output,expected);
}
#[test]
fn phoenix_v16_native_heap_alias(){
    let gpu=context();let a=gpu.phoenix_v16_place_msaa(1,1,4,false,0x400000,None).expect("native color placement");
    let b=gpu.phoenix_v16_place_msaa(1,1,4,true,0x400000,Some(&a)).expect("native depth alias");assert!(a.aliases(&b));
    assert!(gpu.phoenix_v16_place_msaa(1,1,4,true,0x800000,Some(&a)).is_err());drop(a);drop(b);
}

// PHOENIX_FIRST_LIGHT_V16

#[test]
fn phoenix_v17_native_scalar_add_and_vcc_halves(){
    use xenora_shader::native_wave64::{AluAbi,compile_alu_bytes};
    let abi=AluAbi{input_vgpr:8,lane_vgpr:None,output_vgpr:8,scalar_words:vec![(0,1.25f32.to_bits()),(1,2.5f32.to_bits()),(106,0x80000001),(107,1)]};
    let input=vec![0u32;128];let gpu=context();
    let add:Vec<u8>=[0xd5030008u32,0x200,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let msl=compile_alu_bytes(&add,&abi).unwrap();let out=gpu.run_words_with_group_width(&msl,"phoenix_native_alu",&input,64).unwrap();assert_eq!(out.output,vec![3.75f32.to_bits();128]);
    let mask:Vec<u8>=[0xd5010008u32,0x01a90280,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let msl=compile_alu_bytes(&mask,&abi).unwrap();let out=gpu.run_words_with_group_width(&msl,"phoenix_native_alu",&input,64).unwrap();let expected:Vec<u32>=(0..128).map(|i|u32::from(matches!(i%64,0|31|32))).collect();assert_eq!(out.output,expected);
    let cmp:Vec<u8>=[0x7d841080u32,0xd5010008,0x01a90280,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let input:Vec<u32>=(0..128).map(|i|if matches!(i%64,2|33|63){0}else{1}).collect();
    let mut cmp_abi=abi.clone();cmp_abi.scalar_words.clear();let msl=compile_alu_bytes(&cmp,&cmp_abi).unwrap();
    let out=gpu.run_words_with_group_width(&msl,"phoenix_native_alu",&input,64).unwrap();let expected:Vec<u32>=input.iter().map(|&x|u32::from(x==0)).collect();assert_eq!(out.output,expected);
}

// PHOENIX_FIRST_LIGHT_V17

#[test]
fn phoenix_v18_native_attachment_clear(){
    let gpu=context();let c=gpu.phoenix_v16_place_msaa(8,8,4,false,0x400000,None).unwrap();let d=gpu.phoenix_v16_place_msaa(8,8,4,true,0x400000,None).unwrap();
    gpu.phoenix_v18_clear_msaa(&c,Some([17,45,200,255]),None,None).unwrap();gpu.phoenix_v18_clear_msaa(&d,None,Some(0.5),Some(3)).unwrap();
    let alias=gpu.phoenix_v16_place_msaa(8,8,4,false,0x400000,Some(&c)).unwrap();assert!(gpu.phoenix_v18_clear_msaa(&c,Some([0;4]),None,None).is_err());drop(alias);
}
#[test]
fn phoenix_v18_resource_pipeline_and_dispatch(){
    use xenora_shader::native_v15::{KernelAbi,Buffer,StorageImage,compile_wave64};
    use xenora_metal::texture_pipeline::{MetalRgba8Texture,Rgba8MipLevel,Rgba8TextureDesc};
    let gpu=context();let abi=KernelAbi{buffers:vec![Buffer{sgpr:0,slot:1,bytes:64}],images:vec![StorageImage{sgpr:8,slot:0,array:false}],initial:vec![(0,0),(2,0)],thread_id:Some(1),..Default::default()};
    let code:Vec<u8>=[0xe0381000u32,0x80000400,0xf0201f0a,0x00020401,2,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let msl=compile_wave64(&code,&abi).unwrap();assert!(gpu.max_group_width(&msl,"phoenix_native_resources_v15").unwrap()>=64);
    let initial=vec![0u8;64*4];let desc=Rgba8TextureDesc::new(64,1,1).unwrap();let texture=MetalRgba8Texture::upload(gpu.device(),desc,&[Rgba8MipLevel::new_packed(0,64,1,&initial)]).unwrap();
    let mut words=vec![0u32;16];words[..4].copy_from_slice(&[1.0f32.to_bits(),0.0f32.to_bits(),1.0f32.to_bits(),1.0f32.to_bits()]);
    assert_eq!(gpu.phoenix_v18_dispatch_resource_wave64(&msl,&words,&texture).unwrap(),vec![0;64]);assert_eq!(texture.read_back(gpu.device(),gpu.queue(),0).unwrap(),[255u8,0,255,255].repeat(64));
}

// PHOENIX_FIRST_LIGHT_V18

#[test]
fn phoenix_v21_native_cube_and_array_sampling(){
    let gpu=context();
    for (dim,n) in [(5,2usize),(5,13),(9,6),(10,12)]{
        let pixels:Vec<[u8;4]>=(0..n).map(|i|[i as u8+1,0x42,0x88,0xff]).collect();let expected:Vec<u32>=pixels.iter().copied().map(u32::from_le_bytes).collect();
        assert_eq!(gpu.phoenix_v21_sample_singletons(dim,&pixels).unwrap(),expected);
    }
    assert!(gpu.phoenix_v21_sample_singletons(9,&[[0;4];2]).is_err());
}

// PHOENIX_FIRST_LIGHT_V21

#[test]
fn phoenix_v29_native_swizzle_readback(){
    // DS_SWIZZLE, bit-mode XOR 1; two complete Wave64 groups.
    let msl=xenora_shader::native_wave64::phoenix_v29_swizzle_witness().unwrap();
    let input:Vec<u32>=(0..128).map(|i|i*17+3).collect();
    let result=context().run_words_with_group_width(&msl,"phoenix_native_alu",&input,64).expect("V29 native swizzle");
    let expected:Vec<u32>=(0..128).map(|i|input[i^1]).collect();
    assert_eq!(result.output,expected);
}

// PHOENIX_FIRST_LIGHT_V29
