impl NativeCompute {
    /// Read an original synthetic BC1 subresource with a native Metal texture.
    ///
    /// The fixed compute kernel returns row-major RGBA8 texels. Each returned
    /// word stores red in the least significant byte and alpha in the highest.
    ///
    /// # Errors
    ///
    /// Returns an error if the subresource is invalid, exceeds the 4096-texel
    /// limit, BC texture compression is unavailable, or Metal execution fails.
    pub fn read_tiled_bc1(
        &self,
        tiled: &TiledBc1<'_>,
        layer: usize,
        mip: u32,
    ) -> Result<Vec<u32>, MetalError> {
        let (width, height) = tiled
            .mip_extent(mip)
            .map_err(|error| MetalError::new("texture subresource", format!("{error:?}")))?;
        let pixels = self.validate_bc_extent(width, height, "BC1")?;
        let blocks = tiled
            .linearize(layer, mip)
            .map_err(|error| MetalError::new("texture subresource", format!("{error:?}")))?;
        self.read_bc_blocks(
            MTLPixelFormat::BC1_RGBA,
            &blocks,
            width.div_ceil(4) * 8,
            width,
            height,
            pixels,
        )
    }

    /// Sample a native Metal RGBA8 texture using a native Metal sampler on Apple Silicon GPU.
    ///
    /// Accepts normalized float UV coordinates.
    /// Executes an authored compute fixture sampling the texture at `[[texture(0)]]` using
    /// the sampler at `[[sampler(0)]]`, reading coordinates from `[[buffer(0)]]`, and writing
    /// row-major RGBA8 texels to `[[buffer(1)]]`.
    ///
    /// # Errors
    ///
    /// Returns an error if the number of sample points exceeds maximum allowable limits,
    /// or if Metal compilation, dispatch or completion fails.
    pub fn sample_rgba8(
        &self,
        texture: &crate::texture_pipeline::MetalRgba8Texture,
        sampler: &crate::sampler::MetalSampler,
        uv_coords: &[[f32; 2]],
    ) -> Result<Vec<u32>, MetalError> {
        const SAMPLER_KERNEL: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void sample_rgba8(texture2d<float, access::sample> tex [[texture(0)]],
                         sampler s [[sampler(0)]],
                         device const float2 *coords [[buffer(0)]],
                         device uint *output [[buffer(1)]],
                         uint id [[thread_position_in_grid]]) {
    float4 color = tex.sample(s, coords[id], level(0.0f));
    uint4 channels = uint4(round(color * 255.0f));
    output[id] = channels.r | (channels.g << 8u) | (channels.b << 16u) | (channels.a << 24u);
}
"#;
        if uv_coords.is_empty() || uv_coords.len() > MAX_GRID_WORDS {
            return Err(MetalError::new(
                "sample bounds",
                format!(
                    "expected 1..={MAX_GRID_WORDS} sample points, got {}",
                    uv_coords.len()
                ),
            ));
        }

        let words: Vec<u32> = uv_coords
            .iter()
            .flat_map(|[u, v]| [u.to_bits(), v.to_bits()])
            .collect();

        validate_source(SAMPLER_KERNEL, &["sample_rgba8"])?;
        autoreleasepool(|_| {
            self.run(
                SAMPLER_KERNEL,
                "sample_rgba8",
                ComputeInput::SampledTexture {
                    texture: texture.raw(),
                    sampler: sampler.raw(),
                    coords: &words,
                },
            )
            .map(|profile| profile.output)
        })
    }

