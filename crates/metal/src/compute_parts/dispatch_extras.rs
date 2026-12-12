impl NativeCompute {
    /// Run trusted MSL with an explicit one-dimensional threadgroup width.
    ///
    /// The grid still contains one invocation per input word. The requested width
    /// is passed to Metal even when the grid is smaller or ends in a partial group.
    /// The trusted-kernel requirements of [`Self::run_words`] apply.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::run_words_profiled`], with dispatch
    /// bounds evaluated using this width. Zero and widths above the device or
    /// pipeline limit are rejected.
    pub fn run_words_with_group_width(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
        width: usize,
    ) -> Result<RunProfile, MetalError> {
        self.run_profiled_words(source, entry, input, Some(width))
    }

    /// Run a trusted four-word-per-invocation Wave64 prepass with an exact
    /// threadgroup width. Input includes all padded lanes. Callers must validate
    /// the returned execution status or finite vertex positions before use.
    pub fn run_words_flat_with_group_width(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
        width: usize,
    ) -> Result<Vec<u32>, MetalError> {
        validate_words(source, entry, input)?;
        if width != 64 || input.is_empty() || input.len() % 64 != 0 {
            return Err(MetalError::new(
                "wave64 prepass",
                "expected complete 64-lane workgroups",
            ));
        }
        autoreleasepool(|_| {
            self.run_sized(source, entry, ComputeInput::FlatWords(input), Some(width))
                .map(|profile| profile.output)
        })
    }

    /// Find or compile the kernel and report the smaller of the device and pipeline width limits.
    ///
    /// Input size and threadgroup count are checked separately at dispatch.
    ///
    /// # Errors
    ///
    /// Returns an error if source validation, compilation or pipeline setup fails.
    pub fn max_group_width(&self, source: &str, entry: &str) -> Result<usize, MetalError> {
        validate_source(source, &[entry])?;
        autoreleasepool(|_| {
            let (pipeline, _, _) = self.prepare_compute_pipeline(source, entry)?;
            Ok(self.pipeline_group_width_limit(&pipeline))
        })
    }

    /// Execute a trusted generated resource kernel using an explicit narrow
    /// ABI: fault buffer 0, read-only input buffer 1, writable texture 0.
    /// Exactly 64 lanes, independently bounded; no guest command state inferred.
    pub fn phoenix_v18_dispatch_resource_wave64(
        &self,
        source: &str,
        input: &[u32],
        texture: &crate::texture_pipeline::MetalRgba8Texture,
    ) -> Result<Vec<u32>, MetalError> {
        let entry = "phoenix_native_resources_v15";
        validate_source(source, &[entry])?;
        if input.len() < 4 || input.len() > 16384 {
            return Err(MetalError::new("resource dispatch", "input bounds"));
        }
        autoreleasepool(|_| {
            let (p, _, _) = self.prepare_compute_pipeline(source, entry)?;
            if self.pipeline_group_width_limit(&p) < 64 {
                return Err(MetalError::new(
                    "resource dispatch",
                    "Wave64 width unsupported",
                ));
            }
            let data = self.pooled_buffer(input)?;
            let fault = self.pooled_filled_buffer(64 * size_of::<u32>(), u32::MAX)?;
            // Unretained references: data/fault are local, the texture is
            // borrowed for this call, and complete_command waits below.
            let cmd = self
                .queue
                .commandBufferWithUnretainedReferences()
                .ok_or_else(|| MetalError::new("resource dispatch", "command buffer"))?;
            let enc = cmd
                .computeCommandEncoder()
                .ok_or_else(|| MetalError::new("resource dispatch", "compute encoder"))?;
            enc.setComputePipelineState(&p);
            // SAFETY: explicit caller ABI, retained buffers and texture, exact group width.
            unsafe {
                enc.setBuffer_offset_atIndex(Some(&fault), 0, 0);
                enc.setBuffer_offset_atIndex(Some(&data), 0, 1);
                enc.setTexture_atIndex(Some(texture.raw()), 0);
            }
            enc.dispatchThreads_threadsPerThreadgroup(size(64), size(64));
            enc.endEncoding();
            complete_command(&cmd)?;
            // SAFETY: the 64-word shared buffer is live and GPU completion was checked.
            let result =
                unsafe { std::slice::from_raw_parts(fault.contents().cast::<u32>().as_ptr(), 64) }
                    .to_vec();
            // Completion was checked and the fault words copied out, so
            // return both buffers to the pool for the next dispatch.
            self.release_pooled_buffer(data);
            self.release_pooled_buffer(fault);
            if result.iter().any(|&x| x != 0) {
                return Err(MetalError::new(
                    "resource dispatch",
                    format!(
                        "{} shader fault lanes",
                        result.iter().filter(|&&x| x != 0).count()
                    ),
                ));
            }
            Ok(result)
        })
    }

    /// Native singleton texture sampler witness, taking an explicit snapshot.
    /// No inference of guest shader bindings or sampler state is performed.
    pub fn phoenix_v21_sample_singletons(
        &self,
        dimension: u32,
        pixels: &[[u8; 4]],
    ) -> Result<Vec<u32>, MetalError> {
        use objc2_metal::MTLTextureType;
        let n = pixels.len();
        if !(2..=64).contains(&n)
            || !match dimension {
                5 => true,
                9 => n == 6,
                10 => n >= 12 && n % 6 == 0,
                _ => false,
            }
        {
            return Err(MetalError::new("singleton array", "unsupported view shape"));
        }
        autoreleasepool(|_| {
            let desc = MTLTextureDescriptor::new();
            desc.setPixelFormat(MTLPixelFormat::RGBA8Unorm);
            desc.setTextureType(match dimension {
                5 => MTLTextureType::Type2DArray,
                9 => MTLTextureType::TypeCube,
                _ => MTLTextureType::TypeCubeArray,
            });
            // SAFETY: 1x1, one mip, array length consistent with type and bound.
            unsafe {
                desc.setWidth(1);
                desc.setHeight(1);
                desc.setArrayLength(if dimension == 5 { n } else { n / 6 });
            }
            desc.setStorageMode(MTLStorageMode::Shared);
            desc.setResourceOptions(MTLResourceOptions::StorageModeShared);
            desc.setUsage(MTLTextureUsage::ShaderRead);
            let texture = self
                .device
                .newTextureWithDescriptor(&desc)
                .ok_or_else(|| MetalError::new("singleton array", "native texture allocation"))?;
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
            };
            for (i, pixel) in pixels.iter().enumerate() {
                // SAFETY: exact one RGBA8 texel per valid face/array slice.
                unsafe {
                    texture.replaceRegion_mipmapLevel_slice_withBytes_bytesPerRow_bytesPerImage(
                        region,
                        0,
                        i,
                        NonNull::from(pixel).cast(),
                        4,
                        4,
                    );
                }
            }
            let (ty, expr) = match dimension {
                5 => (
                    "texture2d_array<float>",
                    "tex.sample(s,float2(0.5f),gid,level(0.0f))",
                ),
                9 => (
                    "texturecube<float>",
                    "tex.sample(s,dir[gid%6u],level(0.0f))",
                ),
                _ => (
                    "texturecube_array<float>",
                    "tex.sample(s,dir[gid%6u],gid/6u,level(0.0f))",
                ),
            };
            let source = format!(
                "#include <metal_stdlib>\nusing namespace metal;\nkernel void phoenix_v21_sample(device uint* out [[buffer(0)]], {ty} tex [[texture(0)]],uint gid [[thread_position_in_grid]]) {{ constexpr sampler s(coord::normalized,address::clamp_to_edge,filter::nearest); const float3 dir[6]={{float3(1,0,0),float3(-1,0,0),float3(0,1,0),float3(0,-1,0),float3(0,0,1),float3(0,0,-1)}}; uint4 p=uint4(round(clamp({expr},0.0f,1.0f)*255.0f)); out[gid]=p.x|(p.y<<8)|(p.z<<16)|(p.w<<24); }}"
            );
            let (pipe, _, _) = self.prepare_compute_pipeline(&source, "phoenix_v21_sample")?;
            let result = self.pooled_filled_buffer(n * size_of::<u32>(), 0)?;
            // Unretained references: texture and result are local and
            // complete_command waits below before either is released.
            let cmd = self
                .queue
                .commandBufferWithUnretainedReferences()
                .ok_or_else(|| MetalError::new("singleton array", "command buffer"))?;
            let enc = cmd
                .computeCommandEncoder()
                .ok_or_else(|| MetalError::new("singleton array", "encoder"))?;
            enc.setComputePipelineState(&pipe);
            unsafe {
                enc.setBuffer_offset_atIndex(Some(&result), 0, 0);
                enc.setTexture_atIndex(Some(&texture), 0);
            }
            let width = n.min(self.pipeline_group_width_limit(&pipe));
            if width == 0 {
                return Err(MetalError::new("singleton array", "group width"));
            }
            enc.dispatchThreads_threadsPerThreadgroup(size(n), size(width));
            enc.endEncoding();
            complete_command(&cmd)?;
            let output =
                unsafe { std::slice::from_raw_parts(result.contents().cast::<u32>().as_ptr(), n) }
                    .to_vec();
            self.release_pooled_buffer(result);
            Ok(output)
        })
    }

}
