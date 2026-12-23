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
        let limits = crate::encoder_status::ReportLimits::default();
        let error = command.error().map_or_else(
            || format!("unexpected command status {status:?}"),
            |error| {
                let failure = crate::encoder_status::command_buffer_failure(command, &limits);
                crate::encoder_status::failure_summary(
                    failure.as_ref(),
                    &error.localizedDescription().to_string(),
                    &limits,
                )
            },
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

fn size(width: usize) -> MTLSize {
    MTLSize {
        width,
        height: 1,
        depth: 1,
    }
}

/// Derive the threadgroup grid for a one-dimensional `dispatchThreads` call.
///
/// `threads` is the total thread count and `width` the threads per group, so
/// the grid is `[ceil(threads / width), 1, 1]`. The conversion to `u32` is
/// checked: an oversized grid is an error, never a wrapped count. The helper
/// is pure arithmetic, so callers run it before creating an encoder and a
/// rejected grid encodes nothing.
fn checked_threadgroups(threads: usize, width: usize) -> Result<[u32; 3], MetalError> {
    if width == 0 {
        return Err(MetalError::new(
            "dispatch counts",
            "threadgroup width must be nonzero",
        ));
    }
    let groups = threads.div_ceil(width);
    let groups = u32::try_from(groups).map_err(|_| {
        MetalError::new(
            "dispatch counts",
            format!("threadgroups {groups} do not fit in 32 bits"),
        )
    })?;
    Ok([groups, 1, 1])
}

/// Hard upper bound on the threadgroups one dispatch record may ask for.
///
/// The bound applies to the product of the record's three axes, not to each
/// axis separately: a garbage indirect record can keep every axis inside
/// 32 bits and still multiply past it. The product is formed in `u128`, so a
/// record whose axes multiply past the bound is rejected instead of wrapping
/// back into a small dispatch.
pub const MAX_DISPATCH_THREADGROUPS: u128 = 1 << 22;

/// Hard upper bound on instances in one draw record.
pub const MAX_DISPATCH_INSTANCES: u128 = 1 << 20;

/// Hard upper bound on the vertices one draw record may fetch, counted as
/// vertices per instance times instances.
pub const MAX_DISPATCH_VERTICES: u128 = 1 << 26;

/// Hard upper bound on the indices one indexed draw record may read, counted
/// as indices per instance times instances.
pub const MAX_DISPATCH_INDICES: u128 = 1 << 26;

impl NativeCompute {
    /// Check one dispatch or draw record's counts against the hard caps
    /// before any count reaches an encoder.
    ///
    /// Covers both direct records, whose counts the host computed, and
    /// indirect records, whose counts are read from guest memory and may be
    /// garbage. Every product is formed in `u128`. A record over a cap is
    /// rejected with an error; counts are never clamped, so no work is
    /// encoded for it.
    ///
    /// A zero threadgroup axis makes the product zero and passes: a dispatch
    /// with no threadgroups asks for no work, whatever the other axes say.
    ///
    /// # Errors
    ///
    /// Returns an error naming the count and its limit when the threadgroup
    /// product exceeds `MAX_DISPATCH_THREADGROUPS`, the instance count
    /// exceeds `MAX_DISPATCH_INSTANCES`, or `vertices * instances` /
    /// `indices * instances` exceed `MAX_DISPATCH_VERTICES` /
    /// `MAX_DISPATCH_INDICES`.
    pub fn validate_dispatch_counts(
        threadgroups: [u32; 3],
        instances: u32,
        vertices: u32,
        indices: u32,
    ) -> Result<(), MetalError> {
        let groups = threadgroups.into_iter().map(u128::from).product::<u128>();
        if groups > MAX_DISPATCH_THREADGROUPS {
            return Err(MetalError::new(
                "dispatch counts",
                format!("threadgroups {groups} exceed the limit {MAX_DISPATCH_THREADGROUPS}"),
            ));
        }
        let instances = u128::from(instances);
        if instances > MAX_DISPATCH_INSTANCES {
            return Err(MetalError::new(
                "dispatch counts",
                format!("instances {instances} exceed the limit {MAX_DISPATCH_INSTANCES}"),
            ));
        }
        let vertices = u128::from(vertices) * instances;
        if vertices > MAX_DISPATCH_VERTICES {
            return Err(MetalError::new(
                "dispatch counts",
                format!("vertices {vertices} exceed the limit {MAX_DISPATCH_VERTICES}"),
            ));
        }
        let indices = u128::from(indices) * instances;
        if indices > MAX_DISPATCH_INDICES {
            return Err(MetalError::new(
                "dispatch counts",
                format!("indices {indices} exceed the limit {MAX_DISPATCH_INDICES}"),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod dispatch_count_tests {
    use super::*;

    fn check(
        threadgroups: [u32; 3],
        instances: u32,
        vertices: u32,
        indices: u32,
    ) -> Result<(), MetalError> {
        NativeCompute::validate_dispatch_counts(threadgroups, instances, vertices, indices)
    }

    fn rejected(result: Result<(), MetalError>) -> MetalError {
        result.expect_err("counts over a cap must be rejected")
    }

    #[test]
    fn threadgroup_cap_is_a_hard_bound() {
        let cap = MAX_DISPATCH_THREADGROUPS as u32;
        assert!(check([cap - 1, 1, 1], 0, 0, 0).is_ok());
        assert!(check([cap, 1, 1], 0, 0, 0).is_ok());
        let error = rejected(check([cap + 1, 1, 1], 0, 0, 0));
        assert_eq!(error.operation, "dispatch counts");
        assert!(error.detail.contains("threadgroups"), "{error}");
    }

    #[test]
    fn threadgroup_cap_bounds_the_128_bit_product() {
        // 2^16 * 2^16 = 2^32, which is zero when the product wraps in 32 bits.
        let error = rejected(check([1 << 16, 1 << 16, 1], 0, 0, 0));
        assert!(error.detail.contains("threadgroups"), "{error}");
        // Exactly at the cap when multiplied across axes.
        assert!(check([1 << 11, 1 << 11, 1], 0, 0, 0).is_ok());
        let error = rejected(check([1 << 11, (1 << 11) + 1, 1], 0, 0, 0));
        assert!(error.detail.contains("threadgroups"), "{error}");
        // Every axis at its u32 maximum cannot wrap below the cap.
        let error = rejected(check([u32::MAX; 3], 0, 0, 0));
        assert!(error.detail.contains("threadgroups"), "{error}");
    }

    #[test]
    fn instance_cap_is_a_hard_bound() {
        let cap = MAX_DISPATCH_INSTANCES as u32;
        assert!(check([1, 1, 1], cap - 1, 0, 0).is_ok());
        assert!(check([1, 1, 1], cap, 0, 0).is_ok());
        let error = rejected(check([1, 1, 1], cap + 1, 0, 0));
        assert_eq!(error.operation, "dispatch counts");
        assert!(error.detail.contains("instances"), "{error}");
    }

    #[test]
    fn vertex_cap_bounds_vertices_times_instances() {
        let cap = MAX_DISPATCH_VERTICES as u32;
        assert!(check([1, 1, 1], 1, cap - 1, 0).is_ok());
        assert!(check([1, 1, 1], 1, cap, 0).is_ok());
        let error = rejected(check([1, 1, 1], 1, cap + 1, 0));
        assert_eq!(error.operation, "dispatch counts");
        assert!(error.detail.contains("vertices"), "{error}");
        // Two instances at half the cap land exactly on it.
        assert!(check([1, 1, 1], 2, cap / 2, 0).is_ok());
        let error = rejected(check([1, 1, 1], 2, cap / 2 + 1, 0));
        assert!(error.detail.contains("vertices"), "{error}");
        // The largest admitted instance count times every possible vertex
        // count is rejected instead of wrapping.
        let error = rejected(check([1, 1, 1], MAX_DISPATCH_INSTANCES as u32, u32::MAX, 0));
        assert!(error.detail.contains("vertices"), "{error}");
    }

    #[test]
    fn index_cap_bounds_indices_times_instances() {
        let cap = MAX_DISPATCH_INDICES as u32;
        assert!(check([1, 1, 1], 1, 0, cap - 1).is_ok());
        assert!(check([1, 1, 1], 1, 0, cap).is_ok());
        let error = rejected(check([1, 1, 1], 1, 0, cap + 1));
        assert_eq!(error.operation, "dispatch counts");
        assert!(error.detail.contains("indices"), "{error}");
        assert!(check([1, 1, 1], 2, 0, cap / 2).is_ok());
        let error = rejected(check([1, 1, 1], 2, 0, cap / 2 + 1));
        assert!(error.detail.contains("indices"), "{error}");
        let error = rejected(check([1, 1, 1], MAX_DISPATCH_INSTANCES as u32, 0, u32::MAX));
        assert!(error.detail.contains("indices"), "{error}");
    }

    #[test]
    fn oversized_group_axis_is_rejected_before_encoding() {
        // [1 << 24, 1, 1] is far over the threadgroup cap. Both the grid
        // derivation and the validator are pure arithmetic and touch no
        // encoder, so the error means nothing was encoded.
        let groups = checked_threadgroups(1 << 24, 1).expect("the count fits in u32");
        assert_eq!(groups, [1 << 24, 1, 1]);
        let error = rejected(check(groups, 0, 0, 0));
        assert_eq!(error.operation, "dispatch counts");
        assert!(error.detail.contains("threadgroups"), "{error}");
    }

    #[test]
    fn zero_work_records_pass() {
        // A zero threadgroup axis asks for no work whatever the other axes are.
        assert!(check([0, u32::MAX, u32::MAX], 0, 0, 0).is_ok());
        assert!(check([1, 1, 1], 0, u32::MAX, u32::MAX).is_ok());
    }
}
