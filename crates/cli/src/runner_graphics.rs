// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared graphics adapters for hosted PE workers.

use std::error::Error;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::frame_profile::MetalRenderProfile;

use xenora_loader::ServicesState;
use xenora_loader::graphics::{
    D3D12_TEXTURE_ADDRESS_MODE_BORDER, D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
    D3D12_TEXTURE_ADDRESS_MODE_MIRROR, D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE,
    D3D12_TEXTURE_ADDRESS_MODE_WRAP, FenceOperation, GraphicsBackendId, GraphicsError, NativeFence,
    SamplerDesc as GuestSamplerDesc, TextureFormat, TexturedDraw, TranslatedDraw,
};
use xenora_metal::frame::MetalFrameBackend;
use xenora_metal::sampler::MetalSampler;
use xenora_metal::texture_pipeline::{MetalRgba8Texture, Rgba8MipLevel, Rgba8TextureDesc};
use xenora_metal::{
    DepthCompare, IndexBuffer, NativeCompute, TranslatedConstantBuffer, TranslatedDepth,
    TranslatedIndexedScene,
};
use xenora_shader::{Architecture, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT, compile_graphics};
use xenora_texture::{AddressMode, Bc1Upload, Bc1UploadDesc, BorderColor, SamplerDesc};

#[derive(Clone, Copy)]
pub enum Backend {
    Reference,
    Metal,
}

impl Backend {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "reference" => Some(Self::Reference),
            "metal" => Some(Self::Metal),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Reference => "reference",
            Self::Metal => "metal",
        }
    }

    pub fn id(self) -> GraphicsBackendId {
        match self {
            Self::Reference => GraphicsBackendId::SoftwareReference,
            Self::Metal => GraphicsBackendId::MetalNative,
        }
    }
}

pub fn compile_rgba_shader() -> Result<String, Box<dyn Error>> {
    Ok(compile_graphics(
        Architecture::Gfx1030,
        include_bytes!("../../../fixtures/rdna2/x9-constant-vs.bin"),
        include_bytes!("../../../fixtures/rdna2/x9-constant-ps.bin"),
    )?
    .msl)
}

/// Pixel stage that interpolates parameter 0 and samples `tex0` through
/// `samp0`: the translated `image_sample_lz` pair used by guest texture
/// binding. The vertex stage is the repository's varying fixture.
const IMAGE_SAMPLE_LZ_PS: &[u8] = &[
    0x00, 0x00, 0x08, 0xc8, 0x01, 0x00, 0x09, 0xc8, 0x00, 0x01, 0x0c, 0xc8, 0x01, 0x01, 0x0d, 0xc8,
    0x08, 0x0f, 0x9c, 0xf0, 0x02, 0x04, 0x40, 0x00, 0x0f, 0x18, 0x00, 0xf8, 0x04, 0x05, 0x06, 0x07,
    0x00, 0x00, 0x81, 0xbf,
];

pub fn compile_sampled_shader() -> Result<String, Box<dyn Error>> {
    Ok(compile_graphics(
        Architecture::Gfx1030,
        include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin"),
        IMAGE_SAMPLE_LZ_PS,
    )?
    .msl)
}

pub fn install_metal(state: &ServicesState) -> Result<(), Box<dyn Error>> {
    install_metal_backend(state, None)
}

pub fn install_metal_profiled(
    state: &ServicesState,
    profile: Arc<MetalRenderProfile>,
) -> Result<(), Box<dyn Error>> {
    install_metal_backend(state, Some(profile))
}

