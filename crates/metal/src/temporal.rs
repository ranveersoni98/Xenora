// SPDX-License-Identifier: GPL-3.0-or-later
//! Native MetalFX stages for explicitly supplied motion and depth.
use crate::metalfx::pacing::{compatible_planes, supported_scale, valid_motion};
use crate::presentation::{
    TemporalFrameInputs, TemporalScalerConfig, TemporalScalerPrepared, TemporalScalerStage,
};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_metal::*;
use objc2_metal_fx::*;

type Texture = ProtocolObject<dyn MTLTexture>;
type Device = ProtocolObject<dyn MTLDevice>;
type Command = ProtocolObject<dyn MTLCommandBuffer>;

/// Submissions MetalFX needs before its frame-interpolator output is a real
/// in-between frame. On an Apple M5 with macOS 27.3 the first two encodes
/// reproduced the current frame and only the third placed a moving edge
/// exactly halfway between the real frames. The count belongs to MetalFX,
/// so callers must treat it as warm-up output to skip, not as a promised
/// delay, and history resets restart it.
pub const WARMUP_SUBMISSIONS: u32 = 2;

pub(crate) fn output(
    device: &Device,
    extent: (usize, usize),
    usage: MTLTextureUsage,
) -> Option<Retained<Texture>> {
    // SAFETY: the presenter validates bounded, nonempty target dimensions.
    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::RGBA8Unorm,
            extent.0,
            extent.1,
            false,
        )
    };
    desc.setStorageMode(MTLStorageMode::Private);
    desc.setUsage(usage | MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite);
    device.newTextureWithDescriptor(&desc)
}

/// The validated content rectangle the temporal scaler should process when
/// its color texture is `texture_extent`, or `None` when that texture cannot
/// be the scaler's input.
///
/// Apple documents setting `inputContentWidth`/`inputContentHeight` on every
/// encode as a required step (`MTLFXTemporalScaler.h`, "Upscale a rendering by
/// following these steps for every render pass", step 2;
/// <https://developer.apple.com/documentation/metalfx/mtlfxtemporalscaler>),
/// and the header requires the width to be at most `inputWidth`
/// (<https://developer.apple.com/documentation/metalfx/mtlfxtemporalscalerbase/inputcontentwidth>).
/// The presenter always supplies the whole color texture, so the content
/// rectangle is that texture's extent; a texture whose extent differs from the
/// descriptor input extent is refused instead of encoding a stale region.
#[must_use]
fn temporal_input_content(
    config: &TemporalScalerConfig,
    texture_extent: (usize, usize),
) -> Option<(usize, usize)> {
    if texture_extent.0 == 0 || texture_extent.1 == 0 || texture_extent != config.input {
        return None;
    }
    Some(texture_extent)
}

/// Validates whether a render extent `input` can be projected onto `output`
/// for frame generation, allowing either a ±3% aspect match or a `<= 16 px`
/// rounded-height tolerance (so small 16:10 targets like `720x464` -> `1280x800`
/// are accepted instead of silently disabling interpolation).
#[must_use]
pub fn fg_project_size_supported(input: (usize, usize), output: (usize, usize)) -> bool {
    let (w, h) = input;
    let (out_w, out_h) = output;
    if !(1280..=3840).contains(&out_w) || !(720..=2160).contains(&out_h) {
        return false;
    }
    if w == 0 || h == 0 || w > out_w || h > out_h {
        return false;
    }
    if w * 100 < out_w * 43 || h * 100 < out_h * 43 {
        return false;
    }
    if w * h > (1 << 22) {
        return false;
    }
    compatible_planes(input, output)
}

struct History {
    config: TemporalScalerConfig,
    scaler: Retained<ProtocolObject<dyn MTLFXTemporalScaler>>,
    texture: Retained<Texture>,
    first: bool,
    depth_reversed: Option<bool>,
}

#[derive(Default)]
pub(crate) struct Temporal(Option<History>);

// SAFETY: the presenter owns the stage exclusively and only accesses it
// through &mut self. MetalFX work is ordered on its single Metal queue.
unsafe impl Send for Temporal {}

