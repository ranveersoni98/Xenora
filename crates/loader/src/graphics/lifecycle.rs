impl GraphicsContext {
    /// Destroy a guest device (`ID3D12Device` release). The device must have
    /// no live child object: command queues, command allocators, command
    /// lists, resources, descriptor heaps, root signatures or fences.
    pub fn destroy_device(&mut self, device: GraphicsHandle) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if self.frame.owns_objects_of(device) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let has_children = self.queues.values().any(|queue| queue.device == device)
            || self.fences.values().any(|fence| fence.device == device)
            || self
                .allocators
                .values()
                .any(|allocator| allocator.device == device)
            || self
                .command_lists
                .values()
                .any(|list| list.device == device)
            || self.resources.values().any(|res| res.device == device)
            || self
                .phoenix_v16_msaa
                .values()
                .any(|res| res.device == device)
            || self
                .descriptor_heaps
                .values()
                .any(|heap| heap.device == device)
            || self
                .root_signatures
                .values()
                .any(|signature| signature.device == device)
            || self
                .rdna2_pipelines
                .values()
                .any(|pipeline| pipeline.device == device);
        if has_children || self.gpu_addresses.has_device(device) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.devices.remove(&device);
        Ok(())
    }

    /// Destroy a command queue (`ID3D12CommandQueue` release). Every command
    /// list the queue submitted must already be destroyed.
    pub fn destroy_command_queue(&mut self, queue: GraphicsHandle) -> Result<(), GraphicsError> {
        let cmd_queue = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        if self.frame.pending_on(queue) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if cmd_queue
            .submitted_lists
            .iter()
            .any(|list| self.command_lists.contains_key(list))
            || !cmd_queue.in_flight.is_empty()
            || !cmd_queue.phoenix_v33_jobs.is_empty()
            || !cmd_queue.phoenix_v36_jobs.is_empty()
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.queues.remove(&queue);
        Ok(())
    }

    /// Successful submissions retired by the synchronous executor. This is a
    /// deterministic execution counter, not a GPU-fence completion signal.
    pub fn queue_retired_submissions(&self, queue: GraphicsHandle) -> Result<u64, GraphicsError> {
        self.queues
            .get(&queue)
            .map(|queue| queue.retired_submissions)
            .ok_or(GraphicsError::InvalidQueueHandle)
    }

    /// Resources attributed to a submission that has not retired. Empty after
    /// a successful submission; after a failed one it names what must not be
    /// released until the list is reset.
    pub fn queue_in_flight_resources(
        &self,
        queue: GraphicsHandle,
    ) -> Result<Vec<GraphicsHandle>, GraphicsError> {
        let queue = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        let mut resources: Vec<GraphicsHandle> = queue
            .in_flight
            .iter()
            .flat_map(|submission| submission.resources.iter().copied())
            .collect();
        resources.sort_by_key(|handle| handle.id);
        resources.dedup();
        Ok(resources)
    }

    /// Resources named by command lists this queue has submitted and that are
    /// still alive. Deduplicated and sorted by handle ID.
    pub fn queue_submitted_resources(
        &self,
        queue: GraphicsHandle,
    ) -> Result<Vec<GraphicsHandle>, GraphicsError> {
        let queue = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        let mut resources = Vec::new();
        for list in queue
            .submitted_lists
            .iter()
            .filter_map(|handle| self.command_lists.get(handle))
        {
            for command in &list.commands {
                Self::collect_command_resources(command, &mut resources);
            }
        }
        resources.sort_by_key(|handle| handle.id);
        resources.dedup();
        Ok(resources)
    }

    /// Destroy a command allocator (`ID3D12CommandAllocator` release). Every
    /// command list created from it must already be destroyed.
    pub fn destroy_command_allocator(
        &mut self,
        allocator: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        if !self.allocators.contains_key(&allocator) {
            return Err(GraphicsError::InvalidAllocatorHandle);
        }
        if self
            .command_lists
            .values()
            .any(|list| list.allocator == allocator)
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.allocators.remove(&allocator);
        Ok(())
    }

    /// Destroy a command list (`ID3D12GraphicsCommandList` release). The list
    /// must not still be recording.
    pub fn destroy_command_list(&mut self, list: GraphicsHandle) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if cmd_list.is_recording {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let in_flight = self.queues.values().any(|queue| {
            queue
                .in_flight
                .iter()
                .any(|submission| submission.list == list)
        });
        if in_flight || self.signal_failed_for(list) || self.phoenix_v36_references_list(list) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.command_lists.remove(&list);
        // The queue that submitted the list no longer holds it.
        for cmd_queue in self.queues.values_mut() {
            cmd_queue.sent_lists.remove(&list);
            cmd_queue
                .submitted_lists
                .retain(|submitted| *submitted != list);
        }
        self.reap_released_back_buffers();
        Ok(())
    }

    /// Placed buffer and typed texture views do not own guest allocations. On final
    /// release invalidate every copy, including reverse lookup records,
    /// only when no other reference can still use the storage.
    pub(crate) fn release_placed_resource(&mut self, handle: GraphicsHandle) -> Result<(), GraphicsError> {
        let refs = self.resource_references(handle);
        if refs.descriptors == 0 {
            return if self.resources.get(&handle).is_some_and(|r| r.desc.dimension == ResourceDimension::Buffer) {
                self.release_recorded_buffer(handle)
            } else {
                self.destroy_resource(handle)
            };
        }
        if refs.descriptors != refs.total()
            || !self.resources.get(&handle).is_some_and(|r|
                r.guest_backing_addr.is_some() && match r.desc.dimension {
                    ResourceDimension::Buffer => true,
                    ResourceDimension::Texture3D => tiled_view_block(r.dxgi_format).is_some(),
                    ResourceDimension::Texture1D => r.dxgi_format == 41,
                    _ => false,
                })
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let mut indices = Vec::new();
        for (&id, heap) in &mut self.descriptor_heaps {
            let mut collect = |i, view| {
                if Self::descriptor_view_resource(view) == Some(handle) {
                    indices.push(i);
                }
            };
            match &heap.slots {
                DescriptorSlots::Dense(slots) => {
                    for (i, slot) in slots.iter().enumerate() {
                        if let Some(view) = slot {
                            collect(i, *view);
                        }
                    }
                }
                DescriptorSlots::Sparse { pages, .. } => {
                    for &(i, view) in pages.iter().flat_map(|p| &p.entries) {
                        collect(i, view);
                    }
                }
            }
            for i in indices.drain(..) {
                heap.slots.set(i, None)?;
                if let Some(record) = heap.mirror_records.remove(&i) {
                    Self::mirror_index_forget(&mut self.descriptor_mirror_index, &record, id, i);
                }
                heap.revision = heap.revision.saturating_add(1);
            }
        }
        self.destroy_resource(handle)
    }

    /// The last COM owner can disappear before a closed list releases its
    /// recorded references. Keep the storage live for replay until reset or
    /// list destruction. Never defer an in-flight, mapped or viewed resource.
    pub(crate) fn release_recorded_buffer(
        &mut self,
        handle: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let refs = self.resource_references(handle);
        if refs.recorded > 0
            && refs.recorded == refs.total()
            && self.resources.contains_key(&handle)
        {
            self.released_back_buffers.push(handle);
            return Ok(());
        }
        self.destroy_resource(handle)
    }

    fn reap_released_back_buffers(&mut self) {
        let mut pending = std::mem::take(&mut self.released_back_buffers);
        pending.retain(|&handle| {
            self.resources.contains_key(&handle) && self.destroy_resource(handle).is_err()
        });
        self.released_back_buffers = pending;
    }

    /// Destroy a committed resource (`ID3D12Resource` release).
    ///
    /// A resource stays owned until every live command list that names it is
    /// destroyed or reset, every descriptor heap slot that views it is
    /// overwritten or released, and no submission still references it. A
    /// closed list that has not run yet therefore still holds its resources,
    /// exactly as it does on a real device.
    pub fn destroy_resource(&mut self, resource: GraphicsHandle) -> Result<(), GraphicsError> {
        if self.phoenix_v16_msaa.contains_key(&resource) {
            if self.resource_reference_count(resource) != 0 {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            self.phoenix_v16_msaa.remove(&resource);
            return Ok(());
        }
        if !self.resources.contains_key(&resource) {
            return Err(GraphicsError::InvalidResourceHandle);
        }
        if self.resource_reference_count(resource) != 0 {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.resources.remove(&resource);
        self.ray_structures.retain(|_, entry| entry.owner != resource);
        self.bump_range_table_version();
        self.swizzle_modes.remove(&resource);
        self.address_r8_resources.retain(|&h| h != resource);
        Ok(())
    }

    /// How a resource is referenced, split by reference kind. A closed list
    /// counts until it is reset or destroyed; a descriptor slot counts until
    /// it is overwritten or its heap is destroyed.
    pub fn resource_references(&self, resource: GraphicsHandle) -> ResourceReferences {
        let recorded = self
            .command_lists
            .values()
            .filter(|list| {
                list.commands
                    .iter()
                    .any(|command| Self::command_references_resource(command, resource))
            })
            .count();
        let descriptors = self
            .descriptor_heaps
            .values()
            .filter(|heap| {
                heap.slots.any(|slot| {
                    matches!(
                        slot,
                        Descriptor::Srv { resource: named, .. }
                            | Descriptor::StructuredBufferSrv { resource: named, .. }
                            | Descriptor::RawBufferSrv { resource: named, .. }
                            | Descriptor::R16UintBufferSrv { resource: named, .. }
                            | Descriptor::R32UintBufferSrv { resource: named, .. }
                            | Descriptor::R8UintBufferSrv { resource: named, .. }
                            | Descriptor::TypedBufferSrv { resource: named, .. }
                            | Descriptor::TypedBufferUav { resource: named, .. }
                            | Descriptor::PhoenixV17MsaaSrv { resource: named, .. }
                            | Descriptor::LargeTextureSrv { resource: named, .. }
                            | Descriptor::SharedExponentSrv { resource: named }
                            | Descriptor::R32Float1DView { resource: named, .. }
                            | Descriptor::TiledVolumeView { resource: named, .. }
                            | Descriptor::RawBufferUav { resource: named, .. }
                            | Descriptor::Cbv { resource: named, .. }
                            | Descriptor::Uav { resource: named, .. }
                        if named == resource
                    )
                })
            })
            .count();
        let mappings = usize::from(self.gpu_addresses.contains_resource(resource));
        let in_flight = self
            .queues
            .values()
            .flat_map(|queue| queue.in_flight.iter())
            .filter(|submission| submission.resources.contains(&resource))
            .count();
        ResourceReferences {
            recorded,
            descriptors,
            mappings,
            in_flight,
        }
    }

    /// Total live references to a resource across all reference kinds.
    pub fn resource_reference_count(&self, resource: GraphicsHandle) -> usize {
        self.resource_references(resource).total()
    }

    /// The bytes a resource stores, for a guest that reads back its contents.
    /// Note: a guest-backed resource bound through
    /// `bind_proven_guest_backing` has its shadow dropped (`data` empty,
    /// `shadow_len` retained), so this returns an empty slice for it
    /// until a draw re-materializes the shadow; its contents live in
    /// guest memory and are not readable through this borrow.
    pub fn resource_bytes(&self, resource: GraphicsHandle) -> Result<&[u8], GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        Ok(&res.data)
    }

    /// Owning device handle for a live resource.
    pub fn resource_device(
        &self,
        resource: GraphicsHandle,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if let Some(r) = self.phoenix_v16_msaa.get(&resource) {
            return Ok(r.device);
        }
        self.resources
            .get(&resource)
            .map(|res| res.device)
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    /// Mip level count for a live resource (1 for buffers).
    pub fn resource_mip_levels(&self, resource: GraphicsHandle) -> Result<u32, GraphicsError> {
        self.resources
            .get(&resource)
            .map(|res| u32::from(res.desc.mip_levels))
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    /// Current tracked D3D12 resource state.
    pub fn resource_state(
        &self,
        resource: GraphicsHandle,
    ) -> Result<ResourceStates, GraphicsError> {
        if let Some(r) = self.phoenix_v16_msaa.get(&resource) {
            return Ok(r.state);
        }
        self.resources
            .get(&resource)
            .map(|res| res.state)
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    /// Descriptor metadata for a live resource.
    pub fn resource_desc(&self, resource: GraphicsHandle) -> Result<ResourceDesc, GraphicsError> {
        self.resources
            .get(&resource)
            .map(|res| res.desc.clone())
            .ok_or(GraphicsError::InvalidResourceHandle)
    }
}