fn install_metal_backend(
    state: &ServicesState,
    profile: Option<Arc<MetalRenderProfile>>,
) -> Result<(), Box<dyn Error>> {
    let flat_msl = compile_rgba_shader()?;
    let sampled_msl = compile_sampled_shader()?;
    let gpu = Arc::new(NativeCompute::new()?);
    let mut graphics = state
        .graphics
        .lock()
        .map_err(|_| "the hosted graphics context is poisoned")?;
    let fence_gpu = Arc::clone(&gpu);
    graphics.set_native_fence_factory(move |initial| {
        let fence = fence_gpu.new_render_fence(initial).map_err(backend_error)?;
        let adapter: NativeFence = Box::new(move |operation| {
            match operation {
                FenceOperation::CompletedValue => fence.completed_value(),
                FenceOperation::Signal(value) => fence.signal(value),
                FenceOperation::QueueWait { value, timeout } => fence.queue_wait(value, timeout),
                FenceOperation::HostWait { value, timeout } => fence.host_wait(value, timeout),
            }
            .map_err(backend_error)
        });
        Ok(adapter)
    })?;
    graphics.set_frame_backend(MetalFrameBackend::new(&gpu)?)?;
    let flat_gpu = Arc::clone(&gpu);
    let flat_profile = profile.clone();
    graphics.set_metal_backend(move |vertices, (width, height), clear| {
        profile_draw(flat_profile.as_deref(), |profiled| {
            let entries = [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT];
            let colors = &[[0.0; 4]; 3];
            let extent = [width, height];
            if profiled {
                flat_gpu.render_rgba8_profiled(&flat_msl, entries, vertices, colors, extent, clear)
            } else {
                flat_gpu
                    .render_rgba8(&flat_msl, entries, vertices, colors, extent, clear)
                    .map(|pixels| (pixels, None))
            }
            .map_err(backend_error)
        })
    });
    let sampled_gpu = Arc::clone(&gpu);
    graphics.set_metal_textured_backend(move |draw| {
        profile_draw(profile.as_deref(), |_| {
            render_sampled(&sampled_gpu, &sampled_msl, draw).map(|pixels| (pixels, None))
        })
    });
    let translated_gpu = Arc::clone(&gpu);
    graphics.set_metal_translated_backend(move |draw| render_translated(&translated_gpu, draw));
    if gpu.supports_raytracing() {
        graphics.set_raytracing_backend(
            xenora_metal::raytracing::PersistentRaytracingBackend::new(&gpu)?,
        )?;
    }
    Ok(())
}

fn profile_draw(
    profile: Option<&MetalRenderProfile>,
    draw: impl FnOnce(bool) -> Result<(Vec<u8>, Option<f64>), GraphicsError>,
) -> Result<Vec<u8>, GraphicsError> {
    let Some(profile) = profile else {
        return draw(false).map(|(pixels, _)| pixels);
    };
    let started = Instant::now();
    let (pixels, gpu_seconds) = draw(true)?;
    let elapsed = Instant::now()
        .checked_duration_since(started)
        .ok_or_else(|| backend_error("Metal profile clock moved backwards"))?;
    let gpu_elapsed = gpu_seconds
        .filter(|&seconds| seconds > 0.0)
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());
    profile
        .record(elapsed, gpu_elapsed)
        .map_err(backend_error)?;
    Ok(pixels)
}

