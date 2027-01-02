// SPDX-License-Identifier: GPL-3.0-or-later

use objc2_metal::{MTLComputeCommandEncoder, MTLComputePipelineState};
use xenora_shader::air;

type AirComputeState = Retained<ProtocolObject<dyn MTLComputePipelineState>>;

/// Device-bound probe results. Only compiler-produced libraries reach dispatch.
pub struct AirCompute<'a> {
    gpu: &'a NativeCompute,
    target: air::Target,
}

impl AirCompute<'_> {
    /// Opt in to the exhaustive conversion check. Reuse a pipeline across
    /// pages, but never retain a passing result across devices or processes.
    pub fn verify_half(&mut self) -> Result<(), MetalError> {
        self.target.half_conversion_probe_passed = false;
        let mut cached: Option<(Vec<u8>, AirComputeState)> = None;
        air::half::verify(|bytes, words| {
            if cached.as_ref().is_none_or(|(lib, _)| lib != bytes) {
                cached = Some((bytes.to_vec(), self.gpu.air_compute_state(bytes)?));
            }
            let (_, state) = cached
                .as_ref()
                .ok_or_else(|| MetalError::new("AIR half probe", "missing conversion pipeline"))?;
            let mut result = Vec::with_capacity(words.len());
            for chunk in words.chunks(super::MAX_GRID_WORDS) {
                result.extend(self.gpu.air_readback(state, chunk)?);
            }
            Ok::<_, MetalError>(result)
        })
        .map_err(|e| MetalError::new("AIR half probe", format!("{e:?}")))?;
        self.target.half_conversion_probe_passed = true;
        Ok(())
    }

    /// Run a bounded, single-store kernel with zero-initialized output.
    pub fn run_words(
        &self,
        arch: xenora_shader::Architecture,
        code: &[u8],
        words: &[u32],
    ) -> Result<Vec<u32>, MetalError> {
        let kernel = self
            .target
            .compile(arch, code)
            .map_err(|e| MetalError::new("AIR compute translation", format!("{e:?}")))?;
        let state = self.gpu.air_compute_state(&kernel.metallib)?;
        self.gpu.air_readback(&state, words)
    }
}

const AIR_ENTRIES: [&str; 2] = [
    xenora_shader::VERTEX_ENTRY_POINT,
    xenora_shader::PIXEL_ENTRY_POINT,
];

impl NativeCompute {
    fn air_family(&self) -> Result<u32, MetalError> {
        self.device_memory_snapshot()
            .highest_known_apple_family
            .filter(|&family| family >= 7)
            .map(u32::from)
            .ok_or_else(|| MetalError::new("AIR family", "requires Apple family 7 or later"))
    }

    fn air_compute_state(&self, bytes: &[u8]) -> Result<AirComputeState, MetalError> {
        autoreleasepool(|_| {
            let function = self.load_air_stage(bytes, xenora_shader::ENTRY_POINT)?;
            self.device
                .newComputePipelineStateWithFunction_error(&function)
                .map_err(|e| {
                    MetalError::new("AIR compute pipeline", e.localizedDescription().to_string())
                })
        })
    }

    fn air_readback(&self, state: &AirComputeState, words: &[u32]) -> Result<Vec<u32>, MetalError> {
        let width = state
            .maxTotalThreadsPerThreadgroup()
            .min(super::MAX_THREADS_PER_GROUP);
        if words.is_empty() || width == 0 || words.len().div_ceil(width) > super::MAX_GROUPS {
            return Err(MetalError::new("AIR compute bounds", "invalid grid size"));
        }
        autoreleasepool(|_| {
            let mut result = vec![0u32; words.len()];
            let input = self.new_buffer(words)?;
            let output = self.new_buffer(&result)?;
            let command = self
                .queue
                .commandBuffer()
                .ok_or_else(|| MetalError::new("AIR compute", "command buffer unavailable"))?;
            let encoder = command
                .computeCommandEncoder()
                .ok_or_else(|| MetalError::new("AIR compute", "encoder unavailable"))?;
            encoder.setComputePipelineState(state);
            // SAFETY: the emitter addresses one word per grid index in each
            // disjoint shared buffer. Both stay live until completion.
            unsafe {
                encoder.setBuffer_offset_atIndex(Some(&input), 0, 0);
                encoder.setBuffer_offset_atIndex(Some(&output), 0, 1);
            }
            encoder.dispatchThreads_threadsPerThreadgroup(
                super::size(words.len()),
                super::size(width.min(words.len())),
            );
            encoder.endEncoding();
            complete_command(&command)?;
            // SAFETY: shared output was allocated from this entire slice,
            // is disjoint from it and no GPU writer remains.
            unsafe {
                output
                    .contents()
                    .cast::<u32>()
                    .as_ptr()
                    .copy_to_nonoverlapping(result.as_mut_ptr(), result.len());
            }
            Ok(result)
        })
    }