    /// Read a selected subresource from a validated pitched BC1 upload.
    ///
    /// Output matches [`Self::read_tiled_bc1`]. Metal receives the upload's
    /// block-row stride and reads only the selected level's logical blocks.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid layer or mip, out-of-policy size,
    /// unavailable BC compression, or Metal setup or execution failure.
    pub fn read_bc1_upload(
        &self,
        upload: &Bc1Upload<'_>,
        layer: usize,
        mip: u32,
    ) -> Result<Vec<u32>, MetalError> {
        let level = upload
            .subresource(layer, mip)
            .map_err(|error| MetalError::new("texture subresource", format!("{error:?}")))?;
        let pixels = self.validate_bc_extent(level.width, level.height, "BC1")?;
        self.read_bc_blocks(
            MTLPixelFormat::BC1_RGBA,
            level.bytes,
            level.row_pitch,
            level.width,
            level.height,
            pixels,
        )
    }

    /// Read a selected subresource from a validated pitched BC2 or BC3 upload.
    ///
    /// The original 16-byte blocks go to a native `BC2_RGBA` or `BC3_RGBA`
    /// texture, and the output has the layout of [`Self::read_bc1_upload`].
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid layer or mip, out-of-policy size,
    /// unavailable BC compression, or Metal setup or execution failure.
    pub fn read_bc_alpha_upload(
        &self,
        upload: &BcAlphaUpload<'_>,
        layer: usize,
        mip: u32,
    ) -> Result<Vec<u32>, MetalError> {
        let level = upload
            .subresource(layer, mip)
            .map_err(|error| MetalError::new("texture subresource", format!("{error:?}")))?;
        let (format, name) = match upload.format() {
            BcAlphaFormat::Bc2 => (MTLPixelFormat::BC2_RGBA, "BC2"),
            BcAlphaFormat::Bc3 => (MTLPixelFormat::BC3_RGBA, "BC3"),
        };
        let pixels = self.validate_bc_extent(level.width, level.height, name)?;
        self.read_bc_blocks(
            format,
            level.bytes,
            level.row_pitch,
            level.width,
            level.height,
            pixels,
        )
    }

    /// Read a selected subresource from a validated pitched BC4 or BC5 upload.
    ///
    /// The original blocks go to a native `BC4_R*` or `BC5_RG*` texture.
    /// Unsigned output has the layout of [`Self::read_bc1_upload`]. Signed
    /// output stores each channel, times 127 and rounded, as a two's-complement
    /// byte in the same order. Metal fills missing green and blue with 0 and
    /// alpha with 1.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid layer or mip, out-of-policy size,
    /// unavailable BC compression (operation `supportsBCTextureCompression`),
    /// or Metal setup or execution failure.
    pub fn read_bc_channel_upload(
        &self,
        upload: &BcChannelUpload<'_>,
        layer: usize,
        mip: u32,
    ) -> Result<Vec<u32>, MetalError> {
        let level = upload
            .subresource(layer, mip)
            .map_err(|error| MetalError::new("texture subresource", format!("{error:?}")))?;
        let (format, name) = match upload.format() {
            BcChannelFormat::Bc4Unorm => (MTLPixelFormat::BC4_RUnorm, "BC4 UNORM"),
            BcChannelFormat::Bc4Snorm => (MTLPixelFormat::BC4_RSnorm, "BC4 SNORM"),
            BcChannelFormat::Bc5Unorm => (MTLPixelFormat::BC5_RGUnorm, "BC5 UNORM"),
            BcChannelFormat::Bc5Snorm => (MTLPixelFormat::BC5_RGSnorm, "BC5 SNORM"),
        };
        let pixels = self.validate_bc_extent(level.width, level.height, name)?;
        self.read_bc_blocks(
            format,
            level.bytes,
            level.row_pitch,
            level.width,
            level.height,
            pixels,
        )
    }