/// Submit one guest textured draw through the production Metal device.
fn render_sampled(
    gpu: &NativeCompute,
    msl: &str,
    draw: &TexturedDraw<'_>,
) -> Result<Vec<u8>, GraphicsError> {
    let address = |mode| match mode {
        D3D12_TEXTURE_ADDRESS_MODE_CLAMP => Ok(AddressMode::ClampToEdge),
        D3D12_TEXTURE_ADDRESS_MODE_WRAP => Ok(AddressMode::Wrap),
        D3D12_TEXTURE_ADDRESS_MODE_MIRROR => Ok(AddressMode::Mirror),
        D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE => Ok(AddressMode::MirrorOnce),
        D3D12_TEXTURE_ADDRESS_MODE_BORDER => Ok(AddressMode::ClampToBorder),
        _ => Err(GraphicsError::Unsupported("sampler address mode")),
    };
    let mut sampler_desc = SamplerDesc::nearest_clamp();
    sampler_desc.address_u = address(draw.sampler.address_u)?;
    sampler_desc.address_v = address(draw.sampler.address_v)?;
    sampler_desc.border_color = border_color(&draw.sampler)?;
    let sampler = MetalSampler::new(gpu.device(), sampler_desc).map_err(backend_error)?;
    let entries = [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT];
    let extent = [draw.viewport.0, draw.viewport.1];
    let width = draw.texture.width as usize;
    let height = draw.texture.height as usize;
    match draw.texture.format {
        TextureFormat::Rgba8Unorm => {
            let desc = Rgba8TextureDesc::new(width, height, 1).map_err(backend_error)?;
            let level = Rgba8MipLevel::new_packed(0, width, height, draw.texture.bytes);
            let texture =
                MetalRgba8Texture::upload(gpu.device(), desc, &[level]).map_err(backend_error)?;
            gpu.render_rgba8_sampled(
                msl,
                entries,
                &draw.positions,
                &draw.texcoords,
                extent,
                draw.clear_color,
                Some((&texture, &sampler)),
            )
            .map_err(backend_error)
        }
        TextureFormat::Bc1Unorm => {
            let row_pitch = width.div_ceil(4) * 8;
            let desc = Bc1UploadDesc {
                width,
                height,
                mips: 1,
                layers: 1,
                format: 1,
                usage: 1,
                row_pitch,
                slice_pitch: row_pitch * height.div_ceil(4),
            };
            let upload = Bc1Upload::new(draw.texture.bytes, desc)
                .map_err(|error| GraphicsError::BackendError(format!("BC1 upload: {error:?}")))?;
            gpu.render_rgba8_sampled_bc1(
                msl,
                entries,
                &draw.positions,
                &draw.texcoords,
                extent,
                draw.clear_color,
                &upload,
                &sampler,
            )
            .map_err(backend_error)
        }
    }
}

/// Submit one complete translated indexed draw through the production Metal device.
fn render_translated(
    gpu: &NativeCompute,
    draw: &TranslatedDraw<'_>,
) -> Result<xenora_loader::graphics::TranslatedDrawOutput, GraphicsError> {
    let texture = draw
        .texture
        .map(|view| {
            let desc = Rgba8TextureDesc::new(view.width as usize, view.height as usize, 1)
                .map_err(backend_error)?;
            let level =
                Rgba8MipLevel::new_packed(0, view.width as usize, view.height as usize, view.bytes);
            MetalRgba8Texture::upload(gpu.device(), desc, &[level]).map_err(backend_error)
        })
        .transpose()?;
    let sampler =
        MetalSampler::new(gpu.device(), SamplerDesc::nearest_clamp()).map_err(backend_error)?;
    let texture_binding = texture.as_ref().map(|texture| (texture, &sampler));
    let constants = draw.constant_buffer.map(|bytes| {
        [
            TranslatedConstantBuffer { slot: 0, bytes },
            TranslatedConstantBuffer { slot: 0, bytes },
        ]
    });
    let (vertex_constants, fragment_constants) = if let Some(constants) = &constants {
        (&constants[..1], &constants[1..])
    } else {
        (&[][..], &[][..])
    };
    let indices = match (draw.indices16, draw.indices32) {
        (Some(indices), None) => IndexBuffer::U16(indices),
        (None, Some(indices)) => IndexBuffer::U32(indices),
        _ => {
            return Err(GraphicsError::InvalidDescriptor);
        }
    };
    let output = gpu
        .render_translated_indexed(&TranslatedIndexedScene {
            source: draw.msl,
            entries: [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT],
            extent: draw.extent,
            clear_color: draw.clear_color,
            positions: draw.positions,
            attributes: draw.attributes,
            indices,
            start_index: draw.start_index,
            index_count: draw.index_count,
            base_vertex: draw.base_vertex,
            texture: texture_binding,
            vertex_constants,
            fragment_constants,
            depth: draw.depth.map(|(clear, test, write)| TranslatedDepth {
                clear,
                compare: if test {
                    DepthCompare::Less
                } else {
                    DepthCompare::Always
                },
                write,
            }),
        })
        .map_err(backend_error)?;
    Ok(xenora_loader::graphics::TranslatedDrawOutput {
        color: output.color,
        depth: output.depth,
    })
}

fn backend_error(error: impl std::fmt::Display) -> GraphicsError {
    GraphicsError::BackendError(error.to_string())
}

