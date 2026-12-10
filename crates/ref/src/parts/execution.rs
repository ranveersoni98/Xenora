/// Execute original little-endian gfx1030 bytes with the synthetic binding ABI.
///
/// Lanes share a zero-initialized output image for bounded indexed memory
/// operations. Integer operations are exact modulo 2^32.
pub fn execute(code: &[u8], input: &[u32]) -> Result<Vec<u32>, ReferenceError> {
    if input.is_empty() || input.len() > MAX_INPUT_WORDS {
        return Err(error(0, "input word count outside reference limits"));
    }
    if code.len() > MAX_CODE_BYTES {
        return Err(error(0, "instruction stream exceeds reference limit"));
    }
    let program = decode(code)?;
    for instruction in &program {
        match instruction.op {
            Op::End if instruction.offset + instruction.byte_len != code.len() => {
                return Err(error(
                    instruction.offset + instruction.byte_len,
                    "trailing code after s_endpgm",
                ));
            }
            Op::Load {
                resource,
                index,
                width,
                ..
            } if resource != 0
                || (index != 0
                    && !matches!(
                        width,
                        BufferLoadWidth::Dword
                            | BufferLoadWidth::Dwordx2
                            | BufferLoadWidth::Dwordx4
                    )) =>
            {
                return Err(error(
                    instruction.offset,
                    "load outside synthetic binding ABI",
                ));
            }
            Op::Store {
                resource,
                index,
                width,
                ..
            } if resource != 4
                || (index != 0
                    && matches!(width, BufferStoreWidth::Byte | BufferStoreWidth::Short)) =>
            {
                return Err(error(
                    instruction.offset,
                    "store outside synthetic binding ABI",
                ));
            }
            Op::TypedLoad { resource, .. } if resource != 0 => {
                return Err(error(
                    instruction.offset,
                    "typed load outside synthetic binding ABI",
                ));
            }
            Op::TypedStore { resource, .. } if resource != 4 => {
                return Err(error(
                    instruction.offset,
                    "typed store outside synthetic binding ABI",
                ));
            }
            Op::AtomicAdd { resource, .. } | Op::AtomicCmpSwap { resource, .. }
                if resource != 4 =>
            {
                return Err(error(
                    instruction.offset,
                    "store outside synthetic binding ABI",
                ));
            }
            Op::ScalarLoad { resource, .. } if resource != 0 => {
                return Err(error(
                    instruction.offset,
                    "scalar load outside synthetic binding ABI",
                ));
            }
            _ => {}
        }
    }
    if !program
        .last()
        .is_some_and(|instruction| instruction.op == Op::End)
    {
        return Err(error(code.len(), "missing s_endpgm"));
    }
    // Waves are consecutive groups of 32 dispatch indices; a final partial
    // wave has absent lanes, which contribute 0 to compare masks. The output
    // buffer is one dispatch-wide memory image shared by every wave.
    let uses_flat = program
        .iter()
        .any(|instruction| matches!(instruction.op, Op::FlatLoad { .. } | Op::FlatStore { .. }));
    let uses_mubuf = program.iter().any(|instruction| {
        matches!(
            instruction.op,
            Op::Load { .. }
                | Op::Store { .. }
                | Op::TypedLoad { .. }
                | Op::TypedStore { .. }
                | Op::AtomicAdd { .. }
                | Op::AtomicCmpSwap { .. }
        )
    });
    if uses_flat
        && program.iter().any(|instruction| {
            matches!(
                instruction.op,
                Op::ImageSample { .. }
                    | Op::ImageGather4 { .. }
                    | Op::ImageLoad { .. }
                    | Op::ImageStore { .. }
                    | Op::ImageGetResInfo { .. }
            )
        })
    {
        return Err(error(0, "flat and image memory cannot be mixed"));
    }
    if uses_flat && uses_mubuf {
        return Err(error(0, "flat and buffer vector memory cannot be mixed"));
    }
    if program
        .iter()
        .filter(|instruction| matches!(instruction.op, Op::FlatStore { .. }))
        .count()
        > 1
    {
        return Err(error(0, "multiple flat store instructions"));
    }
    let initial_output = if uses_flat || uses_indexed_buffer_memory(&program) {
        0
    } else {
        OUTPUT_POISON
    };
    let words = if uses_flat {
        4 * input.len()
    } else {
        input.len()
    };
    let mut memory = vec![initial_output; words];
    let mut normal_writes = vec![false; words];
    let mut atomic_writes = vec![false; words];
    for (wave_start, wave) in input.chunks(32).enumerate().map(|(n, wave)| (n * 32, wave)) {
        execute_wave(
            &program,
            wave,
            input,
            wave_start,
            &mut memory,
            &mut normal_writes,
            &mut atomic_writes,
        )?;
    }
    Ok(memory)
}

