// SPDX-License-Identifier: GPL-3.0-or-later

//! V8 native Metal measurements: one translated render with readback, one
//! translated compute dispatch, and a texture readback. Results are compared
//! with independent expectations on every sample.

use std::time::Instant;

use objc2_metal::MTLDevice as _;
use xenora_metal::texture_pipeline::{MetalRgba8Texture, Rgba8MipLevel, Rgba8TextureDesc};
use xenora_metal::{MetalError, NativeCompute};

use crate::bench::Metric;
use crate::raster::{self, A, SIZE};

const WARMUP: usize = 10;
const SAMPLES: usize = 200;
const WORDS: usize = 4096;

fn metric(
    name: &str,
    workload: &str,
    quick: bool,
    mut sample: impl FnMut() -> Result<f64, String>,
) -> Metric {
    let (warmup, count) = if quick { (1, 3) } else { (WARMUP, SAMPLES) };
    let mut run = || -> Result<Vec<f64>, String> {
        for _ in 0..warmup {
            sample()?;
        }
        (0..count).map(|_| sample()).collect()
    };
    Metric {
        name: name.into(),
        unit: "us",
        workload: workload.into(),
        warmup,
        samples: run(),
    }
}

/// The Metal group.
pub fn run(quick: bool) -> Vec<Metric> {
    let error = |error: MetalError| error.to_string();
    let gpu = match NativeCompute::new() {
        Ok(gpu) => gpu,
        Err(failure) => {
            return vec![Metric {
                name: "metal/device".into(),
                unit: "us",
                workload: "create the device".into(),
                warmup: 0,
                samples: Err(failure.to_string()),
            }];
        }
    };

    let msl = xenora::hosted_graphics::compile_rgba_shader().map_err(|e| e.to_string());
    let positions = A.map(|(x, y)| [x as f32 / 128.0 - 1.0, 1.0 - y as f32 / 128.0, 0.5, 1.0]);
    let expected = raster::flat(&A, [255, 0, 0, 255], [0, 0, 0, 255]);
    let render = || -> Result<(f64, Option<f64>), String> {
        let msl = msl.as_ref().map_err(Clone::clone)?;
        let started = Instant::now();
        let (pixels, gpu_seconds) = gpu
            .render_rgba8_profiled(
                msl,
                [
                    xenora_shader::VERTEX_ENTRY_POINT,
                    xenora_shader::PIXEL_ENTRY_POINT,
                ],
                &positions,
                &[[0.0; 4]; 3],
                [SIZE, SIZE],
                [0, 0, 0, 255],
            )
            .map_err(error)?;
        let host = started.elapsed().as_secs_f64() * 1e6;
        if pixels != expected {
            return Err("rendered pixels differ".into());
        }
        Ok((host, gpu_seconds.map(|seconds| seconds * 1e6)))
    };

    let shader = xenora_shader::compile(
        xenora_shader::Architecture::Gfx1030,
        include_bytes!("../../../fixtures/rdna2/add.bin"),
    )
    .map_err(|e| e.to_string());
    let input: Vec<u32> = (0..WORDS as u32)
        .map(|n| n.wrapping_mul(0x0101_0101))
        .collect();
    let dispatch = || -> Result<(f64, f64), String> {
        let shader = shader.as_ref().map_err(Clone::clone)?;
        let profile = gpu
            .run_words_profiled(&shader.msl, xenora_shader::ENTRY_POINT, &input)
            .map_err(error)?;
        let right = profile.output.len() == input.len()
            && profile
                .output
                .iter()
                .zip(&input)
                .all(|(&out, &word)| out == word.wrapping_add(0x1234_5678));
        if !right {
            return Err("compute output differs".into());
        }
        Ok((profile.host_seconds * 1e6, profile.gpu_seconds * 1e6))
    };

    let texels: Vec<u8> = (0..SIZE * SIZE * 4).map(|n| (n % 251) as u8).collect();
    let device = gpu.device();
    let texture = Rgba8TextureDesc::new(SIZE, SIZE, 1)
        .and_then(|desc| {
            let level = Rgba8MipLevel::new_packed(0, SIZE, SIZE, &texels);
            MetalRgba8Texture::upload(device, desc, &[level])
        })
        .map_err(error);
    let queue = device.newCommandQueue().ok_or("no command queue");

    let (warmup, count) = if quick { (1, 3) } else { (WARMUP, SAMPLES) };
    let pair_metric = |name: &str, workload: &str, samples: Result<Vec<f64>, String>| Metric {
        name: name.into(),
        unit: "us",
        workload: workload.into(),
        warmup,
        samples,
    };
    let (render_host, render_gpu) = crate::bench::collect_pair(warmup, count, || {
        let (host, gpu_time) = render()?;
        Ok((Ok(host), gpu_time.ok_or_else(|| "no GPU timestamps".into())))
    });
    let (compute_host, compute_gpu) = crate::bench::collect_pair(warmup, count, || {
        let (host, gpu_time) = dispatch()?;
        Ok((Ok(host), Ok(gpu_time)))
    });

    vec![
        pair_metric(
            "metal/render-64x64/host",
            "translated flat stages, draw and readback",
            render_host,
        ),
        pair_metric(
            "metal/render-64x64/gpu",
            "GPU command time of the same draw",
            render_gpu,
        ),
        pair_metric(
            "metal/compute-4096-words/host",
            "translated gfx1030 add, submit to completion",
            compute_host,
        ),
        pair_metric(
            "metal/compute-4096-words/gpu",
            "GPU command time of the same dispatch",
            compute_gpu,
        ),
        metric(
            "metal/texture-readback-64x64",
            "read 16 KiB back from a private RGBA8 texture",
            quick,
            || {
                let texture = texture.as_ref().map_err(Clone::clone)?;
                let queue = queue.as_ref().map_err(|e| e.to_string())?;
                let started = Instant::now();
                let bytes = texture.read_back(device, queue, 0).map_err(error)?;
                let elapsed = started.elapsed().as_secs_f64() * 1e6;
                if bytes != texels {
                    return Err("readback differs".into());
                }
                Ok(elapsed)
            },
        ),
    ]
}
