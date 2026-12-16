/// The guard bits a translated sample kernel sets in its fault word. They are
/// `xenora_shader::SAMPLE_FAULT_LOD` and `SAMPLE_FAULT_COORDINATES`; the metal
/// crate does not depend on the shader crate, so the values are repeated here
/// and pinned by the native sample tests.
const SAMPLE_FAULT_LOD: u32 = 1;
const SAMPLE_FAULT_COORDINATES: u32 = 2;

/// Refuse a dispatch whose fault word reports an out-of-domain active lane.
fn sample_domain_result(flags: u32) -> Result<(), MetalError> {
    if flags == 0 {
        return Ok(());
    }
    let mut reasons = Vec::new();
    if flags & SAMPLE_FAULT_LOD != 0 {
        reasons.push("an active lane's explicit LOD is not a whole mip level");
    }
    if flags & SAMPLE_FAULT_COORDINATES != 0 {
        reasons.push("an active lane's texture coordinate is NaN or infinite");
    }
    if flags & !(SAMPLE_FAULT_LOD | SAMPLE_FAULT_COORDINATES) != 0 {
        reasons.push("the kernel set an unknown fault bit");
    }
    Err(MetalError::new("image sample domain", reasons.join("; ")))
}

/// Refuse a dispatch whose fault word reports an out-of-domain typed store.
/// Bits 1 and 2 are pinned to `xenora_shader`'s typed-store bounds/data bits.
fn image_store_domain_result(flags: u32) -> Result<(), MetalError> {
    if flags == 0 {
        return Ok(());
    }
    let mut reasons = Vec::new();
    if flags & 1 != 0 {
        reasons.push("an active lane's typed image store is outside the resource");
    }
    if flags & 2 != 0 {
        reasons.push("an active lane's typed image store data is NaN or infinite");
    }
    if flags & !3 != 0 {
        reasons.push("the kernel set an unknown fault bit");
    }
    Err(MetalError::new("image store domain", reasons.join("; ")))
}

/// Validate the T# the synthetic input carries against a bound RGBA8 texture.
/// Returns the descriptor's last mip level for sampler validation by callers
/// that have one.
fn validate_image_resource_binding(
    input: &[u32],
    texture: &crate::texture_pipeline::MetalRgba8Texture,
) -> Result<u32, MetalError> {
    use xenora_ref::texture_sampling;

    let resource: [u32; 8] = input
        .get(0..8)
        .ok_or_else(|| {
            MetalError::new(
                "image resource descriptor",
                "input has fewer than eight descriptor words",
            )
        })?
        .try_into()
        .expect("a slice of length eight");
    let (desc, _base) = texture_sampling::parse_resource_descriptor(resource)
        .map_err(|error| MetalError::new("image resource descriptor", error.to_string()))?;
    let bound = texture.desc();
    if (desc.width, desc.height, desc.mips) != (bound.width, bound.height, bound.mips) {
        return Err(MetalError::new(
            "image resource descriptor",
            "descriptor disagrees with the bound texture width, height or mip count",
        ));
    }
    Ok(desc.mips - 1)
}

/// Validate the T# and S# the synthetic input carries against the bound texture
/// and sampler state before a translated sample runs.
///
/// The descriptor words are parsed with the `xenora-ref` reference functions so
/// the GPU path and the CPU oracle agree on what a valid descriptor is. The
/// crate graph permits the dependency (the reference crate has no dependencies
/// of its own); the shared copy alternative was not needed.
fn validate_image_binding(
    input: &[u32],
    texture: &crate::texture_pipeline::MetalRgba8Texture,
    sampler: &crate::sampler::MetalSampler,
) -> Result<(), MetalError> {
    use xenora_ref::texture_sampling;

    let last_level = validate_image_resource_binding(input, texture)?;
    let sampler_words: [u32; 4] = input
        .get(8..12)
        .ok_or_else(|| {
            MetalError::new(
                "image sampler descriptor",
                "input has fewer than twelve descriptor words",
            )
        })?
        .try_into()
        .expect("a slice of length four");
    texture_sampling::validate_sampler_descriptor(sampler_words, last_level)
        .map_err(|error| MetalError::new("image sampler descriptor", error.to_string()))?;

    let state = sampler.desc();
    let nearest = |filter: FilterMode| matches!(filter, FilterMode::Nearest);
    let clamp = |mode: AddressMode| matches!(mode, AddressMode::ClampToEdge);
    if !nearest(state.min_filter)
        || !nearest(state.mag_filter)
        || !nearest(state.mip_filter)
        || !clamp(state.address_u)
        || !clamp(state.address_v)
        || state.min_lod != 0.0
        || state.max_lod < last_level as f32
    {
        return Err(MetalError::new(
            "image sampler descriptor",
            "descriptor disagrees with the bound sampler state",
        ));
    }
    Ok(())
}

