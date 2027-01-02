const DEPTH_FORMAT: MTLPixelFormat = MTLPixelFormat::Depth32Float;
const MAX_DEPTH_DRAWS: usize = 16;
/// Bound on the per-device depth-stencil state cache (see
/// `cached_depth_state`); the same 64-entry bound as the frame backend's
/// sampler cache.
const MAX_CACHED_DEPTH_STATES: usize = 64;

const DEPTH_SOURCE: &str = r"
#include <metal_stdlib>
using namespace metal;

vertex float4 depth_vertex(uint id [[vertex_id]],
                           const device float4 *positions [[buffer(0)]]) {
    return positions[id];
}

fragment float4 depth_flat(constant float4 &color [[buffer(0)]]) {
    return color;
}

fragment float4 depth_textured(float4 position [[position]],
                               texture2d<float> image [[texture(0)]],
                               constant float2 &extent [[buffer(0)]]) {
    constexpr sampler nearest(coord::normalized, filter::nearest, address::clamp_to_edge);
    return image.sample(nearest, position.xy / extent);
}
";

const DEPTH_READBACK: &str = r"
#include <metal_stdlib>
using namespace metal;
kernel void read_depth(depth2d<float, access::read> depth [[texture(0)]],
                       device uint *output [[buffer(1)]],
                       uint index [[thread_position_in_grid]]) {
    uint width = depth.get_width();
    output[index] = as_type<uint>(depth.read(uint2(index % width, index / width)));
}
";

/// Comparison of a fragment's depth against the stored depth; it passes when
/// `fragment <compare> stored` holds.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum DepthCompare {
    Never,
    Less,
    Equal,
    LessEqual,
    Greater,
    NotEqual,
    GreaterEqual,
    Always,
}

impl DepthCompare {
    pub(crate) fn metal(self) -> MTLCompareFunction {
        match self {
            Self::Never => MTLCompareFunction::Never,
            Self::Less => MTLCompareFunction::Less,
            Self::Equal => MTLCompareFunction::Equal,
            Self::LessEqual => MTLCompareFunction::LessEqual,
            Self::Greater => MTLCompareFunction::Greater,
            Self::NotEqual => MTLCompareFunction::NotEqual,
            Self::GreaterEqual => MTLCompareFunction::GreaterEqual,
            Self::Always => MTLCompareFunction::Always,
        }
    }
}

/// Depth test and write enable of one draw.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct DepthState {
    pub compare: DepthCompare,
    pub write: bool,
}

impl DepthState {
    /// No depth test and no depth write: the only state allowed without a
    /// depth attachment.
    pub const DISABLED: Self = Self {
        compare: DepthCompare::Always,
        write: false,
    };
}

/// Colour source of one depth-pass draw.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DepthFill {
    /// A constant RGBA8 colour.
    Flat([u8; 4]),
    /// The pass's BC1 texture, sampled with nearest filtering at the pixel centre.
    Bc1Texture,
}

/// One triangle of a depth pass: three clip-space positions, colour and depth state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DepthDraw {
    pub positions: [[f32; 4]; 3],
    pub fill: DepthFill,
    pub depth: DepthState,
}

/// An offscreen pass of up to 16 triangles drawn in order into a cleared
/// RGBA8Unorm target with viewport depth range 0..1.
///
/// With `clear_depth`, the pass has a `Depth32Float` attachment cleared to that
/// value and stored after the pass. Without it, the pass has no depth
/// attachment and every draw must use [`DepthState::DISABLED`].
#[derive(Clone, Copy, Debug)]
pub struct DepthPass<'a> {
    pub extent: [usize; 2],
    pub clear_color: [u8; 4],
    pub clear_depth: Option<f32>,
    pub draws: &'a [DepthDraw],
    /// A validated BC1 upload whose base level of layer 0 is uploaded to a
    /// native `BC1_RGBA` texture as the original blocks, without CPU decoding.
    pub texture: Option<&'a Bc1Upload<'a>>,
}

/// Colour bytes, tightly packed top-to-bottom, and the stored depth values
/// when the pass has a depth attachment.
#[derive(Clone, Debug, PartialEq)]
pub struct DepthOutput {
    pub color: Vec<u8>,
    pub depth: Option<Vec<f32>>,
}