fn error(offset: usize, detail: &'static str) -> ReferenceError {
    ReferenceError { offset, detail }
}

/// Read the consecutive SGPRs of a validated image descriptor.
fn read_descriptor_words(
    scalars: &[Option<u32>; 128],
    base: u8,
    count: usize,
    offset: usize,
) -> Result<Vec<u32>, ReferenceError> {
    (0..count)
        .map(|index| {
            scalars[usize::from(base) + index].ok_or_else(|| {
                error(
                    offset,
                    "image sample reads an uninitialized descriptor SGPR",
                )
            })
        })
        .collect()
}

/// The reference detail string for a texture sampling failure.
fn descriptor_detail(detail: texture_sampling::SamplingError) -> &'static str {
    match detail {
        texture_sampling::SamplingError::InvalidDimensions => "invalid texture dimensions",
        texture_sampling::SamplingError::InvalidMipCount => "invalid mip count",
        texture_sampling::SamplingError::MipOutOfBounds => "selected mip index is out of bounds",
        texture_sampling::SamplingError::InvalidRowPitch => "invalid row pitch for mip level",
        texture_sampling::SamplingError::InvalidOffset => "invalid buffer offset",
        texture_sampling::SamplingError::BufferTooSmall => "buffer is too small for texture layout",
        texture_sampling::SamplingError::NonFiniteCoordinates => "non-finite texture coordinates",
        texture_sampling::SamplingError::InvalidResourceType => {
            "resource descriptor is not a 2D image"
        }
        texture_sampling::SamplingError::InvalidResourceFormat => {
            "resource descriptor is not RGBA8 unorm"
        }
        texture_sampling::SamplingError::InvalidResourceLevel => {
            "unsupported resource level, channel select or base level"
        }
        texture_sampling::SamplingError::InvalidResourceExtent => {
            "resource width or height sets a reserved high bit"
        }
        texture_sampling::SamplingError::UnsupportedSwizzleMode => {
            "resource swizzle mode is not linear"
        }
        texture_sampling::SamplingError::InvalidResourceMinLod => "resource minimum LOD is nonzero",
        texture_sampling::SamplingError::InvalidResourceLevelRange => {
            "resource last level is below base level"
        }
        texture_sampling::SamplingError::ResourceExtensionNonzero => {
            "nonzero 256-bit resource extension words"
        }
        texture_sampling::SamplingError::ResourceUnsupportedBits { .. } => {
            "resource descriptor sets bits the validator does not support"
        }
        texture_sampling::SamplingError::SamplerAddressing => {
            "sampler addressing is not clamp-to-last-texel with normalized coordinates"
        }
        texture_sampling::SamplingError::SamplerFilter => "sampler filtering is not point",
        texture_sampling::SamplingError::SamplerMipFilter => "sampler mip filtering is not point",
        texture_sampling::SamplingError::SamplerLodRange => {
            "sampler LOD range does not cover the resource mip levels"
        }
        texture_sampling::SamplingError::SamplerUnsupportedBits { .. } => {
            "sampler sets bits the validator does not support"
        }
        texture_sampling::SamplingError::InvalidLod => {
            "explicit LOD is not a representable integer mip level"
        }
        texture_sampling::SamplingError::NonFiniteStoreData => {
            "typed image store data is non-finite"
        }
        texture_sampling::SamplingError::StoreOutOfBounds => {
            "typed image store is outside the resource"
        }
    }
}
