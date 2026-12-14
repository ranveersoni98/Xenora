impl GraphicsContext {
    fn allocate_handle(&mut self) -> GraphicsHandle {
        let id = self.next_id;
        self.next_id += 1;
        GraphicsHandle { id, generation: 1 }
    }

    /// Create guest graphics device (`D3D12CreateDevice` / test device).
    pub fn create_device(&mut self) -> Result<GraphicsHandle, GraphicsError> {
        let handle = self.allocate_handle();
        self.devices.insert(handle, true);
        Ok(handle)
    }

    /// Create command queue (`ID3D12Device::CreateCommandQueue`).
    pub fn create_command_queue(
        &mut self,
        device: GraphicsHandle,
        list_type: CommandListType,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let handle = self.allocate_handle();
        self.queues.insert(
            handle,
            GraphicsCommandQueue {
                handle,
                device,
                list_type,
                submitted_lists: Vec::new(),
                sent_lists: Default::default(),
                failed_signal_lists: Default::default(),
                fence_waits: Vec::new(),
                pending_signals: std::collections::VecDeque::new(),
                phoenix_v33_jobs: std::collections::VecDeque::new(),
                phoenix_v33_failed: false,
                phoenix_v36_jobs: std::collections::VecDeque::new(),
                phoenix_v36_failed: false,
                in_flight: Vec::new(),
                retired_submissions: 0,
                submitted_submissions: 0,
                gpu_completed_submissions: 0,
                last_completed_ns: 0,
            },
        );
        Ok(handle)
    }

    /// Install the shared-event factory for the configured native renderer.
    /// A context cannot switch fence backends while it owns live fences.
    pub fn set_native_fence_factory(
        &mut self,
        factory: impl Fn(u64) -> Result<NativeFence, GraphicsError> + Send + Sync + 'static,
    ) -> Result<(), GraphicsError> {
        if !self.fences.is_empty() {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.native_fences = Some(Box::new(factory));
        Ok(())
    }

    /// Create a device-owned timeline fence at the supplied initial value.
    pub fn create_fence(
        &mut self,
        device: GraphicsHandle,
        initial_value: u64,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if self.fences.len() >= MAX_FENCES {
            return Err(GraphicsError::FenceLimitExceeded);
        }
        // D3D12 uses UINT64_MAX to report device removal.
        if initial_value == u64::MAX {
            return Err(GraphicsError::Unsupported("reserved fence value"));
        }
        let native = match self.backend_id {
            GraphicsBackendId::SoftwareReference => None,
            GraphicsBackendId::MetalNative => {
                let factory = self
                    .native_fences
                    .as_ref()
                    .ok_or(GraphicsError::NativeMetalRequired)?;
                Some(factory(initial_value)?)
            }
        };
        let handle = self.allocate_handle();
        self.fences.insert(
            handle,
            GraphicsFence {
                device,
                last_signal: initial_value,
                native,
                completed_ns: Some(monotonic_nanos()),
            },
        );
        Ok(handle)
    }

}