impl TemporalScalerStage for Temporal {
    fn ensure(
        &mut self,
        device: &Device,
        config: TemporalScalerConfig,
    ) -> Option<TemporalScalerPrepared> {
        if !crate::metalfx::temporal_scaler_os_supported()
            || !matches!(
                config.color_format,
                MTLPixelFormat::RGBA8Unorm
                    | MTLPixelFormat::BGRA8Unorm
                    | MTLPixelFormat::RGBA16Float
            )
            || !matches!(
                config.depth_format,
                MTLPixelFormat::Depth32Float | MTLPixelFormat::R32Float
            )
            || config.motion_format != MTLPixelFormat::RG16Float
            || config.output_format != MTLPixelFormat::RGBA8Unorm
            || !compatible_planes(config.input, config.output)
        {
            self.reset_history();
            return None;
        }
        // SAFETY: OS availability checked above, texture formats constrained,
        // and the presenter validates geometry before requesting a stage.
        unsafe {
            if self
                .0
                .as_ref()
                .is_none_or(|h| h.config != config || !std::ptr::eq(&*h.texture.device(), device))
            {
                self.0 = None;
                if !MTLFXTemporalScalerDescriptor::supportsDevice(device) {
                    return None;
                }
                // macOS 13 exposes creation but lacks the scale range queries.
                if objc2::available!(macos = 14.0)
                    && !supported_scale(
                        config.input,
                        config.output,
                        MTLFXTemporalScalerDescriptor::supportedInputContentMinScaleForDevice(
                            device,
                        ),
                        MTLFXTemporalScalerDescriptor::supportedInputContentMaxScaleForDevice(
                            device,
                        ),
                    )
                {
                    return None;
                }
                let d = MTLFXTemporalScalerDescriptor::new();
                d.setInputWidth(config.input.0);
                d.setInputHeight(config.input.1);
                d.setOutputWidth(config.output.0);
                d.setOutputHeight(config.output.1);
                d.setColorTextureFormat(config.color_format);
                d.setMotionTextureFormat(config.motion_format);
                d.setDepthTextureFormat(config.depth_format);
                d.setOutputTextureFormat(config.output_format);
                d.setAutoExposureEnabled(true);
                let scaler = d.newTemporalScalerWithDevice(device)?;
                let texture = output(device, config.output, scaler.outputTextureUsage())?;
                self.0 = Some(History {
                    scaler,
                    texture,
                    config,
                    first: true,
                    depth_reversed: None,
                });
            }
            let h = self.0.as_ref()?;
            Some(TemporalScalerPrepared {
                required_color_usage: h.scaler.colorTextureUsage(),
                required_depth_usage: h.scaler.depthTextureUsage(),
                required_motion_usage: h.scaler.motionTextureUsage(),
                output_texture: h.texture.clone(),
            })
        }
    }