    pub fn probe_compute_air(&self) -> Result<AirCompute<'_>, MetalError> {
        let apple_family = self.air_family()?;
        let bytes = air::probe_library()
            .map_err(|e| MetalError::new("AIR compute probe", format!("{e:?}")))?;
        let state = self.air_compute_state(&bytes)?;
        let input: Vec<_> = (0..131u32).map(|i| i.wrapping_mul(0x9e37_79b9)).collect();
        let actual = self.air_readback(&state, &input)?;
        if actual
            .iter()
            .zip(input)
            .any(|(&out, x)| out != x.wrapping_add(0x1234_5678))
        {
            return Err(MetalError::new(
                "AIR compute probe",
                "wrapping addition readback mismatch",
            ));
        }
        Ok(AirCompute {
            gpu: self,
            target: air::Target {
                apple_family,
                air27_compute_probe_passed: true,
                half_conversion_probe_passed: false,
            },
        })
    }

    pub(super) fn load_air_stage(
        &self,
        bytes: &[u8],
        entry: &str,
    ) -> Result<Retained<ProtocolObject<dyn MTLFunction>>, MetalError> {
        let data = dispatch2::DispatchData::from_bytes(bytes);
        let library = self.device.newLibraryWithData_error(&data).map_err(|e| {
            MetalError::new(
                "newLibraryWithData",
                format!("{entry}: {}", e.localizedDescription()),
            )
        })?;
        find_function(&library, entry)
    }

    /// Probe this device with unequal clip-space W and varying RGB. The
    /// minimum family was checked at device creation. Cache failures too so
    /// a failed comparison cannot turn into an implicit source fallback.
    pub fn probe_graphics_air(&self) -> Result<air_graphics::Target, MetalError> {
        self.graphics_air_verified
            .get_or_init(|| {
                let program = air_graphics::probe()
                    .map_err(|e| MetalError::new("graphics AIR translation", format!("{e:?}")))?;
                let positions = [[-1., -1., 0., 1.], [6., -2., 0., 2.], [-1., 3., 0., 1.]];
                let colors = [[1., 0., 0., 1.], [0., 1., 0., 1.], [0., 0., 1., 1.]];
                let expected = self.render_rgba8(
                    &program.reference.msl,
                    AIR_ENTRIES,
                    &positions,
                    &colors,
                    [8, 8],
                    [0; 4],
                )?;
                let (actual, _) = self.render_rgba8_internal(
                    RenderSource::Air(&program),
                    AIR_ENTRIES,
                    &positions,
                    &colors,
                    [8, 8],
                    [0; 4],
                    None,
                    None,
                    1,
                    None,
                )?;
                if expected.chunks_exact(4).any(|p| p[3] != 255)
                    || expected[..4] == expected[252..]
                    || expected != actual[0]
                {
                    return Err(MetalError::new(
                        "graphics AIR probe",
                        "expected a full gradient matching the reference MSL readback",
                    ));
                }
                Ok(())
            })
            .as_ref()
            .map_err(|e| MetalError::new(e.operation, e.detail.clone()))?;
        Ok(air_graphics::Target {
            apple_family: self.air_family()?,
            graphics_readback_passed: true,
        })
    }

    /// Render a synthetic-ABI AIR pair to contiguous RGBA8 attachments.
    pub fn render_air_rgba8(
        &self,
        program: &air_graphics::Pipeline,
        vertices: &[[f32; 4]; 3],
        colors: &[[f32; 4]; 3],
        extent: [usize; 2],
        clear: [u8; 4],
    ) -> Result<Vec<Vec<u8>>, MetalError> {
        if !program.is_synthetic() {
            return Err(MetalError::new(
                "graphics AIR ABI",
                "explicit streams required",
            ));
        }
        let count = air_target_count(program)?;
        self.probe_graphics_air()?;
        self.render_rgba8_internal(
            RenderSource::Air(program),
            AIR_ENTRIES,
            vertices,
            colors,
            extent,
            clear,
            None,
            None,
            count,
            None,
        )
        .map(|(pixels, _)| pixels)
    }

    /// Render one non-instanced triangle list. Check every declared stream
    /// before submission; pointer reflection alone cannot bound vertex loads.
    pub fn render_air_geometry_rgba8(
        &self,
        program: &air_graphics::Pipeline,
        vertex: &[MetalBufferStream<'_>],
        constants: &[MetalBufferStream<'_>],
        vertex_count: u32,
        extent: [usize; 2],
        clear: [u8; 4],
    ) -> Result<Vec<Vec<u8>>, MetalError> {
        let count = air_target_count(program)?;
        validate_geometry_streams(vertex, constants)?;
        if vertex_count == 0
            || vertex_count > MAX_GEOMETRY_VERTICES
            || !vertex_count.is_multiple_of(3)
        {
            return Err(MetalError::new(
                "geometry draw",
                "invalid triangle-list vertex count",
            ));
        }
        let covers = |streams: &[MetalBufferStream<'_>], slot, len| {
            streams
                .iter()
                .any(|s| s.slot == slot && s.bytes.len() >= len)
        };
        for stream in program.streams() {
            let records = match stream.step_rate {
                xenora_shader::InputRate::PerVertex => vertex_count,
                xenora_shader::InputRate::PerInstance => 1,
            };
            if !covers(
                vertex,
                stream.slot,
                records as usize * stream.stride as usize,
            ) {
                return Err(MetalError::new(
                    "graphics AIR ABI",
                    format!("missing or short vertex buffer {}", stream.slot),
                ));
            }
        }
        for buffer in program.constants() {
            if !covers(constants, buffer.slot, buffer.size as usize) {
                return Err(MetalError::new(
                    "graphics AIR ABI",
                    format!("missing or short constant buffer {}", buffer.slot),
                ));
            }
        }
        self.probe_graphics_air()?;
        let streams = GeometryStreams {
            vertex,
            constants,
            vertex_count,
        };
        self.render_rgba8_internal(
            RenderSource::Air(program),
            AIR_ENTRIES,
            &[[0.; 4]; 3],
            &[[0.; 4]; 3],
            extent,
            clear,
            None,
            None,
            count,
            Some(&streams),
        )
        .map(|(pixels, _)| pixels)
    }
}

fn air_target_count(program: &air_graphics::Pipeline) -> Result<usize, MetalError> {
    if program.writes_depth() || !matches!(program.color_mask(), 1 | 3 | 7 | 15) {
        return Err(MetalError::new(
            "graphics AIR attachments",
            "expected one through four contiguous colors without depth",
        ));
    }
    Ok(program.color_mask().count_ones() as usize)
}
