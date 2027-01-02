const MAX_INDEXED_VERTICES: usize = 1024;
const MAX_INDICES: usize = 4096;

/// An index buffer of 16- or 32-bit unsigned indices.
#[derive(Clone, Copy, Debug)]
pub enum IndexBuffer<'a> {
    U16(&'a [u16]),
    U32(&'a [u32]),
}

impl IndexBuffer<'_> {
    fn len(self) -> usize {
        match self {
            Self::U16(indices) => indices.len(),
            Self::U32(indices) => indices.len(),
        }
    }

    fn index(self, position: usize) -> u32 {
        match self {
            Self::U16(indices) => u32::from(indices[position]),
            Self::U32(indices) => indices[position],
        }
    }

    fn restart(self) -> u32 {
        match self {
            Self::U16(_) => u32::from(u16::MAX),
            Self::U32(_) => u32::MAX,
        }
    }

    fn size(self) -> usize {
        match self {
            Self::U16(_) => 2,
            Self::U32(_) => 4,
        }
    }

    /// The indices packed into little-endian words, the last one zero-padded.
    fn words(self) -> Vec<u32> {
        match self {
            Self::U16(indices) => indices
                .chunks(2)
                .map(|pair| {
                    u32::from(pair[0]) | pair.get(1).map_or(0, |&high| u32::from(high) << 16)
                })
                .collect(),
            Self::U32(indices) => indices.to_vec(),
        }
    }
}

/// One indexed triangle-list draw: `index_count` indices from `start_index`,
/// each fetching vertex `index + base_vertex`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexedDraw {
    pub start_index: usize,
    pub index_count: usize,
    pub base_vertex: i32,
    pub fill: DepthFill,
}

/// An offscreen pass of up to 16 indexed draws, in order, into a cleared
/// RGBA8Unorm target without depth attachment.
#[derive(Clone, Copy, Debug)]
pub struct IndexedPass<'a> {
    pub extent: [usize; 2],
    pub clear_color: [u8; 4],
    /// Up to 1024 clip-space float4 positions.
    pub vertices: &'a [[f32; 4]],
    /// Up to 4096 indices shared by every draw.
    pub indices: IndexBuffer<'a>,
    pub draws: &'a [IndexedDraw],
    /// As [`DepthPass::texture`], for [`DepthFill::Bc1Texture`] draws.
    pub texture: Option<&'a Bc1Upload<'a>>,
}

/// The fragment variant one draw needs; the depth and indexed passes share
/// the same two shaders.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FillVariant {
    Flat,
    Textured,
}

impl FillVariant {
    fn of(fill: DepthFill) -> Self {
        match fill {
            DepthFill::Flat(_) => Self::Flat,
            DepthFill::Bc1Texture => Self::Textured,
        }
    }

    fn function(self) -> &'static str {
        match self {
            Self::Flat => "depth_flat",
            Self::Textured => "depth_textured",
        }
    }
}

/// Values built on demand during one pass and kept for the rest of it.
///
/// A failed build stores nothing, so a later request retries instead of
/// treating the failure as a cached value. Passes have at most 16 draws, so
/// the linear scan is cheaper than a hash map.
struct PassMemo<K, V> {
    entries: Vec<(K, V)>,
}

impl<K, V> Default for PassMemo<K, V> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

/// Identity of a compiled library for the shared pipeline cache, matching
/// the key `render_rgba8_internal` builds so identical MSL shares entries.
fn library_identity(source: &str, options: &MTLCompileOptions) -> LibraryIdentity {
    if crate::archive::library_options_cache_eligible(options) {
        LibraryIdentity::Hashed(crate::archive::library_cache_id(source, options))
    } else {
        LibraryIdentity::Text(source.to_owned())
    }
}

impl<K: PartialEq, V> PassMemo<K, V> {
    /// The value for `key`, building it first if it is not held yet.
    fn get_or_try_insert_with<E>(
        &mut self,
        key: K,
        build: impl FnOnce() -> Result<V, E>,
    ) -> Result<&V, E> {
        if let Some(index) = self.entries.iter().position(|(held, _)| *held == key) {
            return Ok(&self.entries[index].1);
        }
        let value = build()?;
        self.entries.push((key, value));
        Ok(&self.entries.last().expect("just pushed").1)
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.entries
            .iter()
            .find(|(held, _)| held == key)
            .map(|(_, value)| value)
    }
}