impl NativeCompute {
    /// Draw a depth-tested offscreen pass and read back colour and depth.
    ///
    /// Each draw sets its own depth state before drawing, so depth compare,
    /// clear and write enable act exactly as the pass describes. The stored
    /// depth is read back by a compute kernel that returns each value as
    /// the texture read gives it, without numeric conversion.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid extent, too many draws, non-finite
    /// positions, a depth state without depth attachment, a non-finite clear
    /// depth or one outside 0..=1, a textured draw without texture, unavailable
    /// BC compression (operation `supportsBCTextureCompression`), or Metal
    /// setup or execution failure.
    pub fn render_depth(&self, pass: &DepthPass<'_>) -> Result<DepthOutput, MetalError> {
        let [width, height] = pass.extent;
        let pixels = width
            .checked_mul(height)
            .filter(|&count| (1..=MAX_PIXELS).contains(&count))
            .ok_or_else(|| MetalError::new("render bounds", "expected 1..=4096 pixels"))?;
        validate_depth_pass(pass)?;
        let bc1 = pass
            .texture
            .map(|upload| {
                let level = upload.subresource(0, 0).map_err(|error| {
                    MetalError::new("texture subresource", format!("{error:?}"))
                })?;
                self.validate_bc_sampled_extent(level.width, level.height, "BC1")?;
                self.new_bc1_texture(&level)
            })
            .transpose()?;

        autoreleasepool(|_| {
            let options = compile_options()?;
            let library = self.compile_library(DEPTH_SOURCE, &options)?;
            let identity = library_identity(DEPTH_SOURCE, &options);
            let library_id = match &identity {
                LibraryIdentity::Hashed(id) => Some(*id),
                LibraryIdentity::Text(_) | LibraryIdentity::Air(_) => None,
            };
            let vertex = self.function_for_library(&library, library_id, "depth_vertex")?;
            let depth_format = if pass.clear_depth.is_some() {
                DEPTH_FORMAT
            } else {
                MTLPixelFormat::Invalid
            };
            // Build only the fragment variants this pass actually draws, once
            // each, before encoding starts; the shared pipeline cache reuses
            // them across passes. A failed build is not stored, so the next
            // request retries it.
            let mut pipelines = PassMemo::default();
            for draw in pass.draws {
                let variant = FillVariant::of(draw.fill);
                pipelines.get_or_try_insert_with(variant, || {
                    self.depth_pipeline(
                        &vertex,
                        &*self.function_for_library(&library, library_id, variant.function())?,
                        ["depth_vertex", variant.function()],
                        &identity,
                        depth_format,
                    )
                })?;
            }
            // Reuse a pooled Shared colour target when one of this extent
            // is idle: the pass clears it on load and the readback below
            // runs only after completion, so a recycled texture is
            // invisible here. The Private depth attachment is not pooled.
            let color = match self.acquire_pooled_render_target(PIXEL_FORMAT, width, height) {
                Some(texture) => texture,
                None => self.new_target(
                    PIXEL_FORMAT,
                    width,
                    height,
                    MTLStorageMode::Shared,
                    MTLTextureUsage::RenderTarget,
                )?,
            };
            let pass_descriptor = MTLRenderPassDescriptor::renderPassDescriptor();
            // SAFETY: Slot zero is the only color attachment for this pass.
            let attachment = unsafe {
                pass_descriptor
                    .colorAttachments()
                    .objectAtIndexedSubscript(0)
            };
            attachment.setTexture(Some(&color));
            attachment.setLoadAction(MTLLoadAction::Clear);
            let [red, green, blue, alpha] = pass.clear_color.map(|value| f64::from(value) / 255.0);
            attachment.setClearColor(MTLClearColor {
                red,
                green,
                blue,
                alpha,
            });
            attachment.setStoreAction(MTLStoreAction::Store);
            let depth = pass
                .clear_depth
                .map(|clear| {
                    let texture = self.new_target(
                        DEPTH_FORMAT,
                        width,
                        height,
                        MTLStorageMode::Private,
                        MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead,
                    )?;
                    let depth_attachment = pass_descriptor.depthAttachment();
                    depth_attachment.setTexture(Some(&texture));
                    depth_attachment.setLoadAction(MTLLoadAction::Clear);
                    depth_attachment.setClearDepth(f64::from(clear));
                    depth_attachment.setStoreAction(MTLStoreAction::Store);
                    Ok::<_, MetalError>(texture)
                })
                .transpose()?;

            // A pass without draws still clears and stores both attachments.
            let words: Vec<u32> = pass
                .draws
                .iter()
                .flat_map(|draw| draw.positions.as_flattened())
                .map(|value| value.to_bits())
                .collect();
            let positions = (!words.is_empty())
                .then(|| self.new_buffer(&words))
                .transpose()?;
            // Everything fallible is resolved before encoding starts, so an
            // error never leaves an encoder without endEncoding.
            let states = pass
                .draws
                .iter()
                .map(|draw| {
                    depth
                        .as_ref()
                        .map(|_| self.depth_state(draw.depth))
                        .transpose()
                })
                .collect::<Result<Vec<_>, _>>()?;
            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "render command buffer creation failed")
            })?;
            let encoder = command
                .renderCommandEncoderWithDescriptor(&pass_descriptor)
                .ok_or_else(|| {
                    MetalError::new(
                        "renderCommandEncoderWithDescriptor",
                        "render encoder creation failed",
                    )
                })?;
            encoder.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: width as f64,
                height: height as f64,
                znear: 0.0,
                zfar: 1.0,
            });
            let extent = [width as f32, height as f32];
            for (index, (draw, state)) in pass.draws.iter().zip(&states).enumerate() {
                if let Some(state) = state {
                    encoder.setDepthStencilState(Some(state));
                }
                // SAFETY: The position buffer holds three float4s per draw and
                // the vertex stage reads only this draw's three. Fragment
                // constants are copied by Metal and match the declared types.
                // The texture, when bound, is a live BC1 texture of this device.
                unsafe {
                    encoder.setVertexBuffer_offset_atIndex(positions.as_deref(), index * 48, 0);
                    match draw.fill {
                        DepthFill::Flat(rgba) => {
                            encoder.setRenderPipelineState(
                                pipelines
                                    .get(&FillVariant::Flat)
                                    .expect("variant requested above"),
                            );
                            let rgba = rgba.map(|value| f32::from(value) / 255.0);
                            encoder.setFragmentBytes_length_atIndex(
                                NonNull::from(&rgba).cast(),
                                size_of_val(&rgba),
                                0,
                            );
                        }
                        DepthFill::Bc1Texture => {
                            encoder.setRenderPipelineState(
                                pipelines
                                    .get(&FillVariant::Textured)
                                    .expect("variant requested above"),
                            );
                            encoder.setFragmentTexture_atIndex(bc1.as_deref(), 0);
                            encoder.setFragmentBytes_length_atIndex(
                                NonNull::from(&extent).cast(),
                                size_of_val(&extent),
                                0,
                            );
                        }
                    }
                    encoder.drawPrimitives_vertexStart_vertexCount(
                        MTLPrimitiveType::Triangle,
                        0,
                        3,
                    );
                }
            }
            encoder.endEncoding();
            complete_command(&command)?;

            // Read into uninitialized capacity: `getBytes` writes every
            // byte of the tightly packed region, so no zero-fill pass.
            let byte_len = pixels * 4;
            let mut output = Vec::with_capacity(byte_len);
            let spare = &mut output.spare_capacity_mut()[..byte_len];
            // SAFETY: GPU writes have completed, and the spare capacity
            // fits the entire shared texture with tightly packed rows.
            unsafe {
                color.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                    NonNull::new(spare.as_mut_ptr().cast()).expect("non-null readback buffer"),
                    width * 4,
                    whole(width, height),
                    0,
                );
            }
            // SAFETY: `getBytes` initialized all byte_len bytes above.
            unsafe { output.set_len(byte_len) };
            self.release_pooled_render_target(PIXEL_FORMAT, width, height, byte_len, color);
            let depth = depth
                .map(|texture| {
                    self.run(
                        DEPTH_READBACK,
                        "read_depth",
                        ComputeInput::Texture(&texture, pixels),
                    )
                    .map(|profile| profile.output.into_iter().map(f32::from_bits).collect())
                })
                .transpose()?;
            Ok(DepthOutput {
                color: output,
                depth,
            })
        })
    }

    fn depth_pipeline(
        &self,
        vertex: &ProtocolObject<dyn MTLFunction>,
        fragment: &ProtocolObject<dyn MTLFunction>,
        entries: [&str; 2],
        library: &LibraryIdentity,
        depth_format: MTLPixelFormat,
    ) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, MetalError> {
        let descriptor = MTLRenderPipelineDescriptor::new();
        descriptor.setVertexFunction(Some(vertex));
        descriptor.setFragmentFunction(Some(fragment));
        // SAFETY: Slot zero is the only color attachment for this pipeline.
        unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }
            .setPixelFormat(PIXEL_FORMAT);
        descriptor.setDepthAttachmentPixelFormat(depth_format);
        // The shared cache keys on every descriptor input (functions, formats,
        // sample count, blend and write mask), so identical pipelines are
        // created once per process and device, also across passes.
        let key = SimplePipelineKey::from_descriptor(
            self.device.registryID(),
            library.clone(),
            entries,
            &descriptor,
            1,
        );
        let (pipeline, _reflection) = self.cached_render_pipeline(&descriptor, key)?;
        verify_render_validation(&pipeline)?;
        Ok(pipeline)
    }

    fn depth_state(
        &self,
        state: DepthState,
    ) -> Result<Retained<ProtocolObject<dyn MTLDepthStencilState>>, MetalError> {
        self.cached_depth_state(state, [0; 7])
    }

    /// Depth-stencil state for `(state, stencil)`, memoized in the bounded
    /// (64-entry) `depth_stencil_states` cache on this device context
    /// instead of creating a fresh `MTLDepthStencilState` per draw.
    /// `stencil[0] == 0` is the plain depth-only state (the
    /// [`Self::depth_state`] path); any other value must be the validated
    /// seven-word stencil state the V37.1 wrapper previously built inline.
    /// Invalid stencil words are rejected with the same errors as before
    /// and are never cached; eviction at the bound drops an arbitrary
    /// entry (callers hold their own retain, so this is
    /// correctness-neutral).
    ///
    /// The build runs outside the lock, so two concurrent requests for one
    /// key can both build; the re-check after building stores one and the
    /// loser's state is dropped. That duplicate is bounded and
    /// correctness-neutral (the states are interchangeable), so the
    /// re-check is the only coordination today.
    fn cached_depth_state(
        &self,
        state: DepthState,
        stencil: [u32; 7],
    ) -> Result<Retained<ProtocolObject<dyn MTLDepthStencilState>>, MetalError> {
        // Validate (and resolve the stencil operations) before the lock:
        // invalid words error identically on every call and never enter
        // the cache.
        let stencil_ops = if stencil[0] == 0 {
            None
        } else {
            Some(parse_stencil_state(stencil)?)
        };
        {
            let cache = self
                .depth_stencil_states
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(hit) = cache.get(&(state, stencil)) {
                return Ok(hit.clone());
            }
        }
        let built = match &stencil_ops {
            None => {
                let descriptor = MTLDepthStencilDescriptor::new();
                descriptor.setDepthCompareFunction(state.compare.metal());
                descriptor.setDepthWriteEnabled(state.write);
                self.device
                    .newDepthStencilStateWithDescriptor(&descriptor)
                    .ok_or_else(|| {
                        MetalError::new(
                            "newDepthStencilStateWithDescriptor",
                            "depth state creation failed",
                        )
                    })?
            }
            Some([front, back]) => {
                use objc2_metal::MTLStencilDescriptor;
                let face = |ops: &StencilStateOps| {
                    let face = MTLStencilDescriptor::new();
                    face.setStencilCompareFunction(ops.compare.metal());
                    face.setStencilFailureOperation(ops.failure);
                    face.setDepthFailureOperation(ops.depth_failure);
                    face.setDepthStencilPassOperation(ops.pass);
                    face.setReadMask(ops.read_mask);
                    face.setWriteMask(ops.write_mask);
                    face
                };
                let descriptor = MTLDepthStencilDescriptor::new();
                descriptor.setDepthCompareFunction(state.compare.metal());
                descriptor.setDepthWriteEnabled(state.write);
                descriptor.setFrontFaceStencil(Some(&face(front)));
                descriptor.setBackFaceStencil(Some(&face(back)));
                self.device
                    .newDepthStencilStateWithDescriptor(&descriptor)
                    .ok_or_else(|| {
                        MetalError::new("V37.1 stencil", "native state creation failed")
                    })?
            }
        };
        let mut cache = self
            .depth_stencil_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(hit) = cache.get(&(state, stencil)) {
            return Ok(hit.clone());
        }
        if cache.len() >= MAX_CACHED_DEPTH_STATES
            && let Some(victim) = cache.keys().next().cloned()
        {
            cache.remove(&victim);
        }
        cache.insert((state, stencil), built.clone());
        Ok(built)
    }

    /// Sampler for `desc`, memoized in the bounded canonical-key
    /// `cached_samplers` cache on this device context instead of creating
    /// a fresh `MTLSamplerState` per draw. Callers that currently call
    /// `MetalSampler::new` per draw (e.g. the CLI runner's sampler sites)
    /// can switch to this one method; the returned sampler is owned, so
    /// encoded commands retain it exactly as a fresh one.
    pub fn cached_sampler(
        &self,
        desc: xenora_texture::SamplerDesc,
    ) -> Result<crate::sampler::MetalSampler, MetalError> {
        self.cached_samplers.get_or_create(&self.device, desc)
    }

    fn new_target(
        &self,
        format: MTLPixelFormat,
        width: usize,
        height: usize,
        storage: MTLStorageMode,
        usage: MTLTextureUsage,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
        // SAFETY: The nonzero dimensions are bounded by MAX_PIXELS, and both
        // RGBA8Unorm and Depth32Float are renderable on every Apple GPU family.
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format, width, height, false,
            )
        };
        descriptor.setStorageMode(storage);
        descriptor.setUsage(usage);
        self.device
            .newTextureWithDescriptor(&descriptor)
            .ok_or_else(|| {
                MetalError::new(
                    "newTextureWithDescriptor",
                    "render target allocation failed",
                )
            })
    }

    fn new_bc1_texture(
        &self,
        level: &Bc1Subresource<'_>,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
        let texture = self.new_target(
            MTLPixelFormat::BC1_RGBA,
            level.width,
            level.height,
            MTLStorageMode::Shared,
            MTLTextureUsage::ShaderRead,
        )?;
        // Apple documents a zero stride for a single compressed block row.
        let bytes_per_row = if level.height <= 4 {
            0
        } else {
            level.row_pitch
        };
        // SAFETY: The region spans the whole level. The level comes only from
        // `Bc1Upload::subresource`, whose layout validation guarantees that the
        // bytes hold every block row, including partial edge blocks, at this
        // block-aligned stride.
        unsafe {
            texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                whole(level.width, level.height),
                0,
                NonNull::from(level.bytes).cast(),
                bytes_per_row,
            );
        }
        Ok(texture)
    }
}

