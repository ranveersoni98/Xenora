    /// Normalize a local named-pipe path to the key the machine indexes.
    /// Only the local `\\.\pipe\<name>` form is modeled; remote pipes have
    /// no second machine to reach.
    fn named_pipe_key(name: &str) -> Option<String> {
        let lower = name.to_ascii_lowercase();
        let suffix = lower.strip_prefix("\\\\.\\pipe\\")?;
        if suffix.is_empty() || suffix.len() > 256 {
            return None;
        }
        Some(lower)
    }

    fn named_pipe_name(
        memory: &crate::memory::GuestMemory,
        address: u64,
        wide: bool,
    ) -> Result<Option<String>, crate::cpu::ExitReason> {
        let text = if wide {
            let units = read_wide_units(memory, address, -1)?;
            String::from_utf16(&units).ok()
        } else {
            let bytes = read_narrow_string(memory, address)?;
            String::from_utf8(bytes).ok()
        };
        Ok(text.and_then(|text| named_pipe_key(&text)))
    }

    /// `CreateNamedPipeA` creates one inbound or outbound server instance.
    /// Duplex access, multiple instances and a connected client are not
    /// modeled: those forms report honest errors instead of a false handle.
    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn create_named_pipe_a(
        context: &mut ServiceContext<'_>,
        name: u64,
        open_mode: u64,
        pipe_mode: u64,
        instances: u64,
        out_buffer: u64,
        in_buffer: u64,
        timeout: u64,
        security: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (out_buffer, in_buffer, timeout, security);
        if name == 0 {
            return context.state.fail(teb, ERROR_INVALID_PARAMETER, u64::MAX);
        }
        let Some(key) = named_pipe_name(context.memory, name, false)? else {
            return context.state.fail(teb, ERROR_INVALID_NAME, u64::MAX);
        };
        let access = open_mode & 3;
        if access == 0 || open_mode & !(3 | 0x0008_0000 | 0x4000_0000 | 0x8000_0000) != 0 {
            return context.state.fail(teb, ERROR_INVALID_PARAMETER, u64::MAX);
        }
        if access == 3 {
            return context.state.fail(teb, ERROR_NOT_SUPPORTED, u64::MAX);
        }
        if pipe_mode & !0x0f != 0 {
            return context.state.fail(teb, ERROR_INVALID_PARAMETER, u64::MAX);
        }
        if pipe_mode & 0x6 != 0 {
            return context.state.fail(teb, ERROR_NOT_SUPPORTED, u64::MAX);
        }
        if !(1..=255).contains(&instances) {
            return context.state.fail(teb, ERROR_INVALID_PARAMETER, u64::MAX);
        }
        let mut objects = context.state.objects.lock().expect("guest object state");
        if objects.named_pipes.contains_key(&key) {
            let error = if open_mode & 0x0008_0000 != 0 {
                ERROR_ACCESS_DENIED
            } else {
                // Additional instances need ConnectNamedPipe and a client
                // pool; one server instance is the documented subset.
                ERROR_NOT_SUPPORTED
            };
            return context.state.fail(teb, error, u64::MAX);
        }
        let state = std::sync::Arc::new(std::sync::Mutex::new(files::PipeState {
            write_open: access == 2,
            read_open: access == 1,
            read_mode: (pipe_mode & 0x2) as u32,
            wait_mode: (pipe_mode & 0x1) as u32,
            ..files::PipeState::default()
        }));
        let Some(handle) = objects.next_handle() else {
            return context.state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, u64::MAX);
        };
        objects.insert_handle(
            handle,
            GuestObject::Pipe {
                state,
                write: access == 2,
            },
        );
        objects.pipe_ref_add(handle);
        objects.named_pipes.insert(key, handle);
        Ok(handle)
    }

    /// `WaitNamedPipeW` answers whether a server instance with that name
    /// exists. A synchronous machine cannot wait for a future instance, so an
    /// absent name fails at once instead of sleeping.
    pub fn wait_named_pipe_w(
        context: &mut ServiceContext<'_>,
        name: u64,
        timeout: u32,
    ) -> Outcome<bool> {
        let teb = context.teb;
        let _ = timeout;
        if name == 0 {
            return context.state.fail(teb, ERROR_INVALID_PARAMETER, false);
        }
        let Some(key) = named_pipe_name(context.memory, name, true)? else {
            return context.state.fail(teb, ERROR_INVALID_NAME, false);
        };
        let objects = context.state.objects.lock().expect("guest object state");
        if objects.named_pipes.contains_key(&key) {
            Ok(true)
        } else {
            context.state.fail(teb, ERROR_FILE_NOT_FOUND, false)
        }
    }

    /// `SetNamedPipeHandleState` records the byte/message read mode and the
    /// blocking/nonblocking wait mode on a live pipe end. Client-only
    /// collection parameters are refused.
    pub fn set_named_pipe_handle_state(
        context: &mut ServiceContext<'_>,
        handle: u64,
        mode: u64,
        max_collection: u64,
        collect_timeout: u64,
    ) -> Outcome<bool> {
        let teb = context.teb;
        if max_collection != 0 || collect_timeout != 0 {
            return context.state.fail(teb, ERROR_NOT_SUPPORTED, false);
        }
        let state = {
            let objects = context.state.objects.lock().expect("guest object state");
            match objects.handles.get(&handle) {
                Some(GuestObject::Pipe { state, .. }) => Some(std::sync::Arc::clone(state)),
                _ => None,
            }
        };
        let Some(state) = state else {
            return context.state.fail(teb, ERROR_INVALID_HANDLE, false);
        };
        if mode != 0 {
            let value = context
                .memory
                .read_u32(mode)
                .map_err(ExitReason::MemoryFault)?;
            if value & !0x3 != 0 || value == 0x3 {
                return context.state.fail(teb, ERROR_INVALID_PARAMETER, false);
            }
            if value & 0x2 != 0 {
                return context.state.fail(teb, ERROR_NOT_SUPPORTED, false);
            }
            let mut pipe = state.lock().expect("pipe state");
            pipe.read_mode = value & 0x2;
            pipe.wait_mode = value & 0x1;
        }
        Ok(true)
    }

    /// Bounded non-debugged unhandled filter; registered callbacks are refused.
    pub fn unhandled_exception_filter(
        context: &mut ServiceContext<'_>,
        exception_pointers: u64,
    ) -> Outcome<u64> {
        let record = context
            .memory
            .read_u64(exception_pointers)
            .map_err(ExitReason::MemoryFault)?;
        let registers = context
            .memory
            .read_u64(
                exception_pointers
                    .checked_add(8)
                    .ok_or(ExitReason::MemoryFault(
                        crate::memory::MemoryError::Overflow,
                    ))?,
            )
            .map_err(ExitReason::MemoryFault)?;
        let mut record_bytes = [0u8; 152];
        context
            .memory
            .read_bytes(record, &mut record_bytes)
            .map_err(ExitReason::MemoryFault)?;
        let mut context_bytes = [0u8; 1232];
        context
            .memory
            .read_bytes(registers, &mut context_bytes)
            .map_err(ExitReason::MemoryFault)?;
        if context.memory.unhandled_filter != 0 {
            return Err(ExitReason::IllegalInstruction(0xfe));
        }
        // No guest debugger or host error dialog is attached. Select the
        // enclosing exception handler; this does not resume faulting code.
        Ok(1)
    }

    /// CreateFileMappingW creates a paging-file-backed mapping object.
    pub fn create_file_mapping_w(
        context: &mut ServiceContext<'_>,
        file: u64,
        attrs: u64,
        protect: u64,
        size_high: u64,
        size_low: u64,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        if name != 0 {
            return super::file_mapping::create_named_mapping203(
                context.state,
                context.memory,
                teb,
                file,
                attrs,
                protect,
                size_high,
                size_low,
                name,
                true,
            );
        }
        let _ = attrs;
        super::file_mapping::create_file_mapping_typed(
            context.state,
            teb,
            file,
            protect,
            size_high,
            size_low,
        )
    }

    /// CreateFileMappingA creates a paging-file-backed mapping object.
    pub fn create_file_mapping_a(
        context: &mut ServiceContext<'_>,
        file: u64,
        attrs: u64,
        protect: u64,
        size_high: u64,
        size_low: u64,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        if name != 0 {
            return super::file_mapping::create_named_mapping203(
                context.state,
                context.memory,
                teb,
                file,
                attrs,
                protect,
                size_high,
                size_low,
                name,
                false,
            );
        }
        let _ = attrs;
        super::file_mapping::create_file_mapping_typed(
            context.state,
            teb,
            file,
            protect,
            size_high,
            size_low,
        )
    }

    /// MapViewOfFile maps a whole-object view sharing the backing store.
    pub fn map_view_of_file(
        context: &mut ServiceContext<'_>,
        object: u64,
        access: u64,
        offset_high: u64,
        offset_low: u64,
        requested: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::file_mapping::map_view_of_file_typed(
            context.state,
            teb,
            context.memory,
            object,
            access,
            offset_high,
            offset_low,
            requested,
            0,
        )
    }

    /// MapViewOfFileEx maps a whole-object view; placed views are not modelled.
    pub fn map_view_of_file_ex(
        context: &mut ServiceContext<'_>,
        object: u64,
        access: u64,
        offset_high: u64,
        offset_low: u64,
        requested: u64,
        base_address: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::file_mapping::map_view_of_file_typed(
            context.state,
            teb,
            context.memory,
            object,
            access,
            offset_high,
            offset_low,
            requested,
            base_address,
        )
    }

    /// FlushViewOfFile copies the containing view out to its backing store.
    pub fn flush_view_of_file(
        context: &mut ServiceContext<'_>,
        base_address: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::file_mapping::flush_view_of_file_typed(
            context.state,
            teb,
            context.memory,
            base_address,
            size,
        )
    }

    /// UnmapViewOfFile copies the view out and releases its memory.
    pub fn unmap_view_of_file(context: &mut ServiceContext<'_>, base_address: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::file_mapping::unmap_view_of_file_typed(
            context.state,
            teb,
            context.memory,
            base_address,
        )
    }

    /// VirtualQueryEx answers for the current process; other processes have
    /// no live address space to query here.
    pub fn virtual_query_ex(
        context: &mut ServiceContext<'_>,
        process: u64,
        address: u64,
        information: OutPtr<48>,
        length: u64,
    ) -> Outcome<u64> {
        if process != CURRENT_PROCESS {
            let teb = context.teb;
            let error = {
                let objects = context.state.objects.lock().expect("guest object state");
                match objects.handles.get(&process) {
                    Some(GuestObject::Process | GuestObject::ChildProcess { .. }) => {
                        ERROR_NOT_SUPPORTED
                    }
                    _ => ERROR_INVALID_HANDLE,
                }
            };
            return context.state.fail(teb, error, 0);
        }
        virtual_query(context, address, information, length)
    }

    /// SwitchToThread yields the turn when another thread is ready.
    pub fn switch_to_thread(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let teb = context.teb;
        super::threads::switch_to_thread_typed(context.state, teb)
    }

    /// TlsAlloc: allocate a slot index, clearing leftovers of a recycled one.
    pub fn tls_alloc(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::synch::tls_alloc(context.state, context.memory, context.teb)
    }

    /// TlsFree: release a slot and every thread's value in it.
    pub fn tls_free(context: &mut ServiceContext<'_>, index: u32) -> Outcome<u32> {
        super::synch::tls_free(context.state, context.memory, context.teb, index)
    }

    /// TlsGetValue: the caller thread's value, clearing the last error on
    /// success so zero is distinguishable.
    pub fn tls_get_value(context: &mut ServiceContext<'_>, index: u32) -> Outcome<u64> {
        super::synch::tls_get_value(context.state, context.memory, context.teb, index)
    }

    /// TlsGetValue2: the same read, leaving the last error untouched.
    pub fn tls_get_value2(context: &mut ServiceContext<'_>, index: u32) -> Outcome<u64> {
        super::synch::tls_get_value2(context.state, context.memory, context.teb, index)
    }

    /// TlsSetValue: write the caller thread's value, zero clearing the slot.
    pub fn tls_set_value(context: &mut ServiceContext<'_>, index: u32, value: u64) -> Outcome<u32> {
        super::synch::tls_set_value(context.state, context.memory, context.teb, index, value)
    }

    /// FlsAlloc: allocate a fiber slot carrying its cleanup callback.
    pub fn fls_alloc(context: &mut ServiceContext<'_>, callback: u64) -> Outcome<u64> {
        super::synch::fls_alloc(context.state, context.teb, callback)
    }

    /// FlsGetValue: the caller thread's fiber value, clearing the last error
    /// on success.
    pub fn fls_get_value(context: &mut ServiceContext<'_>, index: u32) -> Outcome<u64> {
        super::synch::fls_get_value(context.state, context.teb, index)
    }

    /// FlsSetValue: write the caller thread's fiber value, zero clearing the
    /// slot.
    pub fn fls_set_value(context: &mut ServiceContext<'_>, index: u32, value: u64) -> Outcome<u32> {
        super::synch::fls_set_value(context.state, context.teb, index, value)
    }

    /// _Cnd_init_in_situ: initialize the caller-owned storage.
    pub fn cnd_init_in_situ(context: &mut ServiceContext<'_>, cnd: u64) -> Outcome<u64> {
        super::msvc_condition::cnd_init_in_situ_typed(context.memory, cnd)
    }

    /// _Cnd_destroy_in_situ: in-situ destruction is a no-op.
    pub fn cnd_destroy_in_situ(_context: &mut ServiceContext<'_>, _cnd: u64) -> Outcome<u64> {
        super::msvc_condition::cnd_destroy_in_situ_typed()
    }

    /// _Cnd_init: allocate and initialize the object.
    pub fn cnd_init(context: &mut ServiceContext<'_>, out: u64) -> Outcome<u64> {
        super::msvc_condition::cnd_init_typed(context.memory, out)
    }

    /// _Cnd_destroy: release the object.
    pub fn cnd_destroy(context: &mut ServiceContext<'_>, cnd: u64) -> Outcome<u64> {
        super::msvc_condition::cnd_destroy_typed(context.memory, cnd)
    }

    /// _Cnd_wait: sleep on the variable until a wake.
    pub fn cnd_wait(context: &mut ServiceContext<'_>, cnd: u64, mtx: u64) -> Outcome<u64> {
        super::msvc_condition::cnd_wait_typed(context.state, context.memory, context.teb, cnd, mtx)
    }

    /// _Cnd_timedwait: the deadline form.
    pub fn cnd_timedwait(
        context: &mut ServiceContext<'_>,
        cnd: u64,
        mtx: u64,
        target: u64,
    ) -> Outcome<u64> {
        super::msvc_condition::cnd_timedwait_typed(
            context.state,
            context.memory,
            context.teb,
            cnd,
            mtx,
            target,
        )
    }

    /// _Cnd_signal: wake one sleeper.
    pub fn cnd_signal(context: &mut ServiceContext<'_>, cnd: u64) -> Outcome<u64> {
        super::msvc_condition::cnd_signal_typed(context.state, context.memory, cnd)
    }

    /// _Cnd_broadcast: wake every sleeper.
    pub fn cnd_broadcast(context: &mut ServiceContext<'_>, cnd: u64) -> Outcome<u64> {
        super::msvc_condition::cnd_broadcast_typed(context.state, context.memory, cnd)
    }

    /// _Cnd_register_at_thread_exit: record the exit-notification triple.
    pub fn cnd_register_at_thread_exit(
        context: &mut ServiceContext<'_>,
        cnd: u64,
        mtx: u64,
        res: u64,
    ) -> Outcome<u64> {
        super::msvc_xnotify::cnd_register_at_thread_exit_typed(
            context.state,
            context.teb,
            cnd,
            mtx,
            res,
        )
    }

    /// _Cnd_unregister_at_thread_exit: drop the registrations for the mutex.
    pub fn cnd_unregister_at_thread_exit(
        context: &mut ServiceContext<'_>,
        mtx: u64,
    ) -> Outcome<u64> {
        super::msvc_xnotify::cnd_unregister_at_thread_exit_typed(context.state, mtx)
    }

    /// _Cnd_do_broadcast_at_thread_exit: drain the calling thread's registrations.
    pub fn cnd_do_broadcast_at_thread_exit(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_xnotify::cnd_do_broadcast_at_thread_exit_typed(
            context.state,
            context.memory,
            context.teb,
        )
    }