impl NativeCompute {
    /// Draw an indexed offscreen pass and read back its colour.
    ///
    /// Each draw is one native `drawIndexedPrimitives` call on the pass's
    /// index buffer with the draw's start offset and signed base vertex, so
    /// Metal itself fetches the vertices. Every fetched vertex is checked
    /// against the vertex buffer first: out-of-range fetches and raw
    /// primitive-restart values are rejected, never left to the GPU. Base vertex needs no capability query: the
    /// Apple family 7 that [`NativeCompute::new`] requires supports it.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid extent, too many draws, vertices or
    /// indices, non-finite positions, an index count that is zero or not a
    /// multiple of 3, an index range past the buffer, a primitive-restart
    /// index, a fetched vertex outside the vertex buffer, a textured draw without texture, unavailable BC
    /// compression (operation `supportsBCTextureCompression`), or Metal setup
    /// or execution failure.
    pub fn render_indexed(&self, pass: &IndexedPass<'_>) -> Result<Vec<u8>, MetalError> {
        let [width, height] = pass.extent;
        let pixels = width
            .checked_mul(height)
            .filter(|&count| (1..=MAX_PIXELS).contains(&count))
            .ok_or_else(|| MetalError::new("render bounds", "expected 1..=4096 pixels"))?;
        validate_indexed_pass(pass)?;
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
                        MTLPixelFormat::Invalid,
                    )
                })?;
            }
            // Reuse a pooled Shared target when one of this extent is idle:
            // the pass clears it on load and the readback below runs only
            // after completion, so a recycled texture is invisible here.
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
            let positions: Vec<u32> = pass
                .vertices
                .as_flattened()
                .iter()
                .map(|value| value.to_bits())
                .collect();
            let positions = self.new_buffer(&positions)?;
            let indices = self.new_buffer(&pass.indices.words())?;
            let index_type = match pass.indices {
                IndexBuffer::U16(_) => MTLIndexType::UInt16,
                IndexBuffer::U32(_) => MTLIndexType::UInt32,
            };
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
            for draw in pass.draws {
                // SAFETY: Validation proved that every index the draw reads lies
                // inside the index buffer, that the offset is a multiple of the
                // index size, and that every `index + base_vertex` names a float4
                // of the position buffer, the only memory the vertex stage reads.
                // Fragment constants are copied by Metal and match the declared
                // types. The texture, when bound, is a live BC1 texture of this
                // device; both buffers outlive the command.
                unsafe {
                    encoder.setVertexBuffer_offset_atIndex(Some(&positions), 0, 0);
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
                    encoder.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset_instanceCount_baseVertex_baseInstance(
                        MTLPrimitiveType::Triangle,
                        draw.index_count,
                        index_type,
                        &indices,
                        draw.start_index * pass.indices.size(),
                        1,
                        draw.base_vertex as isize,
                        0,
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
            Ok(output)
        })
    }
}

fn validate_indexed_pass(pass: &IndexedPass<'_>) -> Result<(), MetalError> {
    let invalid = |reason: String| Err(MetalError::new("indexed pass", reason));
    if pass.draws.len() > MAX_DEPTH_DRAWS {
        return invalid("expected at most 16 draws".to_owned());
    }
    if !(1..=MAX_INDEXED_VERTICES).contains(&pass.vertices.len())
        || !(1..=MAX_INDICES).contains(&pass.indices.len())
    {
        return invalid("expected 1..=1024 vertices and 1..=4096 indices".to_owned());
    }
    if pass
        .vertices
        .as_flattened()
        .iter()
        .any(|value| !value.is_finite())
    {
        return Err(MetalError::new(
            "render input",
            "expected finite vertex data",
        ));
    }
    for (number, draw) in pass.draws.iter().enumerate() {
        if draw.index_count == 0 || !draw.index_count.is_multiple_of(3) {
            return invalid(format!(
                "draw {number}: index count must be a nonzero multiple of 3"
            ));
        }
        let end = draw
            .start_index
            .checked_add(draw.index_count)
            .filter(|&end| end <= pass.indices.len())
            .ok_or_else(|| {
                MetalError::new(
                    "indexed pass",
                    format!("draw {number}: index range past the index buffer"),
                )
            })?;
        for position in draw.start_index..end {
            let index = pass.indices.index(position);
            // Metal documents 0xFFFF / 0xFFFFFFFF as the primitive-restart value
            // of indexed draws without defining it for triangle lists, so the
            // raw value is rejected whatever the base vertex.
            if index == pass.indices.restart() {
                return invalid(format!(
                    "draw {number}: index {position} is the primitive-restart value"
                ));
            }
            let vertex = i64::from(index) + i64::from(draw.base_vertex);
            if !(0..pass.vertices.len() as i64).contains(&vertex) {
                return invalid(format!(
                    "draw {number}: index {position} fetches vertex {vertex} outside the vertex buffer"
                ));
            }
        }
        if draw.fill == DepthFill::Bc1Texture && pass.texture.is_none() {
            return invalid("textured draw without texture".to_owned());
        }
    }
    Ok(())
}

