/// Validate the caller's explicit buffer sets before any GPU work.
///
/// An empty stream cannot satisfy a declared constant buffer and is rejected
/// rather than bound as a zero-length allocation. Slot collisions are rejected
/// because the vertex stage shares one buffer index space between vertex and
/// constant buffers.
fn validate_geometry_streams(
    vertex: &[MetalBufferStream<'_>],
    constants: &[MetalBufferStream<'_>],
) -> Result<(), MetalError> {
    let mut slots = Vec::new();
    for stream in vertex.iter().chain(constants) {
        if stream.slot > MAX_GEOMETRY_SLOT {
            return Err(MetalError::new(
                "geometry binding",
                format!("buffer slot {} exceeds the supported range", stream.slot),
            ));
        }
        if stream.bytes.is_empty() || stream.bytes.len() % 4 != 0 {
            return Err(MetalError::new(
                "geometry binding",
                format!(
                    "buffer slot {} holds {} bytes; expected a nonzero multiple of four",
                    stream.slot,
                    stream.bytes.len()
                ),
            ));
        }
        if slots.contains(&stream.slot) {
            return Err(MetalError::new(
                "geometry binding",
                format!("buffer slot {} is bound twice", stream.slot),
            ));
        }
        slots.push(stream.slot);
    }
    Ok(())
}

/// Validate an explicit-ABI draw against the pipeline reflection.
///
/// Every used vertex binding must be a buffer the caller bound in either the
/// vertex or constant set. Every used fragment binding must be a constant
/// buffer, or the single sampled texture/sampler pair when it was supplied.
fn validate_geometry_render_bindings(
    reflection: &MTLAutoreleasedRenderPipelineReflection,
    vertex: &[MetalBufferStream<'_>],
    constants: &[MetalBufferStream<'_>],
    sampled: bool,
) -> Result<(), MetalError> {
    let bound = |bindings: &[MetalBufferStream<'_>], index| {
        bindings
            .iter()
            .any(|stream| usize::from(stream.slot) == index)
    };
    let vertex_bindings = reflection.vertexBindings();
    for index in 0..vertex_bindings.count() {
        let binding = vertex_bindings.objectAtIndex(index);
        if !binding.isUsed() {
            continue;
        }
        let slot = binding.index();
        if binding.r#type() != MTLBindingType::Buffer
            || !(bound(vertex, slot) || bound(constants, slot))
        {
            return Err(MetalError::new(
                "validate render reflection",
                format!("vertex buffer {slot} is not bound by the caller"),
            ));
        }
    }
    let fragment_bindings = reflection.fragmentBindings();
    for index in 0..fragment_bindings.count() {
        let binding = fragment_bindings.objectAtIndex(index);
        if !binding.isUsed() {
            continue;
        }
        let slot = binding.index();
        let supported = match binding.r#type() {
            MTLBindingType::Buffer => bound(constants, slot),
            MTLBindingType::Texture | MTLBindingType::Sampler => sampled && slot == 0,
            _ => false,
        };
        if !supported {
            return Err(MetalError::new(
                "validate render reflection",
                format!("fragment binding {slot} is not bound by the caller"),
            ));
        }
    }
    Ok(())
}

/// Validate the fixed binding contract of the bounded textured render
/// primitive against the shader reflection emitted by Metal. Vertex buffer 0
/// is positions and vertex buffer 1 is colors; fragment texture/sampler 0 are
/// available only when the caller bound them. Any other used resource is
/// rejected before encoding instead of relying on Metal validation to fault
/// or silently dropping the mismatch.
fn validate_sampled_render_bindings(
    reflection: &MTLAutoreleasedRenderPipelineReflection,
    sampled: bool,
) -> Result<(), MetalError> {
    validate_render_vertex_bindings(&reflection.vertexBindings())?;
    validate_render_fragment_bindings(&reflection.fragmentBindings(), sampled)
}

fn validate_render_vertex_bindings(
    bindings: &objc2_foundation::NSArray<ProtocolObject<dyn MTLBinding>>,
) -> Result<(), MetalError> {
    for index in 0..bindings.count() {
        let binding = bindings.objectAtIndex(index);
        if !binding.isUsed() {
            continue;
        }
        if binding.r#type() != MTLBindingType::Buffer || binding.index() > 1 {
            return Err(MetalError::new(
                "validate render reflection",
                format!(
                    "vertex binding {} is outside the position/color buffer contract",
                    binding.index()
                ),
            ));
        }
    }
    Ok(())
}

fn validate_render_fragment_bindings(
    bindings: &objc2_foundation::NSArray<ProtocolObject<dyn MTLBinding>>,
    sampled: bool,
) -> Result<(), MetalError> {
    for index in 0..bindings.count() {
        let binding = bindings.objectAtIndex(index);
        if !binding.isUsed() {
            continue;
        }
        let slot = binding.index();
        let supported = match binding.r#type() {
            MTLBindingType::Texture => sampled && slot == 0,
            MTLBindingType::Sampler => sampled && slot == 0,
            _ => false,
        };
        if !supported {
            return Err(MetalError::new(
                "validate render reflection",
                format!("fragment binding {slot} is outside the bound texture/sampler contract"),
            ));
        }
    }
    Ok(())
}

pub(crate) fn verify_render_validation(
    pipeline: &ProtocolObject<dyn MTLRenderPipelineState>,
) -> Result<(), MetalError> {
    if std::env::var("MTL_SHADER_VALIDATION").as_deref() != Ok("1") {
        return Ok(());
    }
    if !pipeline.respondsToSelector(sel!(shaderValidation)) {
        return Err(MetalError::new(
            "shaderValidation",
            "the runtime lacks the render pipeline state query",
        ));
    }
    // SAFETY: The selector exists and the newly created pipeline is private
    // to this thread. Its non-atomic property is read before encoding.
    if unsafe { pipeline.shaderValidation() } != MTLShaderValidation::Enabled {
        return Err(MetalError::new(
            "shaderValidation",
            "shader validation requested but inactive for the render pipeline",
        ));
    }
    Ok(())
}