    /// Read a selected subresource from a validated pitched BC6H or BC7 upload.
    ///
    /// The original 16-byte blocks go to a native `BC7_RGBAUnorm`,
    /// `BC6H_RGBUfloat` or `BC6H_RGBFloat` texture. BC7 output has the layout
    /// of [`Self::read_bc1_upload`], one word per texel. BC6H output has four
    /// words per texel, row-major: the red, green, blue and alpha channels as
    /// the GPU reads them, each as a binary32 bit pattern. Metal fills BC6H
    /// alpha with 1.0. A BC6H level therefore holds at most 1024 texels.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid layer or mip, out-of-policy size,
    /// unavailable BC compression (operation `supportsBCTextureCompression`),
    /// or Metal setup or execution failure.
    pub fn read_bptc_upload(
        &self,
        upload: &BptcUpload<'_>,
        layer: usize,
        mip: u32,
    ) -> Result<Vec<u32>, MetalError> {
        let level = upload
            .subresource(layer, mip)
            .map_err(|error| MetalError::new("texture subresource", format!("{error:?}")))?;
        let (format, words_per_texel, name) = match upload.format() {
            BptcFormat::Bc6hUfloat => (
                MTLPixelFormat::BC6H_RGBUfloat,
                BC_FLOAT_WORDS,
                "BC6H UFLOAT",
            ),
            BptcFormat::Bc6hSfloat => {
                (MTLPixelFormat::BC6H_RGBFloat, BC_FLOAT_WORDS, "BC6H SFLOAT")
            }
            BptcFormat::Bc7Unorm => (MTLPixelFormat::BC7_RGBAUnorm, 1, "BC7 UNORM"),
        };
        let words = self.validate_bc_words(level.width, level.height, words_per_texel, name)?;
        self.read_bc_blocks(
            format,
            level.bytes,
            level.row_pitch,
            level.width,
            level.height,
            words,
        )
    }

    /// [`Self::validate_bc_words`] for formats read back as one word per texel.
    ///
    /// This is the compute-readback limit: the readback kernel writes one
    /// word per texel through the compute-word runner, so the texel count
    /// is capped by [`MAX_GRID_WORDS`]. Sampled-render binds must use
    /// [`Self::validate_bc_sampled_extent`] instead.
    fn validate_bc_extent(
        &self,
        width: usize,
        height: usize,
        name: &str,
    ) -> Result<usize, MetalError> {
        self.validate_bc_words(width, height, 1, name)
    }

    /// Pure extent arithmetic for sampled-render BC binds: the number of
    /// output words a `width`x`height` level occupies, bounded by
    /// [`MAX_SAMPLED_BC_TEXELS`] per axis count instead of the compute
    /// grid. Kept device-free so the lifted bound is unit-testable.
    fn sampled_bc_word_count(
        width: usize,
        height: usize,
        words_per_texel: usize,
        name: &str,
    ) -> Result<usize, MetalError> {
        let _ = name;
        let pixels = width
            .checked_mul(height)
            .filter(|pixels| {
                (1..=MAX_SAMPLED_BC_TEXELS).contains(pixels)
                    && width <= MAX_SAMPLED_BC_DIMENSION
                    && height <= MAX_SAMPLED_BC_DIMENSION
            })
            .ok_or_else(|| {
                MetalError::new(
                    "texture bounds",
                    format!(
                        "expected sampled extent within {MAX_SAMPLED_BC_DIMENSION}x{MAX_SAMPLED_BC_DIMENSION}"
                    ),
                )
            })?;
        pixels
            .checked_mul(words_per_texel)
            .ok_or_else(|| MetalError::new("texture bounds", "sampled word count overflow"))
    }

    /// [`Self::validate_bc_extent`] for BC textures bound for fragment
    /// sampling (sampled-render paths only): no compute-grid texel cap,
    /// only overflow-safe sampled extents and BC device support.
    fn validate_bc_sampled_extent(
        &self,
        width: usize,
        height: usize,
        name: &str,
    ) -> Result<usize, MetalError> {
        let words = Self::sampled_bc_word_count(width, height, 1, name)?;
        if !self.device.supportsBCTextureCompression() {
            return Err(MetalError::new(
                MetalError::BC_UNAVAILABLE,
                format!("{name} is unavailable"),
            ));
        }
        Ok(words)
    }