/// Resolved stencil operations for one cached depth-stencil state; see
/// [`parse_stencil_state`]. Field values are the exact Metal enums the
/// V37.1 wrapper previously built its descriptor from inline.
struct StencilStateOps {
    compare: DepthCompare,
    failure: objc2_metal::MTLStencilOperation,
    depth_failure: objc2_metal::MTLStencilOperation,
    pass: objc2_metal::MTLStencilOperation,
    read_mask: u32,
    write_mask: u32,
}

/// Resolve both faces before cache lookup. A zero upper half inherits
/// the front value for that operation or comparison.
fn parse_stencil_state(stencil: [u32; 7]) -> Result<[StencilStateOps; 2], MetalError> {
    let mut front = stencil;
    let mut back = stencil;
    for i in 3..7 {
        front[i] &= 0xffff;
        if stencil[i] >> 16 != 0 {
            back[i] = stencil[i] >> 16;
        }
    }
    Ok([parse_stencil_face(front)?, parse_stencil_face(back)?])
}

#[cfg(test)]
#[test]
fn stencil_faces_resolve_independently() {
    use objc2_metal::MTLStencilOperation as O;
    let words = [1, 128, 128, 0x0002_0001, 0x0005_0004, 3, 0x0008_0003];
    let [front, back] = parse_stencil_state(words).unwrap();
    assert_eq!(front.compare, DepthCompare::Equal);
    assert_eq!(back.compare, DepthCompare::Always);
    assert_eq!(front.failure, O::Keep);
    assert_eq!(back.failure, O::Zero);
    assert_eq!(front.depth_failure, O::IncrementClamp);
    assert_eq!(back.depth_failure, O::DecrementClamp);
    assert_eq!(front.pass, O::Replace);
    assert_eq!(back.pass, O::Replace);
    for invalid in [0, 9, 0x0009_0001, 0x0001_0000] {
        let mut bad = words;
        bad[5] = invalid;
        assert!(parse_stencil_state(bad).is_err());
    }
}