    fn encode(&mut self, command: &Command, color: &Texture, inputs: &TemporalFrameInputs) -> bool {
        let Some(h) = &mut self.0 else { return false };
        let reset = h.first || inputs.reset || h.depth_reversed != Some(inputs.depth_reversed);
        // A rejected input or abandoned command breaks history continuity.
        h.first = true;
        let (Some(depth), Some(motion)) = (&inputs.depth, &inputs.motion) else {
            return false;
        };
        let scale = inputs.motion_vector_scale;
        if !valid_motion(inputs.jitter, scale)
            || inputs.exposure.is_some_and(|v| !v.is_finite() || v <= 0.0)
        {
            return false;
        }
        // Apple requires the content region every pass; the whole color
        // texture is the input here (see `temporal_input_content`).
        let Some((content_width, content_height)) =
            temporal_input_content(&h.config, (color.width(), color.height()))
        else {
            return false;
        };
        let s = &h.scaler;
        // SAFETY: the presenter checked device, size, format and required usages.
        // All input textures are retained through command completion.
        unsafe {
            s.setColorTexture(Some(color));
            s.setInputContentWidth(content_width);
            s.setInputContentHeight(content_height);
            s.setDepthTexture(Some(&depth.0));
            s.setMotionTexture(Some(&motion.0));
            s.setOutputTexture(Some(&h.texture));
            s.setJitterOffsetX(inputs.jitter[0]);
            s.setJitterOffsetY(inputs.jitter[1]);
            s.setMotionVectorScaleX(scale[0]);
            s.setMotionVectorScaleY(scale[1]);
            s.setPreExposure(inputs.exposure.unwrap_or(1.0));
            s.setDepthReversed(inputs.depth_reversed);
            s.setReset(reset);
            s.encodeToCommandBuffer(command);
        }
        h.depth_reversed = Some(inputs.depth_reversed);
        true
    }
    fn submitted(&mut self) {
        if let Some(h) = &mut self.0 {
            h.first = false;
        }
    }
    fn reset_history(&mut self) {
        if let Some(h) = &mut self.0 {
            h.first = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::UpscaleFilter;
    use crate::{
        NativeCompute,
        metalfx::MetalFxMode,
        presentation::{MetalPresenter, TextureFrameSource},
    };
    fn plane(gpu: &NativeCompute, format: MTLPixelFormat, pixel: [u8; 4]) -> Retained<Texture> {
        let desc = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format, 320, 180, false,
            )
        };
        desc.setStorageMode(MTLStorageMode::Shared);
        desc.setUsage(
            MTLTextureUsage::ShaderRead
                | MTLTextureUsage::ShaderWrite
                | MTLTextureUsage::RenderTarget,
        );
        let t = gpu.device().newTextureWithDescriptor(&desc).unwrap();
        let data = pixel.repeat(320 * 180);
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width: 320,
                height: 180,
                depth: 1,
            },
        };
        // SAFETY: all fixture formats have four bytes per texel.
        unsafe {
            t.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                region,
                0,
                std::ptr::NonNull::new(data.as_ptr().cast_mut().cast()).unwrap(),
                1280,
            );
        }
        t
    }
    #[test]
    #[cfg(feature = "gpu-tests")]
    fn thirds_readback_and_depth_discontinuity() {
        use crate::metalfx::{
            pacing::{Next, PresentQueue},
            thirds::Thirds,
        };
        use crate::presentation::TextureFrame;
        use std::time::{Duration, Instant};
        let gpu = NativeCompute::new().unwrap();
        let mut presenter = gpu.new_headless_presenter(320, 180).unwrap();
        let stage = Thirds::new(&gpu).unwrap();
        let packet = |red: u8, z: f32| TextureFrame {
            color: TextureFrameSource(plane(&gpu, MTLPixelFormat::RGBA8Unorm, [red, 0, 0, 255])),
            temporal: Some(TemporalFrameInputs {
                depth: Some(TextureFrameSource(plane(
                    &gpu,
                    MTLPixelFormat::R32Float,
                    z.to_le_bytes(),
                ))),
                motion: Some(TextureFrameSource(plane(
                    &gpu,
                    MTLPixelFormat::RG16Float,
                    [0; 4],
                ))),
                motion_vector_scale: [1., 1.],
                ..Default::default()
            }),
        };
        let current = packet(240, 0.25);
        for (previous_z, expected) in [(0.25, [80, 160, 240]), (0.9, [240; 3])] {
            let mut q = PresentQueue::default();
            stage
                .enqueue(
                    &mut q,
                    Instant::now(),
                    Duration::from_millis(30),
                    &packet(0, previous_z),
                    &current,
                )
                .unwrap();
            let Next::WaitUntil(start) = q.poll(Duration::ZERO) else {
                panic!("missing initial deadline")
            };
            for (i, red) in expected.into_iter().enumerate() {
                let Next::Present(t) = q.poll(start + Duration::from_millis(10 * i as u64)) else {
                    panic!("missing picture")
                };
                let mut frame = presenter.acquire_frame().unwrap();
                frame
                    .encode_present_texture(&t.0, UpscaleFilter::Bilinear, None)
                    .unwrap();
                let result = frame.finish_and_wait().unwrap();
                // SAFETY: the completed headless target has a shared RGBA8 backing.
                let pixels =
                    unsafe { MetalPresenter::read_texture_rgba8(&result.texture, 320, 180) }
                        .unwrap();
                assert!(pixels.chunks_exact(4).all(|p| p == [red, 0, 0, 255]));
            }
        }
    }

    #[test]
    fn temporal_input_content_is_the_whole_color_texture() {
        let config = TemporalScalerConfig::new(
            (1280, 720),
            (1920, 1080),
            MTLPixelFormat::RGBA8Unorm,
            MTLPixelFormat::Depth32Float,
            MTLPixelFormat::RG16Float,
        );
        // The presenter's color texture is the descriptor input: the
        // content region Apple asks for every encode is the whole texture.
        assert_eq!(
            temporal_input_content(&config, (1280, 720)),
            Some((1280, 720))
        );
        // A texture that is not the descriptor input (stale-size scaler)
        // never validates, so `encode` falls back instead of scaling a
        // region the scaler was not created for.
        assert_eq!(temporal_input_content(&config, (1920, 1080)), None);
        assert_eq!(temporal_input_content(&config, (640, 360)), None);
        assert_eq!(temporal_input_content(&config, (0, 0)), None);
    }
    #[test]
    #[ignore = "requires a MetalFX interpolation-capable device"]
    fn interpolated_plane_readback() {
        let gpu = NativeCompute::new().unwrap();
        let mut presenter = gpu.new_headless_presenter(320, 180).unwrap();
        // A full-screen plane with a bright vertical stripe moving eight
        // pixels right per frame. Current-to-previous motion is (-8, 0).
        let pattern = |x: usize| {
            let tex = plane(&gpu, MTLPixelFormat::RGBA8Unorm, [0, 0, 0, 255]);
            let mut row = [16u8, 16, 16, 255].repeat(320);
            for p in row.chunks_exact_mut(4).skip(x).take(80) {
                p[..3].fill(230);
            }
            let data = row.repeat(180);
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width: 320,
                    height: 180,
                    depth: 1,
                },
            };
            // SAFETY: the packed buffer has exactly 180 complete RGBA rows.
            unsafe {
                tex.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                    region,
                    0,
                    std::ptr::NonNull::new(data.as_ptr().cast_mut().cast()).unwrap(),
                    1280,
                );
            }
            tex
        };
        let inputs = TemporalFrameInputs {
            depth: Some(TextureFrameSource(plane(
                &gpu,
                MTLPixelFormat::R32Float,
                0.5f32.to_le_bytes(),
            ))),
            motion: Some(TextureFrameSource(plane(
                &gpu,
                MTLPixelFormat::RG16Float,
                [0, 0xc8, 0, 0],
            ))),
            motion_vector_scale: [1., 1.],
            ..Default::default()
        };
        let camera = Camera {
            near: 0.1,
            far: 100.,
            vertical_fov: 65.,
            delta_seconds: 1. / 30.,
        };
        let mut previous = pattern(64);
        let mut edges = vec![];
        for x in (72..200).step_by(8) {
            let current = pattern(x);
            let mut frame = presenter.acquire_frame().unwrap();
            frame
                .encode_intermediate_frame(&previous, &current, &inputs, camera)
                .unwrap();
            let warmup = frame.intermediate_is_warmup();
            let result = frame.finish_and_wait().unwrap();
            let pixels =
                unsafe { MetalPresenter::read_texture_rgba8(&result.texture, 320, 180) }.unwrap();
            let row = &pixels[90 * 1280..91 * 1280];
            let edge = row.chunks_exact(4).position(|p| p[0] > 128).unwrap();
            eprintln!(
                "previous={} current={x} intermediate={edge} warmup={warmup}",
                x - 8
            );
            edges.push((x, edge, warmup));
            previous = current;
        }
        // Warm-up submissions repeat the current frame (the edge stays at
        // `x`); once history is primed every intermediate edge is exactly
        // halfway between the real frames. Warm-up must come first and
        // never reappear, and the run must reach steady state.
        let mut steady = 0;
        for &(x, edge, warmup) in &edges {
            if warmup {
                assert_eq!(steady, 0, "warm-up reported after interpolation started");
                assert_eq!(edge, x, "warm-up output must repeat the current frame");
            } else {
                steady += 1;
                assert_eq!(edge, x - 4, "steady-state output must be the midpoint");
            }
        }
        assert!(
            steady > 0,
            "the run never reached steady-state interpolation"
        );
        assert_eq!(
            edges.iter().filter(|edge| edge.2).count() as u32,
            WARMUP_SUBMISSIONS,
            "the observed warm-up submissions changed"
        );
    }
    #[test]
    #[ignore = "requires a Metal device"]
    fn packet_with_depth_alone_never_encodes_temporal() {
        let gpu = NativeCompute::new().unwrap();
        let mut presenter = gpu.new_headless_presenter(640, 360).unwrap();
        presenter.set_metalfx_mode(MetalFxMode::Temporal);
        let packet = crate::presentation::TextureFrame {
            color: TextureFrameSource(plane(&gpu, MTLPixelFormat::RGBA8Unorm, [10, 20, 30, 255])),
            temporal: Some(TemporalFrameInputs {
                depth: Some(TextureFrameSource(plane(
                    &gpu,
                    MTLPixelFormat::R32Float,
                    0.5f32.to_le_bytes(),
                ))),
                motion_vector_scale: [1., 1.],
                ..Default::default()
            }),
        };
        let mut frame = presenter.acquire_frame().unwrap();
        frame
            .encode_texture_frame(&packet, UpscaleFilter::Bilinear, None)
            .unwrap();
        frame.finish_and_wait().unwrap();
        assert_eq!(presenter.stats().temporal_encoded_frames, 0);
    }

    #[test]
    #[ignore = "requires a MetalFX temporal-capable device"]
    fn temporal_plane_readback() {
        let gpu = NativeCompute::new().unwrap();
        let mut presenter = gpu.new_headless_presenter(640, 360).unwrap();
        presenter.set_metalfx_mode(MetalFxMode::Temporal);
        let color = plane(&gpu, MTLPixelFormat::RGBA8Unorm, [210, 55, 25, 255]);
        let mut inputs = TemporalFrameInputs {
            depth: Some(TextureFrameSource(plane(
                &gpu,
                MTLPixelFormat::R32Float,
                0.5f32.to_le_bytes(),
            ))),
            motion: Some(TextureFrameSource(plane(
                &gpu,
                MTLPixelFormat::RG16Float,
                [0, 0xbc, 0, 0],
            ))),
            motion_vector_scale: [1., 1.],
            jitter: [0.25, -0.25],
            ..Default::default()
        };
        for frame in 1..=3 {
            inputs.reset = frame == 3;
            inputs.jitter[0] *= -1.;
            let mut f = presenter.acquire_frame().unwrap();
            let mut packet =
                crate::presentation::TextureFrame::from(TextureFrameSource(color.clone()));
            assert!(packet.temporal.is_none());
            packet.temporal = Some(inputs.clone());
            f.encode_texture_frame(&packet, UpscaleFilter::Bilinear, None)
                .unwrap();
            let result = f.finish_and_wait().unwrap();
            assert_eq!(presenter.stats().temporal_encoded_frames, frame);
            let pixels =
                unsafe { MetalPresenter::read_texture_rgba8(&result.texture, 640, 360) }.unwrap();
            let center = (180 * 640 + 320) * 4;
            let c = &pixels[center..center + 4];
            assert!(c[0] > c[1] && c[1] > c[2] && c[0] > 150, "{c:?}");
        }
    }
}