/// The border colour a native Metal sampler can hold. The loader refuses a
/// colour Metal cannot represent when an axis reads the border, and D3D12
/// ignores the colour when no axis does.
fn border_color(sampler: &GuestSamplerDesc) -> Result<BorderColor, GraphicsError> {
    let colour = sampler.border_color;
    if colour == [0.0, 0.0, 0.0, 0.0] {
        return Ok(BorderColor::TransparentBlack);
    }
    if colour == [0.0, 0.0, 0.0, 1.0] {
        return Ok(BorderColor::OpaqueBlack);
    }
    if colour == [1.0, 1.0, 1.0, 1.0] {
        return Ok(BorderColor::OpaqueWhite);
    }
    if [sampler.address_u, sampler.address_v, sampler.address_w]
        .contains(&D3D12_TEXTURE_ADDRESS_MODE_BORDER)
    {
        return Err(GraphicsError::Unsupported(
            "sampler border colour other than transparent black, opaque black or opaque white",
        ));
    }
    // No axis reads the border, so D3D12 ignores the colour.
    Ok(BorderColor::TransparentBlack)
}

pub fn trace(state: &ServicesState) {
    let Ok(graphics) = state.graphics.lock() else {
        return;
    };
    let presentation = Arc::clone(&graphics.last_presentation);
    drop(graphics);
    let Ok(frame) = presentation.lock() else {
        return;
    };
    let backend = match frame.backend {
        Some(GraphicsBackendId::SoftwareReference) => Backend::Reference.name(),
        Some(GraphicsBackendId::MetalNative) => Backend::Metal.name(),
        None => "none",
    };
    eprintln!(
        "trace graphics backend={backend} frames={} last_draws={} width={} height={}",
        frame.frame_index, frame.draw_count, frame.width, frame.height,
    );
}

#[cfg(test)]
mod sampler_tests {
    use super::*;
    use xenora_loader::graphics::{SamplerDesc as GuestSampler, TextureView};

    #[test]
    fn failed_draw_callback_does_not_add_to_profile() {
        use crate::frame_profile::FrameProfiler;

        let profile = Arc::new(MetalRenderProfile::default());
        let mut frame = FrameProfiler::new(Some(Arc::clone(&profile)));
        let now = Instant::now();
        frame.begin_input(now).unwrap();
        let result = profile_draw(Some(&profile), |profiled| {
            assert!(profiled);
            Err(GraphicsError::Unsupported("test"))
        });
        assert!(matches!(result, Err(GraphicsError::Unsupported("test"))));
        assert_eq!(
            frame.present(1, now).unwrap().report_line(),
            "frame-profile sequence=1 input_to_present_ns=0 present_to_present_ns=none metal_render_readback_ns=none metal_draws=0 metal_gpu_command_ns=none metal_gpu_timed_draws=0"
        );
    }

    #[test]
    fn profile_draw_preserves_pixels_and_records_only_usable_gpu_times() {
        use crate::frame_profile::FrameProfiler;

        let pixels = [1, 2, 3, 4];
        let result = profile_draw(None, |profiled| {
            assert!(!profiled);
            Ok((pixels.to_vec(), None))
        });
        assert_eq!(result.unwrap(), pixels);
        assert!(matches!(
            profile_draw(None, |profiled| {
                assert!(!profiled);
                Err(GraphicsError::Unsupported("test"))
            }),
            Err(GraphicsError::Unsupported("test"))
        ));

        let profile = Arc::new(MetalRenderProfile::default());
        let mut frame = FrameProfiler::new(Some(Arc::clone(&profile)));
        frame.begin_input(Instant::now()).unwrap();
        let result = profile_draw(Some(&profile), |profiled| {
            assert!(profiled);
            Ok((pixels.to_vec(), Some(0.000_000_125)))
        });
        assert_eq!(result.unwrap(), pixels);
        let line = frame.present(1, Instant::now()).unwrap().report_line();
        assert!(line.ends_with("metal_draws=1 metal_gpu_command_ns=125 metal_gpu_timed_draws=1"));
        frame.begin_input(Instant::now()).unwrap();
        for seconds in [f64::NAN, f64::INFINITY, f64::MAX, -1.0, 0.0] {
            let result = profile_draw(Some(&profile), |_| Ok((pixels.to_vec(), Some(seconds))));
            assert_eq!(result.unwrap(), pixels);
        }
        let line = frame.present(2, Instant::now()).unwrap().report_line();
        assert!(line.ends_with("metal_draws=5 metal_gpu_command_ns=none metal_gpu_timed_draws=0"));
    }

