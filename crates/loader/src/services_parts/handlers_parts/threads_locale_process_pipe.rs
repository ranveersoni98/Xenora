    /// _Thrd_start: launch the guest thread with the documented handoff.
    pub fn thrd_start(
        context: &mut ServiceContext<'_>,
        out: u64,
        function: u64,
        argument: u64,
    ) -> Outcome<u64> {
        super::msvc_thread::thrd_start_typed(
            context.state,
            context.memory,
            context.teb,
            out,
            function,
            argument,
        )
    }

    /// _Thrd_join: wait for the thread and collect its exit code.
    pub fn thrd_join(context: &mut ServiceContext<'_>, descriptor: u64, out: u64) -> Outcome<u64> {
        super::msvc_thread::thrd_join_typed(
            context.state,
            context.memory,
            context.teb,
            descriptor,
            out,
        )
    }

    /// _Thrd_detach: close the waitable handle without joining.
    pub fn thrd_detach(context: &mut ServiceContext<'_>, descriptor: u64) -> Outcome<u64> {
        super::msvc_thread::thrd_detach_typed(context.state, context.memory, descriptor)
    }

    /// _Thrd_exit: record the exit code and unwind the guest thread.
    pub fn thrd_exit(context: &mut ServiceContext<'_>, code: u32) -> Outcome<u64> {
        super::msvc_thread::thrd_exit_typed(context.state, context.teb, code)
    }

    /// _Thrd_equal: the documented thread-identity comparison.
    pub fn thrd_equal(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<u64> {
        super::msvc_thread::thrd_equal_typed(context.memory, left, right)
    }

    /// _Thrd_current: write the calling thread's descriptor.
    pub fn thrd_current(context: &mut ServiceContext<'_>, out: u64) -> Outcome<u64> {
        super::msvc_thread::thrd_current_typed(context.state, context.memory, context.teb, out)
    }

    /// _Thrd_id: the calling thread's identifier.
    pub fn thrd_id(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_thread::thrd_id_typed(context.state, context.teb)
    }

    /// _Thrd_yield: offer the turn when another thread is ready.
    pub fn thrd_yield(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_thread::thrd_yield_typed(context.state, context.teb)
    }

    /// _Thrd_sleep: park the calling thread for the requested duration.
    /// Sleep semantics (audited against the the Wine reference launcher pacing lesson): a
    /// timed duration parks in `sleep_thread` with no yield on entry —
    /// a yield before the timed wait depressed the reference mixer's
    /// pacing — and only a zero duration yields the guest turn there.
    /// No host `sched_yield` is involved on either path.
    pub fn thrd_sleep(context: &mut ServiceContext<'_>, duration: u64) -> Outcome<u64> {
        super::msvc_thread::thrd_sleep_typed(context.state, context.memory, context.teb, duration)
    }

    /// _Thrd_abort: terminate the process with the documented abort status.
    pub fn thrd_abort(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_thread::thrd_abort_typed(context.state)
    }

    /// _Thrd_hardware_concurrency: the documented processor-count answer.
    pub fn thrd_hardware_concurrency(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_thread::thrd_hardware_concurrency_typed(context.state)
    }

    /// `_cwait`: collect a `_P_NOWAIT` child exactly once, CRT argument order
    /// (status pointer first, handle second).
    pub fn cwait(
        context: &mut ServiceContext<'_>,
        status: u64,
        handle: u64,
        _action: u32,
    ) -> Outcome<u64> {
        super::crt::cwait_collect(context.state, context.memory, context.teb, status, handle)
    }

    /// `waitpid`: the POSIX-order spelling of the same collection, handle
    /// first, as the legacy CRT exposes it.
    pub fn waitpid(
        context: &mut ServiceContext<'_>,
        handle: u64,
        status: u64,
        _options: u32,
    ) -> Outcome<u64> {
        super::crt::cwait_collect(context.state, context.memory, context.teb, status, handle)
    }

    // The Itanium C++ ABI guard protocol lives in `services/cxx_abi.rs`.
    pub(crate) use super::cxx_abi::{cxx_guard_abort, cxx_guard_acquire, cxx_guard_release};

    /// GetDateFormatEx: the date in the caller's picture or the numeric short
    /// default, returning the required length in UTF-16 units.
    pub fn get_date_format_ex(
        context: &mut ServiceContext<'_>,
        locale: u64,
        flags: u32,
        time: u64,
        picture: u64,
        buffer: u64,
        capacity: u32,
    ) -> Outcome<u32> {
        super::datetime::get_date_format_ex(
            context.state,
            context.memory,
            context.teb,
            locale,
            flags,
            time,
            picture,
            buffer,
            capacity,
        )
    }

    /// GetTimeFormatEx: the time-of-day twin of the same contract.
    pub fn get_time_format_ex(
        context: &mut ServiceContext<'_>,
        locale: u64,
        flags: u32,
        time: u64,
        picture: u64,
        buffer: u64,
        capacity: u32,
    ) -> Outcome<u32> {
        super::datetime::get_time_format_ex(
            context.state,
            context.memory,
            context.teb,
            locale,
            flags,
            time,
            picture,
            buffer,
            capacity,
        )
    }

    /// WaitOnAddress: TRUE once the address no longer holds the compared
    /// value; FALSE with the last error when the wait expires or never starts.
    pub fn wait_on_address(
        context: &mut ServiceContext<'_>,
        address: u64,
        compare: u64,
        size: u64,
        timeout: u32,
    ) -> Outcome<bool> {
        super::synch::wait_on_address(
            context.state,
            context.memory,
            context.teb,
            address,
            compare,
            size,
            timeout,
        )
    }

    /// WakeByAddressSingle: wake one wait parked on the address.
    pub fn wake_by_address_single(context: &mut ServiceContext<'_>, address: u64) -> Outcome<()> {
        super::synch::wake_by_address(context.state, address, false);
        Ok(())
    }

    /// WakeByAddressAll: wake every wait parked on the address.
    pub fn wake_by_address_all(context: &mut ServiceContext<'_>, address: u64) -> Outcome<()> {
        super::synch::wake_by_address(context.state, address, true);
        Ok(())
    }

    /// `_spawnve`: run the program's own image synchronously as the child,
    /// narrow command line. Returns the child status or -1 with `errno`.
    pub fn spawnve(
        context: &mut ServiceContext<'_>,
        mode: i32,
        path: u64,
        argv: u64,
        envp: u64,
    ) -> Outcome<u64> {
        super::crt::spawnve(
            context.state,
            context.memory,
            context.teb,
            mode,
            path,
            argv,
            envp,
            false,
        )
    }

    /// `_wspawnve`: the wide-character spelling of the same contract.
    pub fn wspawnve(
        context: &mut ServiceContext<'_>,
        mode: i32,
        path: u64,
        argv: u64,
        envp: u64,
    ) -> Outcome<u64> {
        super::crt::spawnve(
            context.state,
            context.memory,
            context.teb,
            mode,
            path,
            argv,
            envp,
            true,
        )
    }

    /// LocaleNameToLCID: the locale identifier of the wide-string name, or the
    /// one modeled user-default locale when the name is null.
    pub fn locale_name_to_lcid(
        context: &mut ServiceContext<'_>,
        name: u64,
        _flags: u32,
    ) -> Outcome<u32> {
        super::sysinfo::locale_name_to_lcid_service(context.memory, name)
    }

    /// GetUserDefaultGeoName: the two-letter geo name of the modeled region.
    pub fn get_user_default_geo_name(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        count: i32,
    ) -> Outcome<i32> {
        super::sysinfo::get_user_default_geo_name(context.memory, buffer, count)
    }

    // Data-export providers for the legacy CRT variables a msvcrt.dll-linked
    // image imports as data (#643). Each cell is the one the modern accessors
    // maintain, so the legacy data view and the function view cannot
    // disagree. `__initenv` shares the `_environ` cell: the environment never
    // changes here, which keeps the two identical, as they start on Windows.
    // `_timezone` stays zero with the documented UTC clock.
    fn crt_variable(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        variable: super::crt_arguments::Variable,
    ) -> Result<u64, MemoryError> {
        cell_memory(state.crt_arguments().address(memory, variable))
    }

    pub fn argc_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        crt_variable(state, memory, super::crt_arguments::Variable::Argc)
    }

    pub fn argv_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        crt_variable(state, memory, super::crt_arguments::Variable::Argv)
    }

    pub fn environ_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        crt_variable(state, memory, super::crt_arguments::Variable::Environ)
    }

    pub fn fmode_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        cell_memory(state.crt_startup().file_mode_address(memory, 0))
    }

    pub fn commode_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        cell_memory(state.crt_startup().file_mode_address(memory, 1))
    }

    pub fn timezone_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        cell_memory(state.crt_startup().timezone_address(memory))
    }

    /// XAudio2Create: creates the engine a guest mixes through.
    pub fn xaudio2_create(
        context: &mut ServiceContext<'_>,
        ppv: u64,
        flags: u32,
        processor: u32,
    ) -> Outcome<i32> {
        let result =
            super::xaudio2::create_engine(context.state, context.memory, ppv, flags, processor, 0);
        Ok(result as i32)
    }

    /// XAudio2CreateWithVersionInfo: the same call with the version of the
    /// operating system the guest built for.
    pub fn xaudio2_create_with_version_info(
        context: &mut ServiceContext<'_>,
        ppv: u64,
        flags: u32,
        processor: u32,
        version: u32,
    ) -> Outcome<i32> {
        let result = super::xaudio2::create_engine(
            context.state,
            context.memory,
            ppv,
            flags,
            processor,
            version,
        );
        Ok(result as i32)
    }

    pub fn set_process_priority_boost(
        context: &mut ServiceContext<'_>,
        process: u64,
        disable: bool,
    ) -> Outcome<bool> {
        if !context.state.is_current_process(context.teb, process) {
            return Ok(false);
        }
        context
            .state
            .priority_boost_disabled
            .store(disable, Ordering::SeqCst);
        Ok(true)
    }

    pub fn get_process_priority_boost(
        context: &mut ServiceContext<'_>,
        process: u64,
        disabled: OutPtr<4>,
    ) -> Outcome<bool> {
        if !context.state.is_current_process(context.teb, process) {
            return Ok(false);
        }
        let value = u32::from(context.state.priority_boost_disabled());
        if disabled.store(context.memory, value.to_le_bytes()).is_err() {
            return context.state.fail(context.teb, ERROR_NOACCESS, false);
        }
        Ok(true)
    }

    pub fn get_current_process(_: &mut ServiceContext<'_>) -> Outcome<u64> {
        Ok(CURRENT_PROCESS)
    }

    pub fn get_process_id(context: &mut ServiceContext<'_>, process: u64) -> Outcome<u32> {
        if context.state.is_current_process(context.teb, process) {
            return Ok(context.state.process_id);
        }
        let objects = context.state.objects.lock().expect("guest object state");
        match objects.handles.get(&process) {
            Some(GuestObject::ChildProcess(child)) => Ok(child.id),
            _ => Ok(0),
        }
    }

    pub fn get_current_thread(_: &mut ServiceContext<'_>) -> Outcome<u64> {
        Ok(CURRENT_THREAD)
    }

    pub fn get_current_process_id(context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(context.state.process_id)
    }

    pub fn get_current_thread_id(context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(context.state.thread_id_at(context.teb, context.memory))
    }

    pub fn open_thread(
        context: &mut ServiceContext<'_>,
        access: u32,
        inherit: bool,
        id: u32,
    ) -> Outcome<u64> {
        let state = context.state;
        let worker = state.worker_object(id);
        let main = id == state.thread_id && state.main_thread_alive();
        if !main && worker.is_none() {
            return state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        let supported = THREAD_SUPPORTED_RIGHTS
            | if worker.is_some() {
                threads::WORKER_RIGHTS
            } else {
                0
            };
        if inherit {
            return state.fail(context.teb, ERROR_NOT_SUPPORTED, 0);
        }
        // Mixed access (e.g. THREAD_ALL_ACCESS) grants the supported
        // subset instead of failing outright: on Windows the caller
        // holds the rights, and guest code caches the returned handle
        // as a per-thread identity token (OpenThread(self) with
        // ALL_ACCESS on the loader/event-bus path) -- a hard failure
        // collapses that token to 0 on every thread. A request with
        // NO supported bits still fails below (pinned behavior).
        let granted = access & supported;
        if granted == 0 && access != 0 {
            return state.fail(context.teb, ERROR_NOT_SUPPORTED, 0);
        }
        let mut thread = state.objects.lock().expect("guest object state");
        let Some(handle) = thread.next_handle() else {
            return state.fail(context.teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        let object = match worker {
            Some(state) => GuestObject::Waitable {
                state,
                access: granted,
            },
            None => GuestObject::Thread(granted),
        };
        thread.insert_handle(handle, object);
        Ok(handle)
    }

    pub fn get_thread_priority(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<i32> {
        // Pinned loader policy: the pseudo-handle's priority is the main
        // thread's, so a worker calling through it is refused rather than
        // reading or changing the main thread's value (see the
        // duplicated-own-pseudo-handle test in runtime_threads.rs). Real
        // handles are per-thread below: a worker handle read from any
        // thread, and the main thread's OpenThread handle, each report
        // their own thread's stored priority.
        if handle == CURRENT_THREAD && context.state.current_worker(context.teb).is_some() {
            return context.state.fail(
                context.teb,
                ERROR_NOT_SUPPORTED,
                THREAD_PRIORITY_ERROR_RETURN as i32,
            );
        }
        let state = context.state;
        let thread = state.objects.lock().expect("guest object state");
        let key = match thread.priority_thread(handle, state.thread_id, THREAD_QUERY_RIGHTS) {
            Ok(key) => key,
            Err(error) => {
                return state.fail(context.teb, error, THREAD_PRIORITY_ERROR_RETURN as i32);
            }
        };
        Ok(thread.thread_priorities.get(&key).copied().unwrap_or(0))
    }

    pub fn set_thread_priority(
        context: &mut ServiceContext<'_>,
        handle: u64,
        priority: i32,
    ) -> Outcome<bool> {
        // Pinned loader policy, as in `get_thread_priority`: a worker
        // using the pseudo-handle must not change the main thread's
        // priority. A real handle (CreateThread's `THREAD_ALL_ACCESS`
        // waitable, an OpenThread/DuplicateHandle handle carrying
        // `THREAD_SET_RIGHTS` = THREAD_SET_INFORMATION 0x20 |
        // THREAD_SET_LIMITED_INFORMATION 0x400) sets that thread's own
        // stored priority - the value is recorded, never scheduled on.
        // Host-side the priority maps to no QoS at all
        // (`tasks::guest_thread_priority_host_qos` returns `None` for
        // every admitted value): the reference sets no thread QoS and the
        // cooperative scheduler does not weight its ready queue by guest
        // priority, so the host thread's QoS is left as it was. The
        // guest-visible value GetThreadPriority returns is the recorded
        // priority either way.
        if handle == CURRENT_THREAD && context.state.current_worker(context.teb).is_some() {
            return context.state.fail(context.teb, ERROR_NOT_SUPPORTED, false);
        }
        let state = context.state;
        let mut thread = state.objects.lock().expect("guest object state");
        let key = match thread.priority_thread(handle, state.thread_id, THREAD_SET_RIGHTS) {
            Ok(key) => key,
            Err(error) => return state.fail(context.teb, error, false),
        };
        if matches!(priority, 0x0001_0000 | 0x0002_0000) {
            return state.fail(context.teb, ERROR_NOT_SUPPORTED, false);
        }
        if !matches!(priority, -15 | -2..=2 | 15) {
            return state.fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        thread.thread_priorities.insert(key, priority);
        drop(thread);
        if let Some(qos) = crate::tasks::guest_thread_priority_host_qos(priority) {
            crate::tasks::apply_host_qos(qos);
        }
        Ok(true)
    }

    /// `CreatePipe`. The security attributes are meaningless inside the
    /// guest — there is no other process to inherit to — and the size hint
    /// is a hint. Both ends answer together, or neither does.
    pub fn create_pipe(
        context: &mut ServiceContext<'_>,
        read_end: u64,
        write_end: u64,
        attributes: u64,
        size: u32,
    ) -> Outcome<bool> {
        let _ = size;
        if attributes != 0 {
            // The security attributes a pipe creator passes are almost always
            // the inheritance-only shape - busybox's popen machinery always
            // passes exactly that. The security descriptor is the only part
            // the synthetic machine cannot honor: access control does not
            // exist in a world of one machine. Inheritance itself needs no
            // modeling - handles are machine-wide here, so every child names
            // them either way.
            let descriptor_address = attributes
                .checked_add(8)
                .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
            let descriptor = context
                .memory
                .read_u64(descriptor_address)
                .map_err(ExitReason::MemoryFault)?;
            if descriptor != 0 {
                return context.state.fail(context.teb, ERROR_NOT_SUPPORTED, false);
            }
        }
        if read_end == 0 || write_end == 0 {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        if context.memory.check_write(read_end, 8).is_err()
            || context.memory.check_write(write_end, 8).is_err()
        {
            return context.state.fail(context.teb, ERROR_NOACCESS, false);
        }
        let state_shared = std::sync::Arc::new(std::sync::Mutex::new(files::PipeState {
            write_open: true,
            read_open: true,
            ..files::PipeState::default()
        }));
        let mut objects = context.state.objects.lock().expect("guest object state");
        let Some(read_value) = objects.next_handle() else {
            return context
                .state
                .fail(context.teb, ERROR_NOT_ENOUGH_MEMORY, false);
        };
        objects.insert_handle(
            read_value,
            GuestObject::Pipe {
                state: std::sync::Arc::clone(&state_shared),
                write: false,
            },
        );
        let Some(write_value) = objects.next_handle() else {
            objects.handles.remove(&read_value);
            return context
                .state
                .fail(context.teb, ERROR_NOT_ENOUGH_MEMORY, false);
        };
        objects.insert_handle(
            write_value,
            GuestObject::Pipe {
                state: state_shared,
                write: true,
            },
        );
        objects.pipe_ref_add(read_value);
        objects.pipe_ref_add(write_value);
        drop(objects);
        context
            .memory
            .write_u64(read_end, read_value)
            .map_err(ExitReason::MemoryFault)?;
        context
            .memory
            .write_u64(write_end, write_value)
            .map_err(ExitReason::MemoryFault)?;
        Ok(true)
    }

    pub fn close_handle(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<bool> {
        if context
            .state
            .tokens208
            .lock()
            .expect("guest tokens")
            .close(handle)
        {
            return Ok(true);
        }
        let mut objects = context.state.objects.lock().expect("guest object state");
        if let Some((owner, _)) = objects.power_requests200.get(&handle) {
            if *owner != context.state.process_id {
                return context.state.fail(context.teb, ERROR_INVALID_HANDLE, false);
            }
            objects.power_requests200.remove(&handle);
            return Ok(true);
        }
        if matches!(objects.handles.get(&handle), Some(GuestObject::Search(_))) {
            return context.state.fail(context.teb, ERROR_INVALID_HANDLE, false);
        }
        let removed = if matches!(objects.handles.get(&handle), Some(GuestObject::Pipe { .. })) {
            objects.close_pipe_handle(handle)
        } else {
            objects.handles.remove(&handle)
        };
        if let Some(GuestObject::File(file)) = &removed
            && let Some(ranges) = objects.locks.get_mut(&file.path)
        {
            ranges.retain(|&(owner, ..)| owner != handle);
            if ranges.is_empty() {
                objects.locks.remove(&file.path);
            }
        }
        let closed = matches!(handle, CURRENT_PROCESS | CURRENT_THREAD) || removed.is_some();
        if closed {
            Ok(true)
        } else {
            context.state.fail(context.teb, ERROR_INVALID_HANDLE, false)
        }
    }

    pub fn get_system_time_as_file_time(
        context: &mut ServiceContext<'_>,
        time: OutPtr<8>,
    ) -> Outcome<()> {
        let now = context.state.clock.now_filetime();
        time.store(context.memory, now.to_le_bytes())
            .map_err(ExitReason::MemoryFault)
    }

    // Streams, files and formatted output (#400, #402). `crt_streams.rs` and
    // `crt_files.rs` hold the rules; a failure that has an errno value sets it
    // here. The stream state is always locked before the object state.

    fn or_errno<T>(
        context: &mut ServiceContext<'_>,
        outcome: crt_streams::Outcome<T>,
    ) -> Outcome<T> {
        match outcome? {
            Ok(value) => Ok(value),
            Err(crt_streams::Failed(value, errno)) => {
                crt::set_errno(context.memory, context.teb, errno)?;
                Ok(value)
            }
        }
    }