/// Camera information for two consecutive real frames. The field of view
/// is vertical, in degrees. The delta is the real-frame interval in seconds.
#[derive(Clone, Copy)]
pub struct Camera {
    pub near: f32,
    pub far: f32,
    pub vertical_fov: f32,
    pub delta_seconds: f32,
}

/// Owned exclusively by one presenter, with one ordered command queue.
///
/// MetalFX primes its history over the first [`WARMUP_SUBMISSIONS`]
/// submitted frames, repeating the current frame until it has enough
/// history for an in-between; [`Self::is_warming_up`] reports that window.
pub(crate) struct Interpolator {
    config: TemporalScalerConfig,
    effect: Retained<ProtocolObject<dyn MTLFXFrameInterpolator>>,
    texture: Retained<Texture>,
    /// No valid history yet: the next encode must reset MetalFX's history.
    first: bool,
    /// Submitted frames since the last history reset.
    warmup: u32,
    depth_reversed: bool,
}

impl Interpolator {
    /// A submitted interpolation is now part of the ordered history.
    pub(crate) fn submitted(&mut self) {
        self.first = false;
        self.warmup = self.warmup.saturating_add(1);
    }

    /// Whether the last encoded frame was warm-up output that repeats the
    /// current frame instead of an in-between. Callers can skip presenting
    /// it; it still had to be submitted to build MetalFX history.
    pub(crate) fn is_warming_up(&self) -> bool {
        self.warmup < WARMUP_SUBMISSIONS
    }
    pub(crate) fn encode(
        slot: &mut Option<Self>,
        command: &Command,
        previous: &Texture,
        current: &Texture,
        inputs: &TemporalFrameInputs,
        camera: Camera,
    ) -> Result<Retained<Texture>, &'static str> {
        // A rejected pair breaks continuity even if the next pair reuses
        // the same configuration. Only restore the slot on successful encode.
        let mut cached = slot.take();
        if !objc2::available!(macos = 26.0) {
            return Err("frame interpolation requires macOS 26");
        }
        let device = command.device();
        let depth = &*inputs.depth.as_ref().ok_or("missing depth")?.0;
        let motion = &*inputs.motion.as_ref().ok_or("missing motion")?.0;
        let extent = (current.width(), current.height());
        let render = (depth.width(), depth.height());
        if !compatible_planes(render, extent)
            || (motion.width(), motion.height()) != render
            || (previous.width(), previous.height()) != extent
            || std::ptr::eq(previous, current)
            || previous.pixelFormat() != current.pixelFormat()
            || !matches!(
                current.pixelFormat(),
                MTLPixelFormat::RGBA8Unorm | MTLPixelFormat::BGRA8Unorm
            )
            || !matches!(
                depth.pixelFormat(),
                MTLPixelFormat::R32Float | MTLPixelFormat::Depth32Float
            )
            || motion.pixelFormat() != MTLPixelFormat::RG16Float
            || [current, previous, depth, motion].iter().any(|t| {
                !std::ptr::eq(&*t.device(), &*device)
                    || t.textureType() != MTLTextureType::Type2D
                    || t.sampleCount() != 1
                    || t.storageMode() == MTLStorageMode::Memoryless
                    || t.isFramebufferOnly()
            })
        {
            return Err("incompatible interpolation textures");
        }
        if ![
            camera.near,
            camera.far,
            camera.vertical_fov,
            camera.delta_seconds,
        ]
        .iter()
        .all(|x| x.is_finite() && *x > 0.)
            || camera.near >= camera.far
            || camera.vertical_fov >= 180.
            || !valid_motion(inputs.jitter, inputs.motion_vector_scale)
        {
            return Err("invalid camera or motion inputs");
        }
        let config = TemporalScalerConfig::new(
            render,
            extent,
            current.pixelFormat(),
            depth.pixelFormat(),
            motion.pixelFormat(),
        );
        // SAFETY: availability, same-device geometry and finite camera values
        // were checked above. This method runs before opening the quad encoder.
        unsafe {
            if cached
                .as_ref()
                .is_none_or(|s| s.config != config || !std::ptr::eq(&*s.texture.device(), &*device))
            {
                if !MTLFXFrameInterpolatorDescriptor::supportsDevice(&device) {
                    return Err("device does not support interpolation");
                }
                let d = MTLFXFrameInterpolatorDescriptor::new();
                d.setInputWidth(render.0);
                d.setInputHeight(render.1);
                d.setOutputWidth(extent.0);
                d.setOutputHeight(extent.1);
                d.setColorTextureFormat(config.color_format);
                d.setDepthTextureFormat(config.depth_format);
                d.setMotionTextureFormat(config.motion_format);
                d.setOutputTextureFormat(config.output_format);
                let effect = d
                    .newFrameInterpolatorWithDevice(&device)
                    .ok_or("interpolator creation failed")?;
                let texture = output(&device, extent, effect.outputTextureUsage())
                    .ok_or("intermediate allocation failed")?;
                cached = Some(Self {
                    config,
                    effect,
                    texture,
                    first: true,
                    warmup: 0,
                    depth_reversed: inputs.depth_reversed,
                });
            }
            let state = cached.as_mut().unwrap();
            let fx = &state.effect;
            if !current.usage().contains(fx.colorTextureUsage())
                || !previous.usage().contains(fx.colorTextureUsage())
                || !depth.usage().contains(fx.depthTextureUsage())
                || !motion.usage().contains(fx.motionTextureUsage())
            {
                return Err("missing interpolation texture usage");
            }
            fx.setColorTexture(Some(current));
            fx.setPrevColorTexture(Some(previous));
            fx.setDepthTexture(Some(depth));
            fx.setMotionTexture(Some(motion));
            fx.setOutputTexture(Some(&state.texture));
            fx.setMotionVectorScaleX(inputs.motion_vector_scale[0]);
            fx.setMotionVectorScaleY(inputs.motion_vector_scale[1]);
            fx.setJitterOffsetX(inputs.jitter[0]);
            fx.setJitterOffsetY(inputs.jitter[1]);
            fx.setDepthReversed(inputs.depth_reversed);
            fx.setNearPlane(camera.near);
            fx.setFarPlane(camera.far);
            fx.setFieldOfView(camera.vertical_fov);
            fx.setDeltaTime(camera.delta_seconds);
            fx.setAspectRatio(extent.0 as f32 / extent.1 as f32);
            let reset =
                state.first || inputs.reset || state.depth_reversed != inputs.depth_reversed;
            state.depth_reversed = inputs.depth_reversed;
            fx.setShouldResetHistory(reset);
            if reset {
                // A discontinuity restarts MetalFX's history and with it the
                // warm-up window in which the output repeats the current frame.
                state.warmup = 0;
            }
            fx.encodeToCommandBuffer(command);
            // A dropped command buffer must not become the next frame's
            // history; `submitted` clears this after a real commit.
            state.first = true;
            let result = state.texture.clone();
            *slot = cached;
            Ok(result)
        }
    }
}
