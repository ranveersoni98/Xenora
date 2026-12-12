// SPDX-License-Identifier: GPL-3.0-or-later
//! Headless scaling probe. Run in release mode with validation off for timings.
//! Each GPU timestamp includes upload and the final sampling quad.

use xenora_metal::{MetalFxMode, MetalPresenter, NativeCompute, UpscaleFilter};

const SOURCE: (usize, usize) = (1280, 720);
const OUTPUT: (usize, usize) = (1920, 1080);
const PAIRS: usize = 101;

fn sample(
    presenter: &mut MetalPresenter,
    input: &[u8],
    spatial: bool,
) -> Result<u64, Box<dyn std::error::Error>> {
    let before = presenter.stats();
    let mut frame = presenter.acquire_frame()?;
    frame.encode_present_rgba8_scaled(input, SOURCE.0, SOURCE.1, UpscaleFilter::Bilinear, None)?;
    let result = frame.finish_and_wait()?;
    let after = presenter.stats();
    if after.spatial_bypassed_frames != before.spatial_bypassed_frames
        || after.spatial_encoded_frames != before.spatial_encoded_frames + u64::from(spatial)
    {
        return Err("requested scaling path was not used".into());
    }
    if after.gpu_sampled_frames != before.gpu_sampled_frames + 1 || after.gpu_ns_last == 0 {
        return Err("missing GPU timestamp".into());
    }
    // SAFETY: completion succeeded and this presenter has not acquired another frame.
    let pixels =
        unsafe { MetalPresenter::read_texture_rgba8(&result.texture, OUTPUT.0, OUTPUT.1)? };
    // Check the flat interior on both sides, away from the reconstruction edge.
    for (x, source_x) in [
        (OUTPUT.0 / 4, SOURCE.0 / 4),
        (3 * OUTPUT.0 / 4, 3 * SOURCE.0 / 4),
    ] {
        let dst = (OUTPUT.1 / 2 * OUTPUT.0 + x) * 4;
        let src = source_x * 4;
        if pixels[dst..dst + 4] != input[src..src + 4] {
            return Err("wrong color or stale frame".into());
        }
    }
    Ok(after.gpu_ns_last)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let gpu = NativeCompute::new()?;
    let mut presenters = [
        gpu.new_headless_presenter(OUTPUT.0, OUTPUT.1)?,
        gpu.new_headless_presenter(OUTPUT.0, OUTPUT.1)?,
    ];
    presenters[0].set_metalfx_mode(MetalFxMode::Off);
    presenters[1].set_metalfx_mode(MetalFxMode::Spatial);
    let mut samples = [Vec::new(), Vec::new()];
    let mut input = vec![0; SOURCE.0 * SOURCE.1 * 4];
    for pair in 0..PAIRS + 4 {
        for (index, pixel) in input.chunks_exact_mut(4).enumerate() {
            let left = index % SOURCE.0 < SOURCE.0 / 2;
            pixel.copy_from_slice(if left ^ (pair % 2 == 0) {
                &[255, 0, 0, 255]
            } else {
                &[0, 0, 255, 255]
            });
        }
        for i in [pair % 2, 1 - pair % 2] {
            let ns = sample(&mut presenters[i], &input, i == 1)?;
            if pair >= 4 {
                samples[i].push(ns);
            }
        }
    }
    println!(
        "device={} source={SOURCE:?} output={OUTPUT:?} pairs={PAIRS}",
        gpu.device_name()
    );
    for (path, mut values) in ["bilinear", "spatial"].into_iter().zip(samples) {
        values.sort_unstable();
        let pct = [50, 95, 99].map(|p| values[(p * values.len()).div_ceil(100) - 1]);
        println!("path={path} gpu_p50_p95_p99_ns={pct:?}");
    }
    Ok(())
}