fn validate_words(source: &str, entry: &str, input: &[u32]) -> Result<(), MetalError> {
    if !(1..=MAX_GRID_WORDS).contains(&input.len()) {
        return Err(MetalError::new(
            "dispatch bounds",
            format!("expected 1..={MAX_GRID_WORDS} words, got {}", input.len()),
        ));
    }
    validate_source(source, &[entry])
}

fn validate_source(source: &str, entries: &[&str]) -> Result<(), MetalError> {
    if source.is_empty()
        || source.len() > MAX_SOURCE_BYTES
        || entries.iter().any(|entry| entry.is_empty())
    {
        return Err(MetalError::new(
            "source bounds",
            "expected nonempty entries and source of at most 64 KiB",
        ));
    }
    Ok(())
}

pub(crate) fn compile_options() -> Result<Retained<MTLCompileOptions>, MetalError> {
    let options = MTLCompileOptions::new();
    if !options.respondsToSelector(sel!(setMathMode:))
        || !options.respondsToSelector(sel!(setMathFloatingPointFunctions:))
    {
        return Err(MetalError::new(
            "MTLCompileOptions",
            "this Metal runtime lacks explicit safe and precise math options",
        ));
    }
    options.setMathMode(MTLMathMode::Safe);
    options.setMathFloatingPointFunctions(MTLMathFloatingPointFunctions::Precise);
    Ok(options)
}

pub(crate) fn find_function(
    library: &ProtocolObject<dyn MTLLibrary>,
    entry: &str,
) -> Result<Retained<ProtocolObject<dyn MTLFunction>>, MetalError> {
    library
        .newFunctionWithName(&NSString::from_str(entry))
        .ok_or_else(|| MetalError::new("newFunctionWithName", format!("missing entry {entry}")))
}

pub(crate) fn complete_command(
    command: &ProtocolObject<dyn MTLCommandBuffer>,
) -> Result<(), MetalError> {
    command.commit();
    wait_command(command)
}

/// Block until a committed command buffer finishes and check its status.
fn wait_command(command: &ProtocolObject<dyn MTLCommandBuffer>) -> Result<(), MetalError> {
    command.waitUntilCompleted();
    check_command_status(command, command.status())
}

/// Public form of [`wait_command`] for callers that commit a command
/// buffer through a queued variant (see
/// `NativeCompute::phoenix_v368_resolve_rgba8_into_queued` and
/// `NativeCompute::phoenix_v370_copy_color_to_texture_queued` in
/// `resources.rs`) and check its completion later, at the point the
/// destination it wrote is reused. Kept as a named wrapper so the
/// queued present-resolve path has one explicit, shared completion
/// check instead of reaching for `waitUntilCompleted` ad hoc.
pub fn wait_and_check_command(
    command: &ProtocolObject<dyn MTLCommandBuffer>,
) -> Result<(), MetalError> {
    wait_command(command)
}

pub(crate) fn is_terminal(status: MTLCommandBufferStatus) -> bool {
    matches!(
        status,
        MTLCommandBufferStatus::Completed | MTLCommandBufferStatus::Error
    )
}

pub(crate) fn check_command_status(
    command: &ProtocolObject<dyn MTLCommandBuffer>,
    status: MTLCommandBufferStatus,
) -> Result<(), MetalError> {
    if status != MTLCommandBufferStatus::Completed {
        let error = command.error().map_or_else(
            || format!("unexpected command status {status:?}"),
            |error| error.localizedDescription().to_string(),
        );
        return Err(MetalError::new("waitUntilCompleted", error));
    }
    Ok(())
}

fn verify_shader_validation(
    pipeline: &ProtocolObject<dyn MTLComputePipelineState>,
) -> Result<(), MetalError> {
    if !pipeline.respondsToSelector(sel!(shaderValidation)) {
        return Err(MetalError::new(
            "shaderValidation",
            "the runtime lacks the pipeline state query",
        ));
    }
    // SAFETY: The selector exists and this newly created pipeline is private
    // to the current thread. The non-atomic property is read before encoding.
    if unsafe { pipeline.shaderValidation() } != MTLShaderValidation::Enabled {
        return Err(MetalError::new(
            "shaderValidation",
            "shader validation requested but inactive for the pipeline",
        ));
    }
    Ok(())
}

/// Allocate a readback destination without initializing it.
///
/// Contract: the caller must overwrite every element before reading any of
/// them. The submission retire path copies the full output word count over
/// this vector before it can be observed, and drops it unread when the
/// command reports an error, so no uninitialized element is ever read.
/// `u32` has no invalid bit patterns, which makes the uninitialized storage
/// sound to hold and drop; it only must not be read first.
fn uninitialized_words(word_count: usize) -> Vec<u32> {
    let mut words = Vec::with_capacity(word_count);
    // SAFETY: capacity is at least word_count and the caller overwrites all
    // word_count elements before any read (see the contract above).
    unsafe { words.set_len(word_count) };
    words
}

fn size(width: usize) -> MTLSize {
    MTLSize {
        width,
        height: 1,
        depth: 1,
    }
}

