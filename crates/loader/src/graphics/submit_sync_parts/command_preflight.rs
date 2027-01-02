impl GraphicsContext {
    fn descriptor_copy_source(
        &self,
        record: &[u8; 32],
        exclude_heap: u32,
        exclude_slot: usize,
        memory: &GuestMemory,
    ) -> Option<Descriptor> {
        let candidates = self.descriptor_mirror_index.get(record)?;
        for &(heap_id, slot) in candidates {
            if heap_id == exclude_heap && slot == exclude_slot {
                continue;
            }
            let Some(source) = self.descriptor_heaps.get(&heap_id) else {
                continue;
            };
            if source.mirror_records.get(&slot) != Some(record) {
                continue;
            }
            let Some(descriptor) = source.slots.get(slot) else {
                continue;
            };
            let base = source.effective_cpu_base();
            let Some(address) =
                base.checked_add(slot as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT))
            else {
                continue;
            };
            let mut current = [0u8; 32];
            if memory.read_bytes(address, &mut current).is_ok() && &current == record {
                return Some(descriptor);
            }
        }
        None
    }

    /// Decode a root-table base in either handle space a guest can hold,
    /// returning the heap id, slot index and the canonical GPU-space handle
    /// draw-time resolution (`resolve_binding`) expects.
    ///
    /// Xenora's minted GPU handles carry `GPU_DESCRIPTOR_SPACE` over
    /// `heap_id << 32`, but a console heap created at a guest address
    /// (`create_com_descriptor_heap_at` with `cpu_base`) is addressed by
    /// that guest base plus `slot * increment` — the shape the console
    /// `ListSetRootTable` slot passes through raw, and the shape larp's
    /// heap model uses (`start + index * step`, range-checked against the
    /// heap end). The CPU-space decode already bounds-checks against the
    /// heap's slots, and heap creation refuses ranges that would alias the
    /// synthetic space, so the two forms cannot name different live heaps.
    /// Normalizing here keeps a console-form bind resolvable at the draw
    /// without touching the draw-time decoder.
    fn decode_root_table_base(&self, value: u64) -> Option<(u32, usize, GpuDescriptorHandle)> {
        // Shared-pool GPU handles carry only the shared slot index; resolve
        // them through the live heap ranges first (the stateless decode
        // below cannot map them back to an owning heap).
        // Share pooled ownership lookups with draw-time remirroring. Only
        // ownership is cached; slot contents and liveness are checked live.
        if value & GPU_DESCRIPTOR_SPACE != 0 && (value & !GPU_DESCRIPTOR_SPACE) >> 32 == 0 {
            let decoded = REMIRROR_CACHE.with_borrow_mut(|cache| {
                cache.enter(self.identity, self.range_table_version());
                cache.decode_base(value, |raw| {
                    self.decode_gpu_descriptor_handle(raw)
                        .map(|(heap, index)| (heap.id, index as usize))
                })
            });
            if let Some((id, index)) = decoded {
                return Some((id, index, GpuDescriptorHandle(value)));
            }
        } else if let Some((handle, index)) = self.decode_gpu_descriptor_handle(value) {
            return Some((handle.id, index as usize, GpuDescriptorHandle(value)));
        }
        let (heap_id, index) = match Self::decode_descriptor_handle(value, true) {
            Some(decoded) => decoded,
            None => {
                let (handle, index) = self.decode_cpu_descriptor_handle(value)?;
                // Only explicitly addressed console heaps accept CPU-space
                // bases. A synthetic CPU descriptor is never a GPU table.
                self.descriptor_heaps.get(&handle.id)?.cpu_base?;
                (handle.id, index as usize)
            }
        };
        let offset = u64::try_from(index)
            .ok()?
            .checked_mul(u64::from(DESCRIPTOR_HANDLE_INCREMENT))?;
        if offset > u32::MAX as u64 {
            return None;
        }
        // The canonical handle must use the heap's minted GPU byte base:
        // pooled heaps carry `shared_byte_base()` (the shared slot index),
        // not `heap_id << 32`. Minting the own-space form for a pooled
        // heap stored a handle `decode_gpu_descriptor_handle` refuses at
        // the draw (its own-space branch requires `range_base.is_none()`),
        // so a console CPU-form bind to a pooled heap never resolved.
        let byte_base = self
            .descriptor_heaps
            .get(&heap_id)
            .and_then(|heap| heap.shared_byte_base())
            .unwrap_or(u64::from(heap_id) << 32);
        Some((
            heap_id,
            index,
            GpuDescriptorHandle(
                GPU_DESCRIPTOR_SPACE | byte_base.checked_add(offset)?,
            ),
        ))
    }

    /// Whether a recorded command names a resource.
    fn command_references_resource(command: &GraphicsCommand, resource: GraphicsHandle) -> bool {
        match command {
            GraphicsCommand::PhoenixV368DepthTarget { depth } => *depth == Some(resource),
            GraphicsCommand::PhoenixV368Resolve { dst, src } => {
                *dst == resource || *src == resource
            }
            GraphicsCommand::BuildAccelerationStructures(batch) => batch.resources.contains(&resource),
            GraphicsCommand::SetProvisionedDxilTarget { target } => *target == resource,
            GraphicsCommand::ResourceBarrier {
                resource: named, ..
            } => *named == resource,
            GraphicsCommand::UavBarrier {
                resource: Some(named),
            } => *named == resource,
            GraphicsCommand::SetRenderTargets {
                color_target,
                additional,
                ..
            } => color_target == &Some(resource) || additional.contains(&Some(resource)),
            GraphicsCommand::ClearRenderTarget { target, .. }
            | GraphicsCommand::PhoenixV18AttachmentClear { target, .. }
            | GraphicsCommand::PhoenixV366ColorClear { target, .. } => *target == resource,
            GraphicsCommand::SetVertexBuffer {
                resource: named, ..
            } => *named == resource,
            GraphicsCommand::SetIndexBuffer {
                resource: named, ..
            } => *named == resource,
            GraphicsCommand::CopyBufferRegion { dst, src, .. } => {
                *dst == resource || *src == resource
            }
            GraphicsCommand::CopyResource { dst, src } => *dst == resource || *src == resource,
            GraphicsCommand::CopyBufferToTextureMip { dst, src, .. } => {
                *dst == resource || *src == resource
            }
            GraphicsCommand::ExecuteIndirect {
                arg_buffer,
                count_buffer,
                ..
            } => {
                *arg_buffer == resource
                    || count_buffer.is_some_and(|(buffer, _)| buffer == resource)
            }
            _ => false,
        }
    }

    /// Append every resource a recorded command names.
    fn collect_command_resources(command: &GraphicsCommand, out: &mut Vec<GraphicsHandle>) {
        let mut push = |handle: GraphicsHandle| out.push(handle);
        match command {
            GraphicsCommand::PhoenixV368DepthTarget { depth: Some(h) } => push(*h),
            GraphicsCommand::PhoenixV368Resolve { dst, src } => {
                push(*dst);
                push(*src);
            }
            GraphicsCommand::BuildAccelerationStructures(batch) => out.extend_from_slice(&batch.resources),
            GraphicsCommand::SetProvisionedDxilTarget { target } => push(*target),
            GraphicsCommand::ResourceBarrier { resource, .. } => push(*resource),
            GraphicsCommand::UavBarrier {
                resource: Some(resource),
            } => push(*resource),
            GraphicsCommand::SetRenderTargets {
                color_target: Some(target),
                additional,
                ..
            } => {
                push(*target);
                out.extend(additional.iter().flatten().copied());
            }
            GraphicsCommand::ClearRenderTarget { target, .. }
            | GraphicsCommand::PhoenixV18AttachmentClear { target, .. }
            | GraphicsCommand::PhoenixV366ColorClear { target, .. } => push(*target),
            GraphicsCommand::SetVertexBuffer { resource, .. } => push(*resource),
            GraphicsCommand::SetIndexBuffer { resource, .. } => push(*resource),
            GraphicsCommand::CopyBufferRegion { dst, src, .. } => {
                push(*dst);
                push(*src);
            }
            GraphicsCommand::CopyResource { dst, src }
            | GraphicsCommand::CopyBufferToTextureMip { dst, src, .. } => {
                push(*dst);
                push(*src);
            }
            GraphicsCommand::ExecuteIndirect {
                arg_buffer,
                count_buffer,
                ..
            } => {
                push(*arg_buffer);
                if let Some((buffer, _)) = count_buffer {
                    push(*buffer);
                }
            }
            _ => {}
        }
    }

}