    #[test]
    #[ignore = "requires native Metal on Apple Silicon"]
    fn hosted_sampler_honours_address_modes_on_both_axes() {
        let gpu = NativeCompute::new().expect("native Metal device");
        let msl = compile_sampled_shader().expect("translated shader");
        let rgba = [10, 0, 0, 255, 20, 0, 0, 255, 30, 0, 0, 255, 40, 0, 0, 255];
        for vertical in [false, true] {
            for (mode, coordinate, expected) in [
                (D3D12_TEXTURE_ADDRESS_MODE_CLAMP, -0.375, 10),
                (D3D12_TEXTURE_ADDRESS_MODE_WRAP, -0.375, 30),
                (D3D12_TEXTURE_ADDRESS_MODE_MIRROR, -0.375, 20),
                (D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE, -0.375, 20),
                (D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE, -1.375, 40),
            ] {
                let mut guest_sampler = GuestSampler::point_clamp();
                if vertical {
                    guest_sampler.address_v = mode;
                } else {
                    guest_sampler.address_u = mode;
                }
                let coord = if vertical {
                    [0.5, coordinate, 0.0, 0.0]
                } else {
                    [coordinate, 0.5, 0.0, 0.0]
                };
                let draw = TexturedDraw {
                    positions: [
                        [-1.0, 1.0, 0.5, 1.0],
                        [3.0, 1.0, 0.5, 1.0],
                        [-1.0, -3.0, 0.5, 1.0],
                    ],
                    texcoords: [coord; 3],
                    viewport: (1, 1),
                    clear_color: [0, 0, 255, 255],
                    texture: TextureView {
                        format: TextureFormat::Rgba8Unorm,
                        width: if vertical { 1 } else { 4 },
                        height: if vertical { 4 } else { 1 },
                        bytes: &rgba,
                    },
                    sampler: guest_sampler,
                };
                assert_eq!(
                    render_sampled(&gpu, &msl, &draw).unwrap(),
                    [expected, 0, 0, 255],
                    "mode {mode}, vertical {vertical}"
                );
            }
        }
    }

    /// Exercise the production loader-to-Metal translated indexed adapter,
    /// including texture upload, both constant-buffer stage bindings, the
    /// index type conversion and depth-state mapping. The geometric oracle is
    /// independent: the oversized transformed triangle covers the whole 16×16
    /// target at depth 0.5 and samples the white texel everywhere.
    #[test]
    #[ignore = "requires native Metal on Apple Silicon"]
    fn production_translated_adapter_matches_reference_and_analytic_output() {
        let gpu = NativeCompute::new().expect("native Metal device");
        let positions = vec![
            [-2.0, -2.0, 0.5, 1.0],
            [6.0, -2.0, 0.5, 1.0],
            [-2.0, 6.0, 0.5, 1.0],
        ];
        let attributes = vec![[0.75, 0.75, 0.0, 1.0]; 3];
        let indices = [0_u16, 1, 2];
        let texture = [255_u8, 255, 255, 255].repeat(4);
        let mut constants = vec![0_u8; 256];
        for (index, value) in [
            0.5_f32, 0.0, 0.0, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
        ]
        .iter()
        .enumerate()
        {
            constants[index * 4..index * 4 + 4].copy_from_slice(&(*value).to_le_bytes());
        }
        let draw = TranslatedDraw {
            msl: &compile_graphics(
                Architecture::Gfx1030,
                include_bytes!("../../../fixtures/rdna2/x9-mvp-vs.bin"),
                include_bytes!("../../../fixtures/rdna2/x9-sample-ps.bin"),
            )
            .expect("translated fixture")
            .msl,
            extent: [16, 16],
            clear_color: [0, 0, 0, 255],
            positions: &positions,
            attributes: &attributes,
            indices16: Some(&indices),
            indices32: None,
            start_index: 0,
            index_count: 3,
            base_vertex: 0,
            texture: Some(TextureView {
                format: TextureFormat::Rgba8Unorm,
                width: 2,
                height: 2,
                bytes: &texture,
            }),
            constant_buffer: Some(&constants),
            depth: Some((1.0, true, true)),
        };
        let actual = render_translated(&gpu, &draw).expect("production Metal adapter");

        let reference =
            xenora_ref::graphics::render_translated(&xenora_ref::graphics::RefTranslatedScene {
                vertex_shader: include_bytes!("../../../fixtures/rdna2/x9-mvp-vs.bin"),
                pixel_shader: include_bytes!("../../../fixtures/rdna2/x9-sample-ps.bin"),
                extent: [16, 16],
                clear_color: [0, 0, 0, 255],
                positions: &positions,
                attributes: &attributes,
                indices: xenora_ref::indexed::RefIndices::U16(&indices),
                start_index: 0,
                index_count: 3,
                base_vertex: 0,
                texture: Some((&texture, 2, 2)),
                constant_buffers: &[xenora_ref::graphics::RefConstantBuffer {
                    slot: 0,
                    bytes: &constants,
                }],
                depth: Some(xenora_ref::graphics::RefTranslatedDepth {
                    clear: 1.0,
                    compare: xenora_ref::depth::CompareFunction::Less,
                    write: true,
                }),
            })
            .expect("software reference");
        let reference_color = reference.color.into_iter().flatten().collect::<Vec<_>>();
        assert_eq!(actual.color, reference_color);
        assert_eq!(actual.depth, reference.depth);
        assert_eq!(actual.color, [255, 255, 255, 255].repeat(16 * 16));
        assert_eq!(actual.depth, Some(vec![0.5; 16 * 16]));
    }

