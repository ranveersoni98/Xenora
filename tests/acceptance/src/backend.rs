// SPDX-License-Identifier: GPL-3.0-or-later

//! V5 features that the guest command path cannot reach yet, run directly on
//! the production Metal backend: a depth-tested scene, a blended scene and a
//! translated compute shader that produces the texture a translated pixel
//! stage then samples. These records are backend evidence, not application
//! evidence.

use xenora_metal::sampler::MetalSampler;
use xenora_metal::texture_pipeline::{MetalRgba8Texture, Rgba8MipLevel, Rgba8TextureDesc};
use xenora_metal::{
    BlendDraw, BlendFactor, BlendOperation, BlendPass, BlendState, ColorWriteMask, DepthCompare,
    DepthDraw, DepthFill, DepthPass, DepthState, NativeCompute,
};

use crate::raster::{self, A, B, Rgba, SIZE, Triangle};
use crate::record::{Failure, FailureClass, Record, digest};

const LIMITATIONS: &str =
    "Called on the Metal backend directly. No guest export reaches this feature.";
/// A third triangle overlapping both scene triangles.
const C: Triangle = [(9, 129), (249, 121), (129, 251)];

fn record(case: &str, expected: String) -> Record {
    Record {
        milestone: "V5",
        fixture: "tests/acceptance/src/backend.rs".into(),
        case: case.into(),
        engine: "n/a".into(),
        runtime: "NativeCompute, no guest".into(),
        gpu_backend: "metal",
        expected,
        actual: String::new(),
        cleanup: "resources dropped with the call".into(),
        limitations: LIMITATIONS,
        failure: None,
        blocker: None,
    }
}

/// Clip-space position of a quarter-pixel vertex at depth `z`.
fn clip(triangle: &Triangle, z: f32) -> [[f32; 4]; 3] {
    triangle.map(|(x, y)| [x as f32 / 128.0 - 1.0, 1.0 - y as f32 / 128.0, z, 1.0])
}

fn finish(mut record: Record, result: Result<(String, Option<Failure>), String>) -> Record {
    match result {
        Ok((actual, failure)) => {
            record.actual = actual;
            record.failure = failure;
        }
        Err(error) => record.failure = Some(Failure::new(FailureClass::Setup, error)),
    }
    record
}

fn pixels_failure(actual: &[u8], expected: &[u8], tolerance: u8) -> Option<Failure> {
    raster::difference(actual, expected, tolerance)
        .map(|detail| Failure::new(FailureClass::WrongResult, detail))
}

/// Far, near and middle triangles drawn in that order with a less-than test.
fn depth(gpu: &NativeCompute) -> Record {
    let draws = [
        (&A, 0.75f32, [200, 40, 40, 255]),
        (&B, 0.25, [40, 200, 40, 255]),
        (&C, 0.5, [40, 40, 200, 255]),
    ];
    let clear: Rgba = [5, 6, 7, 255];
    let nearest = |x, y| {
        draws
            .iter()
            .filter(|(triangle, _, _)| raster::covers(triangle, x, y))
            .min_by(|a, b| a.1.total_cmp(&b.1))
    };
    let expected = raster::paint(clear, |x, y| nearest(x, y).map(|&(_, _, color)| color));
    let expected_depth: Vec<f32> = (0..SIZE * SIZE)
        .map(|n| nearest(n % SIZE, n / SIZE).map_or(1.0, |&(_, z, _)| z))
        .collect();
    let record = record(
        "depth/three-overlapping",
        format!("nearest fragment per pixel, colour {}", digest(&expected)),
    );
    let passes = draws.map(|(triangle, z, color)| DepthDraw {
        positions: clip(triangle, z),
        fill: DepthFill::Flat(color),
        depth: DepthState {
            compare: DepthCompare::Less,
            write: true,
        },
    });
    let result = gpu
        .render_depth(&DepthPass {
            extent: [SIZE, SIZE],
            clear_color: clear,
            clear_depth: Some(1.0),
            draws: &passes,
            texture: None,
        })
        .map_err(|error| error.to_string())
        .map(|output| {
            let failure = pixels_failure(&output.color, &expected, 0).or_else(|| {
                (output.depth.as_deref() != Some(&expected_depth))
                    .then(|| Failure::new(FailureClass::WrongResult, "stored depth values differ"))
            });
            (format!("colour {}", digest(&output.color)), failure)
        });
    finish(record, result)
}

