// SPDX-License-Identifier: GPL-3.0-or-later
//! Small repeatable timing harness for the DSP primitives.
//!
//! This is a development measurement tool, not a real-time guarantee. Run it
//! on an idle machine in release mode and record the hardware, OS and revision.

use std::hint::black_box;
use std::time::Instant;

use xenora_audio_dsp::{
    Biquad, Compressor, CompressorParameters, Resampler, ResamplerQuality, Reverb,
    ReverbParameters, StateVariableFilter, StateVariableFilterType,
};

const FRAMES: usize = 480;
const CHANNELS: usize = 2;
const ITERATIONS: usize = 1_000;

fn bench(name: &str, mut operation: impl FnMut()) {
    for _ in 0..100 {
        operation();
    }
    let mut samples = Vec::with_capacity(ITERATIONS);
    for _ in 0..ITERATIONS {
        let start = Instant::now();
        operation();
        samples.push(start.elapsed().as_nanos());
    }
    samples.sort_unstable();
    let median = samples[ITERATIONS / 2];
    let p95 = samples[ITERATIONS * 95 / 100];
    println!("{name}: median={median} ns/quantum p95={p95} ns/quantum");
}

fn input() -> Vec<f32> {
    (0..FRAMES * CHANNELS)
        .map(|index| ((index % CHANNELS * 2 + 1) as f32) * 0.1 + 0.2)
        .collect()
}

fn main() {
    let input = input();
    let mut output = vec![0.0f32; input.len()];

    let mut state_variable =
        StateVariableFilter::new(StateVariableFilterType::LowPass, 0.5, 0.75, CHANNELS).unwrap();
    bench("state-variable stereo 480f", || {
        state_variable
            .process_interleaved(black_box(&input), black_box(&mut output))
            .unwrap();
    });

    let mut biquad =
        Biquad::low_pass(48_000, 1_000.0, std::f64::consts::FRAC_1_SQRT_2, CHANNELS).unwrap();
    bench("cookbook-biquad stereo 480f", || {
        biquad
            .process_interleaved(black_box(&input), black_box(&mut output))
            .unwrap();
    });

    let mut compressor = Compressor::new(CompressorParameters::default()).unwrap();
    bench("compressor stereo 480f", || {
        compressor
            .process_interleaved(black_box(&input), black_box(&mut output))
            .unwrap();
    });

    let mut reverb = Reverb::new(ReverbParameters::default()).unwrap();
    bench("reverb stereo 480f", || {
        reverb
            .process_interleaved(black_box(&input), black_box(&mut output))
            .unwrap();
    });

    let resample_input = vec![0.1f32; 441 * CHANNELS];
    let mut resample_output = vec![0.0f32; FRAMES * CHANNELS];
    let mut resampler =
        Resampler::new(44_100, 48_000, ResamplerQuality::Balanced, CHANNELS).unwrap();
    bench("resample-balanced 44.1>48 stereo 480f", || {
        resampler
            .process_interleaved(
                black_box(&resample_input),
                black_box(&mut resample_output),
                false,
            )
            .unwrap();
    });

    let mut high_resampler =
        Resampler::new(44_100, 48_000, ResamplerQuality::High, CHANNELS).unwrap();
    bench("resample-high 44.1>48 stereo 480f", || {
        high_resampler
            .process_interleaved(
                black_box(&resample_input),
                black_box(&mut resample_output),
                false,
            )
            .unwrap();
    });

    let downsample_input = vec![0.1f32; 960 * CHANNELS];
    let mut downsampler = Resampler::new(96_000, 48_000, ResamplerQuality::High, CHANNELS).unwrap();
    bench("resample-high 96>48 stereo 480f", || {
        downsampler
            .process_interleaved(
                black_box(&downsample_input),
                black_box(&mut resample_output),
                false,
            )
            .unwrap();
    });
}