    /// BORDER (#2085): coordinate -0.375 is texel index -2, outside the
    /// four-texel texture, so it reads the border colour; 0.375 is texel 1.
    #[test]
    #[ignore = "requires native Metal on Apple Silicon"]
    fn hosted_sampler_reads_each_border_colour_outside_the_texture() {
        let gpu = NativeCompute::new().expect("native Metal device");
        let msl = compile_sampled_shader().expect("translated shader");
        let rgba = [10, 0, 0, 255, 20, 0, 0, 255, 30, 0, 0, 255, 40, 0, 0, 255];
        for vertical in [false, true] {
            for (colour, outside) in [
                ([0.0, 0.0, 0.0, 0.0], [0, 0, 0, 0]),
                ([0.0, 0.0, 0.0, 1.0], [0, 0, 0, 255]),
                ([1.0, 1.0, 1.0, 1.0], [255, 255, 255, 255]),
            ] {
                for (coordinate, expected) in [(-0.375, outside), (0.375, [20, 0, 0, 255])] {
                    let mut guest_sampler = GuestSampler::point_clamp();
                    guest_sampler.border_color = colour;
                    if vertical {
                        guest_sampler.address_v = D3D12_TEXTURE_ADDRESS_MODE_BORDER;
                    } else {
                        guest_sampler.address_u = D3D12_TEXTURE_ADDRESS_MODE_BORDER;
                    }
                    let coord = if vertical {
                        [0.5, coordinate, 0.0, 0.0]
                    } else {
                        [coordinate, 0.5, 0.0, 0.0]
                    };
                    let draw = TexturedDraw {
                        positions: [
                            [-1.0, 1.0, 0.5, 1.0],
                            [3.0, 1.0, 0.5, 1.0],
                            [-1.0, -3.0, 0.5, 1.0],
                        ],
                        texcoords: [coord; 3],
                        viewport: (1, 1),
                        clear_color: [0, 0, 255, 255],
                        texture: TextureView {
                            format: TextureFormat::Rgba8Unorm,
                            width: if vertical { 1 } else { 4 },
                            height: if vertical { 4 } else { 1 },
                            bytes: &rgba,
                        },
                        sampler: guest_sampler,
                    };
                    assert_eq!(
                        render_sampled(&gpu, &msl, &draw).unwrap(),
                        expected,
                        "{colour:?} at {coordinate}, vertical {vertical}"
                    );
                }
            }
        }
    }
}