/// An opaque triangle, an additive one and a source-alpha one.
fn blend(gpu: &NativeCompute) -> Record {
    let clear: Rgba = [0, 0, 0, 255];
    let base: Rgba = [100, 60, 20, 255];
    let added: Rgba = [200, 30, 40, 255];
    let veil: Rgba = [0, 255, 255, 128];
    let expected = raster::paint(clear, |x, y| {
        let mut color = clear;
        let mut touched = false;
        if raster::covers(&A, x, y) {
            color = base;
            touched = true;
        }
        if raster::covers(&B, x, y) {
            color = std::array::from_fn(|i| color[i].saturating_add(added[i]));
            touched = true;
        }
        if raster::covers(&C, x, y) {
            // result = source * a + destination * (1 - a), alpha kept.
            let a = f64::from(veil[3]) / 255.0;
            for i in 0..3 {
                color[i] = (f64::from(veil[i]) * a + f64::from(color[i]) * (1.0 - a)).round() as u8;
            }
            touched = true;
        }
        touched.then_some(color)
    });
    let record = record(
        "blend/opaque-additive-alpha",
        format!("{} within 1 per channel", digest(&expected)),
    );
    let equation = |source, destination| BlendState {
        source_rgb: source,
        destination_rgb: destination,
        rgb_operation: BlendOperation::Add,
        source_alpha: BlendFactor::Zero,
        destination_alpha: BlendFactor::One,
        alpha_operation: BlendOperation::Add,
    };
    let draw = |triangle: &Triangle, color, blend| BlendDraw {
        positions: clip(triangle, 0.5),
        color,
        blend,
        write_mask: ColorWriteMask::ALL,
    };
    let draws = [
        draw(&A, base, None),
        draw(
            &B,
            added,
            Some(equation(BlendFactor::One, BlendFactor::One)),
        ),
        draw(
            &C,
            veil,
            Some(equation(
                BlendFactor::SourceAlpha,
                BlendFactor::OneMinusSourceAlpha,
            )),
        ),
    ];
    let result = gpu
        .render_blend(&BlendPass {
            extent: [SIZE, SIZE],
            clear_color: clear,
            draws: &draws,
        })
        .map_err(|error| error.to_string())
        .map(|pixels| {
            let failure = pixels_failure(&pixels, &expected, 1);
            (format!("colour {}", digest(&pixels)), failure)
        });
    finish(record, result)
}

/// Run the translated `add` compute shader over texel words, upload its output
/// as a texture and sample it with the translated pixel stage.
fn compute_then_sample(gpu: &NativeCompute) -> Record {
    // The shader adds 0x12345678 to each word, wrapping (benchmarks manifest
    // and fixtures/rdna2/add.s).
    let input: Vec<u32> = (0..16)
        .map(|n| 0xff00_0000u32.wrapping_add(n * 0x0010_0703))
        .collect();
    let texel =
        |x: usize, y: usize| -> Rgba { input[y * 4 + x].wrapping_add(0x1234_5678).to_le_bytes() };
    let clear: Rgba = [9, 9, 9, 255];
    let expected = raster::textured(&A, texel, clear);
    let record = record(
        "compute-to-texture/add-then-sample",
        format!("sampled compute output {}", digest(&expected)),
    );
    let run = || -> Result<Vec<u8>, String> {
        let error = |error: xenora_metal::MetalError| error.to_string();
        let compute = xenora_shader::compile(
            xenora_shader::Architecture::Gfx1030,
            include_bytes!("../../../fixtures/rdna2/add.bin"),
        )
        .map_err(|error| error.to_string())?;
        let words = gpu
            .run_words(&compute.msl, xenora_shader::ENTRY_POINT, &input)
            .map_err(error)?;
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        let description = Rgba8TextureDesc::new(4, 4, 1).map_err(error)?;
        let level = Rgba8MipLevel::new_packed(0, 4, 4, &bytes);
        let texture =
            MetalRgba8Texture::upload(gpu.device(), description, &[level]).map_err(error)?;
        let sampler = MetalSampler::new(gpu.device(), xenora_texture::SamplerDesc::nearest_clamp())
            .map_err(error)?;
        let coordinates = A.map(|(x, y)| [x as f32 / 256.0, y as f32 / 256.0, 0.0, 0.0]);
        gpu.render_rgba8_sampled(
            &crate::scene::sampling_shader()?,
            [
                xenora_shader::VERTEX_ENTRY_POINT,
                xenora_shader::PIXEL_ENTRY_POINT,
            ],
            &clip(&A, 0.5),
            &coordinates,
            [SIZE, SIZE],
            clear,
            Some((&texture, &sampler)),
        )
        .map_err(error)
    };
    let result = run().map(|pixels| {
        let failure = pixels_failure(&pixels, &expected, 0);
        (format!("colour {}", digest(&pixels)), failure)
    });
    finish(record, result)
}

/// The backend-only V5 cases.
pub fn run_backend() -> Vec<Record> {
    match NativeCompute::new() {
        Ok(gpu) => vec![depth(&gpu), blend(&gpu), compute_then_sample(&gpu)],
        Err(error) => {
            let mut record = record("device", "a native Metal device".into());
            record.failure = Some(Failure::new(FailureClass::Setup, error.to_string()));
            vec![record]
        }
    }
}