    /// Checks the level's size against the dispatch limit and the device's
    /// BC support, and returns the number of output words.
    fn validate_bc_words(
        &self,
        width: usize,
        height: usize,
        words_per_texel: usize,
        name: &str,
    ) -> Result<usize, MetalError> {
        let limit = MAX_GRID_WORDS / words_per_texel;
        let pixels = width
            .checked_mul(height)
            .filter(|pixels| (1..=limit).contains(pixels))
            .ok_or_else(|| {
                MetalError::new("texture bounds", format!("expected 1..={limit} texels"))
            })?;
        if !self.device.supportsBCTextureCompression() {
            return Err(MetalError::new(
                MetalError::BC_UNAVAILABLE,
                format!("{name} is unavailable"),
            ));
        }
        Ok(pixels * words_per_texel)
    }

    fn read_bc_blocks(
        &self,
        format: MTLPixelFormat,
        blocks: &[u8],
        row_pitch: usize,
        width: usize,
        height: usize,
        words: usize,
    ) -> Result<Vec<u32>, MetalError> {
        autoreleasepool(|_| {
            // SAFETY: The positive bounded dimensions and supported BC format
            // describe a 2D texture with just its base level.
            let descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    format, width, height, false,
                )
            };
            descriptor.setStorageMode(MTLStorageMode::Shared);
            descriptor.setUsage(MTLTextureUsage::ShaderRead);
            let texture = self
                .device
                .newTextureWithDescriptor(&descriptor)
                .ok_or_else(|| {
                    MetalError::new("newTextureWithDescriptor", "BC allocation failed")
                })?;
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width,
                    height,
                    depth: 1,
                },
            };
            // Apple documents a zero stride for a single compressed block row.
            let bytes_per_row = if height <= 4 { 0 } else { row_pitch };
            // SAFETY: The region spans the whole level, including any partial
            // edge block. Both callers validate that the input holds all rows
            // of complete blocks of this format at the supplied, block-aligned
            // stride.
            unsafe {
                texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                    region,
                    0,
                    NonNull::from(blocks).cast(),
                    bytes_per_row,
                );
            }
            let (source, entry) =
                if format == MTLPixelFormat::BC4_RSnorm || format == MTLPixelFormat::BC5_RGSnorm {
                    (BC_SNORM_READBACK, "read_bc_snorm")
                } else if format == MTLPixelFormat::BC6H_RGBUfloat
                    || format == MTLPixelFormat::BC6H_RGBFloat
                {
                    (BC_FLOAT_READBACK, "read_bc_float")
                } else {
                    (BC_READBACK, "read_bc")
                };
            self.run(source, entry, ComputeInput::Texture(&texture, words))
                .map(|profile| profile.output)
        })
    }
}

#[cfg(test)]
mod sampled_bc_extent_tests {
    use super::*;

    #[test]
    fn sampled_bc_extent_lifts_the_compute_grid_cap() {
        // The compute-readback cap stays at 4096 texels (64x64) ...
        assert_eq!(MAX_GRID_WORDS, 4096);
        // ... while a 1080p sampled BC extent is accepted for fragment
        // sampling, where no per-texel compute dispatch happens.
        assert_eq!(
            NativeCompute::sampled_bc_word_count(1920, 1080, 1, "BC1").unwrap(),
            1920 * 1080
        );
        assert!(1920usize * 1080 > MAX_GRID_WORDS);
    }

    #[test]
    fn sampled_bc_extent_rejects_degenerate_and_oversized_dimensions() {
        assert!(NativeCompute::sampled_bc_word_count(0, 8, 1, "BC1").is_err());
        assert!(NativeCompute::sampled_bc_word_count(8, 0, 1, "BC1").is_err());
        assert!(
            NativeCompute::sampled_bc_word_count(MAX_SAMPLED_BC_DIMENSION + 1, 1, 1, "BC1")
                .is_err()
        );
        assert!(
            NativeCompute::sampled_bc_word_count(1, MAX_SAMPLED_BC_DIMENSION + 1, 1, "BC1")
                .is_err()
        );
    }
}
