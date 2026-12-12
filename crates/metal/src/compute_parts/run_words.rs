impl NativeCompute {
    /// Run trusted MSL with read-only words at buffer 0 and output words at buffer 1.
    ///
    /// The kernel must use one invocation per word and restrict its memory accesses
    /// to these bindings and ranges. Run this inside a child process with a wall
    /// deadline. The backend caps resources and dispatch size but does not verify
    /// the MSL, its control flow, or its termination.
    ///
    /// # Errors
    ///
    /// Returns an error for out-of-policy input sizes, compilation, resource setup,
    /// dispatch or completion failure.
    pub fn run_words(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
    ) -> Result<Vec<u32>, MetalError> {
        self.run_words_profiled(source, entry, input)
            .map(|profile| profile.output)
    }

    /// Run trusted MSL under the flat memory contract: the output aperture is
    /// four times the dispatch width, zero-initialized before the dispatch,
    /// matching `xenora_ref`'s flat memory model. The bounds, completion and
    /// trusted-kernel requirements of [`Self::run_words`] apply.
    ///
    /// # Errors
    ///
    /// Same error policy as [`Self::run_words`].
    pub fn run_words_flat(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
    ) -> Result<Vec<u32>, MetalError> {
        validate_words(source, entry, input)?;
        autoreleasepool(|_| {
            self.run_sized(source, entry, ComputeInput::FlatWords(input), None)
                .map(|profile| profile.output)
        })
    }

    /// Run trusted MSL with the output buffer zero-initialized instead of the
    /// diagnostic poison fill used by [`Self::run_words`].
    ///
    /// This entry point is for trusted kernels whose documented memory model
    /// includes readable or atomically updated output memory with a defined
    /// initial value. It has the same bounds and completion requirements.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::run_words`].
    pub fn run_words_zeroed(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
    ) -> Result<Vec<u32>, MetalError> {
        validate_words(source, entry, input)?;
        autoreleasepool(|_| {
            self.run_sized(source, entry, ComputeInput::WordsZeroed(input), None)
                .map(|profile| profile.output)
        })
    }

    /// Run a compiled gfx1030 kernel that performs integer-coordinate typed
    /// reads from a bound RGBA8 texture. The input's T# is validated against
    /// the texture; unlike sampling there is no sampler or runtime fault word.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid input, a descriptor/binding mismatch,
    /// compilation, resource setup, dispatch or completion failure.
    pub fn run_words_typed_image(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
        texture: &crate::texture_pipeline::MetalRgba8Texture,
    ) -> Result<Vec<u32>, MetalError> {
        validate_words(source, entry, input)?;
        validate_image_resource_binding(input, texture)?;
        autoreleasepool(|_| {
            self.run_sized(
                source,
                entry,
                ComputeInput::WordsImage {
                    words: input,
                    texture: texture.raw(),
                },
                None,
            )
            .map(|result| result.output)
        })
    }

    /// Run a compiled gfx1030 kernel that performs integer-coordinate typed
    /// writes to a bound RGBA8 texture. The input's T# is validated against the
    /// texture. The kernel takes a zeroed fault word at `[[buffer(2)]]`; a
    /// nonzero word after completion means an active lane stored outside the
    /// bounded resource or used non-finite data, and the output is discarded.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid input, a descriptor/binding mismatch,
    /// compilation, resource setup, dispatch or completion failure, or a
    /// typed-store domain fault.
    pub fn run_words_typed_image_store(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
        texture: &crate::texture_pipeline::MetalRgba8Texture,
    ) -> Result<Vec<u32>, MetalError> {
        validate_words(source, entry, input)?;
        validate_image_resource_binding(input, texture)?;
        autoreleasepool(|_| {
            let fault = self.pooled_buffer(&[0])?;
            let output = self
                .run_sized(
                    source,
                    entry,
                    ComputeInput::WordsImageStore {
                        words: input,
                        texture: texture.raw(),
                        fault: &fault,
                    },
                    None,
                )?
                .output;
            // SAFETY: run_sized returned after the command buffer completed, so
            // the GPU no longer writes the live, one-word shared buffer.
            let flags = unsafe { fault.contents().cast::<u32>().as_ptr().read() };
            // The submission retained its own reference and released it on
            // retire; the flags are copied out, so return the buffer to the
            // pool instead of deallocating it per call.
            self.release_pooled_buffer(fault);
            image_store_domain_result(flags)?;
            Ok(output)
        })
    }

    /// Run trusted MSL that also samples a bound RGBA8 texture and sampler.
    ///
    /// The input words reach `[[buffer(0)]]`, the output `[[buffer(1)]]`, and
    /// the validated texture and sampler `[[texture(0)]]` and `[[sampler(0)]]`.
    /// The bounds, completion and trusted-kernel requirements of
    /// [`Self::run_words`] apply. The kernel also takes a zeroed fault word at
    /// `[[buffer(2)]]`; a nonzero word after completion means an active lane
    /// sampled outside the supported domain, and the output is discarded.
    ///
    /// # Errors
    ///
    /// Returns an error for out-of-policy input sizes, compilation, resource
    /// setup, dispatch or completion failure, and when an active lane's
    /// explicit LOD is not a whole mip level or a coordinate is NaN or
    /// infinite (the cases the CPU reference refuses).
    pub fn run_words_sampled(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
        texture: &crate::texture_pipeline::MetalRgba8Texture,
        sampler: &crate::sampler::MetalSampler,
    ) -> Result<Vec<u32>, MetalError> {
        validate_words(source, entry, input)?;
        validate_image_binding(input, texture, sampler)?;
        autoreleasepool(|_| {
            let fault = self.pooled_buffer(&[0])?;
            let output = self
                .run_sized(
                    source,
                    entry,
                    ComputeInput::WordsSampled {
                        words: input,
                        texture: texture.raw(),
                        sampler: sampler.raw(),
                        fault: &fault,
                    },
                    None,
                )?
                .output;
            // SAFETY: run_sized returned after the command buffer completed, so
            // the GPU no longer writes the live, one-word shared buffer.
            let flags = unsafe { fault.contents().cast::<u32>().as_ptr().read() };
            // See run_words_typed_image_store: the submission's retain was
            // released on retire, so return the buffer to the pool here.
            self.release_pooled_buffer(fault);
            sample_domain_result(flags)?;
            Ok(output)
        })
    }

    /// Resolve a synthetic guest input view and run the trusted fixture kernel.
    ///
    /// The validated word range is copied into its own Metal buffer at slot zero.
    /// Slot one receives a separate output buffer with the same number of words.
    /// The trusted-kernel requirements of [`Self::run_words`] also apply here.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported bindings or formats, invalid handles or
    /// ranges, or any error from [`Self::run_words`].
    pub fn run_guest_words(
        &self,
        source: &str,
        entry: &str,
        resources: &[GuestBuffer<'_>],
        view: GuestBufferView,
    ) -> Result<Vec<u32>, MetalError> {
        if view.binding != 0 {
            return Err(MetalError::new(
                "guest buffer binding",
                "expected input slot 0",
            ));
        }
        let buffer = resources
            .get(view.handle)
            .ok_or_else(|| MetalError::new("guest buffer handle", "handle is not in the table"))?;
        if buffer.format != GuestBuffer::U32_LE {
            return Err(MetalError::new("guest buffer format", "expected U32_LE"));
        }
        let word_size = size_of::<u32>();
        if !view.byte_offset.is_multiple_of(word_size)
            || !view.byte_len.is_multiple_of(word_size)
            || !(1..=MAX_GRID_WORDS).contains(&(view.byte_len / word_size))
        {
            return Err(MetalError::new(
                "guest buffer bounds",
                format!("expected an aligned range of 1..={MAX_GRID_WORDS} words"),
            ));
        }
        let bytes = view
            .byte_offset
            .checked_add(view.byte_len)
            .and_then(|end| buffer.bytes.get(view.byte_offset..end))
            .ok_or_else(|| MetalError::new("guest buffer bounds", "range exceeds the resource"))?;
        let words: Vec<_> = bytes
            .as_chunks::<{ size_of::<u32>() }>()
            .0
            .iter()
            .copied()
            .map(u32::from_le_bytes)
            .collect();
        self.run_words(source, entry, &words)
    }

}