fn validate_depth_pass(pass: &DepthPass<'_>) -> Result<(), MetalError> {
    if pass.draws.len() > MAX_DEPTH_DRAWS {
        return Err(MetalError::new("depth pass", "expected at most 16 draws"));
    }
    if pass
        .draws
        .iter()
        .flat_map(|draw| draw.positions.as_flattened())
        .any(|value| !value.is_finite())
    {
        return Err(MetalError::new(
            "render input",
            "expected finite vertex data",
        ));
    }
    if let Some(clear) = pass.clear_depth
        && !(0.0..=1.0).contains(&clear)
    {
        return Err(MetalError::new(
            "depth pass",
            "expected a clear depth in 0..=1",
        ));
    }
    if pass.clear_depth.is_none()
        && pass
            .draws
            .iter()
            .any(|draw| draw.depth != DepthState::DISABLED)
    {
        return Err(MetalError::new(
            "depth pass",
            "a depth test or write needs a depth attachment",
        ));
    }
    if pass.texture.is_none()
        && pass
            .draws
            .iter()
            .any(|draw| draw.fill == DepthFill::Bc1Texture)
    {
        return Err(MetalError::new(
            "depth pass",
            "textured draw without texture",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod pass_memo_tests {
    use super::*;

    #[test]
    fn unused_variant_creates_no_pipeline() {
        let mut memo: PassMemo<FillVariant, u32> = PassMemo::default();
        let mut builds = 0;
        for fill in [DepthFill::Flat([1, 2, 3, 4]), DepthFill::Flat([5, 6, 7, 8])] {
            memo.get_or_try_insert_with(FillVariant::of(fill), || {
                builds += 1;
                Ok::<u32, ()>(builds)
            })
            .unwrap();
        }
        assert_eq!(builds, 1);
        assert!(memo.get(&FillVariant::Textured).is_none());
    }

    #[test]
    fn first_request_creates_one_and_repeats_create_none() {
        let mut memo: PassMemo<FillVariant, u32> = PassMemo::default();
        let mut builds = 0;
        for _ in 0..3 {
            let value = memo
                .get_or_try_insert_with(FillVariant::Flat, || {
                    builds += 1;
                    Ok::<u32, ()>(builds)
                })
                .unwrap();
            assert_eq!(*value, 1);
        }
        assert_eq!(builds, 1);
    }

    #[test]
    fn a_different_variant_creates_only_the_missing_one() {
        let mut memo: PassMemo<FillVariant, u32> = PassMemo::default();
        let mut builds = 0;
        let request =
            |memo: &mut PassMemo<FillVariant, u32>, builds: &mut u32, variant: FillVariant| {
                *memo
                    .get_or_try_insert_with(variant, || {
                        *builds += 1;
                        Ok::<u32, ()>(*builds)
                    })
                    .unwrap()
            };
        assert_eq!(request(&mut memo, &mut builds, FillVariant::Flat), 1);
        assert_eq!(request(&mut memo, &mut builds, FillVariant::Textured), 2);
        assert_eq!(request(&mut memo, &mut builds, FillVariant::Flat), 1);
        assert_eq!(builds, 2);
    }

    #[test]
    fn a_pass_requests_each_draw_variant_once() {
        let fills = [
            DepthFill::Flat([0; 4]),
            DepthFill::Bc1Texture,
            DepthFill::Flat([1; 4]),
        ];
        let mut memo: PassMemo<FillVariant, u32> = PassMemo::default();
        let mut builds = 0;
        for fill in fills {
            memo.get_or_try_insert_with(FillVariant::of(fill), || {
                builds += 1;
                Ok::<u32, ()>(builds)
            })
            .unwrap();
        }
        assert_eq!(builds, 2);
    }

    #[test]
    fn a_failed_creation_is_retried_not_cached() {
        let mut memo: PassMemo<FillVariant, u32> = PassMemo::default();
        let mut builds = 0;
        let first = memo.get_or_try_insert_with(FillVariant::Flat, || {
            builds += 1;
            Err::<u32, &str>("no device")
        });
        assert_eq!(first, Err("no device"));
        assert!(memo.get(&FillVariant::Flat).is_none());
        let second = memo.get_or_try_insert_with(FillVariant::Flat, || {
            builds += 1;
            Ok::<u32, &str>(builds)
        });
        assert_eq!(second, Ok(&2));
        assert_eq!(builds, 2);
    }
}