fn parse_stencil_face(stencil: [u32; 7]) -> Result<StencilStateOps, MetalError> {
    use objc2_metal::MTLStencilOperation as O;
    let err = || MetalError::new("V37.1 stencil", "invalid stencil state");
    if stencil[0] != 1 || stencil[1] > 255 || stencil[2] > 255 {
        return Err(err());
    }
    let op = |n| {
        Ok(match n {
            1 => O::Keep,
            2 => O::Zero,
            3 => O::Replace,
            4 => O::IncrementClamp,
            5 => O::DecrementClamp,
            6 => O::Invert,
            7 => O::IncrementWrap,
            8 => O::DecrementWrap,
            _ => return Err(err()),
        })
    };
    let compare = match stencil[6] {
        1 => DepthCompare::Never,
        2 => DepthCompare::Less,
        3 => DepthCompare::Equal,
        4 => DepthCompare::LessEqual,
        5 => DepthCompare::Greater,
        6 => DepthCompare::NotEqual,
        7 => DepthCompare::GreaterEqual,
        8 => DepthCompare::Always,
        _ => return Err(err()),
    };
    Ok(StencilStateOps {
        compare,
        failure: op(stencil[3])?,
        depth_failure: op(stencil[4])?,
        pass: op(stencil[5])?,
        read_mask: stencil[1],
        write_mask: stencil[2],
    })
}
