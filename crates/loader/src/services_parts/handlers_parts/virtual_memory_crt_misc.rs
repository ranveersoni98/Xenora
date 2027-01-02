    fn virtual_error_code(error: VirtualError) -> u32 {
        match error {
            VirtualError::InvalidParameter => ERROR_INVALID_PARAMETER,
            VirtualError::InvalidAddress => ERROR_INVALID_ADDRESS,
            VirtualError::OutOfMemory => ERROR_NOT_ENOUGH_MEMORY,
        }
    }

    fn decode_virtual_protect(
        protect: u32,
        exec_error: u32,
    ) -> Result<(MemoryPermissions, bool), u32> {
        let guard = protect & PAGE_GUARD != 0;
        let base = protect & !PAGE_GUARD;
        match base {
            0x01 if !guard => Ok((MemoryPermissions::NO_ACCESS, false)),
            0x02 => Ok((MemoryPermissions::READ_ONLY, guard)),
            0x04 => Ok((MemoryPermissions::READ_WRITE, guard)),
            0x10 | 0x20 | 0x40 | 0x80 => Err(exec_error),
            _ => Err(ERROR_INVALID_PARAMETER),
        }
    }

    fn virtual_alloc_common(
        context: &mut ServiceContext<'_>,
        requested: u64,
        size: u64,
        kind: u32,
        protect: u32,
        requirements: Option<(u64, u64, u64)>,
    ) -> Outcome<u64> {
        let state = context.state;
        if size == 0 {
            return state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        // Executable allocations require guest translation cache invalidation.
        let (permissions, guard) = match decode_virtual_protect(protect, ERROR_INVALID_PARAMETER) {
            Ok(decoded) => decoded,
            Err(error) => return state.fail(context.teb, error, 0),
        };
        let result = match kind {
            MEM_RESERVE => {
                if requested != 0 && requested < USER_MIN_ADDRESS {
                    Err(VirtualError::InvalidAddress)
                } else {
                    context
                        .memory
                        .virtual_reserve(requested, size, protect, requirements)
                }
            }
            MEM_COMMIT => {
                if requirements.is_some() {
                    Err(VirtualError::InvalidParameter)
                } else {
                    context
                        .memory
                        .virtual_commit(requested, size, permissions, guard)
                }
            }
            MEM_COMMIT_RESERVE => context.memory.virtual_reserve_and_commit(
                requested,
                size,
                protect,
                permissions,
                guard,
                requirements,
            ),
            _ => return state.fail(context.teb, ERROR_INVALID_PARAMETER, 0),
        };
        match result {
            Ok(address) => Ok(address),
            Err(error) => state.fail(context.teb, virtual_error_code(error), 0),
        }
    }

    fn parse_virtual_alloc2_requirements(
        memory: &GuestMemory,
        ext_params: u64,
        param_count: u32,
    ) -> Result<Option<(u64, u64, u64)>, u32> {
        if param_count == 0 {
            return if ext_params == 0 {
                Ok(None)
            } else {
                Err(ERROR_INVALID_PARAMETER)
            };
        }
        if ext_params == 0 || param_count > 64 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let mut requirements: Option<(u64, u64, u64)> = None;
        for index in 0..u64::from(param_count) {
            let Some(entry) = index
                .checked_mul(16)
                .and_then(|off| ext_params.checked_add(off))
            else {
                return Err(ERROR_INVALID_PARAMETER);
            };
            if !memory.can_read(entry, 16) {
                return Err(ERROR_INVALID_PARAMETER);
            }
            let raw_type = memory
                .read_u64(entry)
                .map_err(|_| ERROR_INVALID_PARAMETER)?;
            let value = memory
                .read_u64(entry + 8)
                .map_err(|_| ERROR_INVALID_PARAMETER)?;
            if (raw_type >> 8) != 0 {
                return Err(ERROR_INVALID_PARAMETER);
            }
            match raw_type & 0xff {
                1 => {
                    if requirements.is_some() || value == 0 || !memory.can_read(value, 24) {
                        return Err(ERROR_INVALID_PARAMETER);
                    }
                    let lowest = memory
                        .read_u64(value)
                        .map_err(|_| ERROR_INVALID_PARAMETER)?;
                    let highest = memory
                        .read_u64(value + 8)
                        .map_err(|_| ERROR_INVALID_PARAMETER)?;
                    let alignment = memory
                        .read_u64(value + 16)
                        .map_err(|_| ERROR_INVALID_PARAMETER)?;
                    if alignment != 0
                        && (alignment < ALLOCATION_GRANULARITY || !alignment.is_power_of_two())
                    {
                        return Err(ERROR_INVALID_PARAMETER);
                    }
                    if lowest != 0 && lowest < USER_MIN_ADDRESS {
                        return Err(ERROR_INVALID_PARAMETER);
                    }
                    if highest != 0 && highest < lowest {
                        return Err(ERROR_INVALID_PARAMETER);
                    }
                    if lowest >= USER_MAX_END {
                        return Err(ERROR_INVALID_PARAMETER);
                    }
                    let clamped_highest = highest.min(USER_MAX_END - 1);
                    requirements = Some((lowest, clamped_highest, alignment));
                }
                _ => return Err(ERROR_INVALID_PARAMETER),
            }
        }
        Ok(requirements)
    }

    pub fn virtual_alloc(
        context: &mut ServiceContext<'_>,
        requested: u64,
        size: u64,
        kind: u32,
        protect: u32,
    ) -> Outcome<u64> {
        virtual_alloc_common(context, requested, size, kind, protect, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn virtual_alloc2(
        context: &mut ServiceContext<'_>,
        process: u64,
        base_address: u64,
        size: u64,
        kind: u32,
        protect: u32,
        extended_parameters: u64,
        parameter_count: u32,
    ) -> Outcome<u64> {
        if process != 0 && process != CURRENT_PROCESS {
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
        let requirements = match parse_virtual_alloc2_requirements(
            context.memory,
            extended_parameters,
            parameter_count,
        ) {
            Ok(parsed) => parsed,
            Err(error) => return context.state.fail(context.teb, error, 0),
        };
        virtual_alloc_common(context, base_address, size, kind, protect, requirements)
    }

    pub fn virtual_free(
        context: &mut ServiceContext<'_>,
        address: u64,
        size: u64,
        kind: u32,
    ) -> Outcome<bool> {
        let state = context.state;
        let result = match kind {
            0x8002 if std::env::var_os("XENORA_CXXVI_PLACEHOLDERS").is_some() => {
                let result = context.memory.cxxvi_split_placeholder(address, size);
                eprintln!(
                    "[phoenix-cxxvi] split base={:#x} size={:#x} result={:?}",
                    address, size, result
                );
                result
            }
            MEM_RELEASE => context.memory.virtual_release(address, size),
            MEM_DECOMMIT => context.memory.virtual_decommit(address, size),
            _ => return state.fail(context.teb, ERROR_INVALID_PARAMETER, false),
        };
        match result {
            Ok(()) => Ok(true),
            Err(error) => state.fail(context.teb, virtual_error_code(error), false),
        }
    }

    fn protect_value(permissions: MemoryPermissions) -> u32 {
        match (permissions.read, permissions.write, permissions.execute) {
            (false, false, false) => 0x01,
            (true, false, false) => 0x02,
            (true, true, false) => 0x04,
            (true, false, true) => 0x20,
            (true, true, true) => 0x40,
            // Xenora never creates write-only or execute-only regions.
            _ => 0,
        }
    }

    fn protection_failure<T>(
        context: &ServiceContext<'_>,
        error: ProtectionError,
        value: T,
    ) -> Outcome<T> {
        let error = match error {
            ProtectionError::Unmapped(_) => ERROR_INVALID_ADDRESS,
            ProtectionError::CrossesAllocations | ProtectionError::Overflow => {
                ERROR_INVALID_PARAMETER
            }
            ProtectionError::UnsupportedAllocation => ERROR_NOT_SUPPORTED,
        };
        context.state.fail(context.teb, error, value)
    }

    /// Change protection of committed pages, including one-shot `PAGE_GUARD`.
    /// Executable cache invalidation remains unsupported.
    pub fn virtual_protect(
        context: &mut ServiceContext<'_>,
        address: u64,
        size: u64,
        protect: u32,
        old: OutPtr<4>,
    ) -> Outcome<bool> {
        let state = context.state;
        if size == 0 || old.0 == 0 {
            return state.fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        let (permissions, guard) = match decode_virtual_protect(protect, ERROR_NOT_SUPPORTED) {
            Ok(decoded) => decoded,
            Err(error) => return state.fail(context.teb, error, false),
        };
        let Some(last) = address.checked_add(size - 1) else {
            return state.fail(context.teb, ERROR_INVALID_PARAMETER, false);
        };
        let start = address & !(PAGE_SIZE - 1);
        let Some(end) = last
            .checked_add(1)
            .and_then(|end| end.checked_next_multiple_of(PAGE_SIZE))
        else {
            return state.fail(context.teb, ERROR_INVALID_PARAMETER, false);
        };
        let (previous, previous_guard) = match context
            .memory
            .validate_committed_protection_range_with_guard(start, end)
        {
            Ok(previous) => previous,
            Err(error) => return protection_failure(context, error, false),
        };
        if !context.memory.can_write(old.0, 4) {
            return state.fail(context.teb, ERROR_INVALID_ADDRESS, false);
        }
        let previous_bits = protect_value(previous) | if previous_guard { PAGE_GUARD } else { 0 };
        // The old protection must be written before changing the pages: the
        // output variable is allowed to lie inside the range being made
        // inaccessible. Validation cannot become stale while this call owns
        // the guest memory, so the protection change cannot fail afterwards.
        if context
            .memory
            .write_bytes(old.0, &previous_bits.to_le_bytes())
            .is_err()
        {
            return state.fail(context.teb, ERROR_INVALID_ADDRESS, false);
        }
        match context
            .memory
            .protect_committed_range_with_guard(start, end, permissions, guard)
        {
            Ok(_) => {}
            Err(error) => return protection_failure(context, error, false),
        }
        Ok(true)
    }

    /// Query committed, reserved, mapped, or free virtual address ranges.
    pub fn virtual_query(
        context: &mut ServiceContext<'_>,
        address: u64,
        information: OutPtr<48>,
        length: u64,
    ) -> Outcome<u64> {
        let state = context.state;
        if length == 0 {
            return state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        let Some(region) = context.memory.query_memory(address) else {
            return state.fail(context.teb, ERROR_INVALID_ADDRESS, 0);
        };
        let take = usize::try_from(length.min(48)).unwrap_or(48);
        if !context.memory.can_write(information.0, take) {
            return state.fail(context.teb, ERROR_INVALID_ADDRESS, 0);
        }
        let mut bytes = [0u8; 48];
        bytes[0..8].copy_from_slice(&region.base.to_le_bytes());
        bytes[8..16].copy_from_slice(&region.allocation_base.to_le_bytes());
        bytes[16..20].copy_from_slice(&region.allocation_protect.to_le_bytes());
        // bytes 20..24 are PartitionId and its alignment padding; zero here.
        bytes[24..32].copy_from_slice(&region.region_size.to_le_bytes());
        bytes[32..36].copy_from_slice(&region.state.to_le_bytes());
        bytes[36..40].copy_from_slice(&region.protect.to_le_bytes());
        bytes[40..44].copy_from_slice(&region.kind.to_le_bytes());
        if context
            .memory
            .write_bytes(information.0, &bytes[..take])
            .is_err()
        {
            return state.fail(context.teb, ERROR_INVALID_ADDRESS, 0);
        }
        Ok(take as u64)
    }

    /// The guest MXCSR is not visible to a service, so results use the default
    /// rounding and raise no guest flags; the registry marks them partial.
    const DEFAULT_MXCSR: u32 = crate::cpu::Mxcsr::RESET;

    pub fn sqrt(_: &mut ServiceContext<'_>, x: Float64) -> Outcome<Float64> {
        let control = Control::from_mxcsr(DEFAULT_MXCSR);
        Ok(Float64(square_root(F64, x.0, &control).bits))
    }

    pub fn sqrtf(_: &mut ServiceContext<'_>, x: Float32) -> Outcome<Float32> {
        let control = Control::from_mxcsr(DEFAULT_MXCSR);
        let bits = square_root(F32, u64::from(x.0), &control).bits;
        Ok(Float32(bits as u32))
    }

    pub fn fabs(_: &mut ServiceContext<'_>, x: Float64) -> Outcome<Float64> {
        Ok(Float64(x.0 & !(1 << 63)))
    }

    pub fn fabsf(_: &mut ServiceContext<'_>, x: Float32) -> Outcome<Float32> {
        Ok(Float32(x.0 & !(1 << 31)))
    }

    // What a C program's startup code configures (#382). Each value is
    // recorded and returned; `crt_startup.rs` says what does not act on it.

    pub fn set_app_type(context: &mut ServiceContext<'_>, kind: i32) -> Outcome<()> {
        context.state.crt_startup().set_app_type(kind);
        Ok(())
    }

    /// The CRT process-id query reads the same identity as the Win32 one:
    /// xenora runs exactly one guest process per invocation, so the id is
    /// stable for the process lifetime.
    pub fn crt_getpid(context: &mut ServiceContext<'_>) -> Outcome<i32> {
        Ok(context.state.process_id as i32)
    }

    pub fn set_new_mode(context: &mut ServiceContext<'_>, mode: i32) -> Outcome<i32> {
        let previous = context.state.crt_startup().set_new_mode(mode);
        match previous {
            Some(previous) => Ok(previous),
            None => {
                crt::set_errno(context.memory, context.teb, crt::EINVAL)?;
                Ok(-1)
            }
        }
    }

    pub fn configure_thread_locale(context: &mut ServiceContext<'_>, request: i32) -> Outcome<i32> {
        let previous = context.state.crt_startup().configure_thread_locale(request);
        match previous {
            Some(previous) => Ok(previous),
            None => {
                crt::set_errno(context.memory, context.teb, crt::EINVAL)?;
                Ok(-1)
            }
        }
    }

    pub fn set_user_math_error(context: &mut ServiceContext<'_>, handler: u64) -> Outcome<()> {
        context.state.crt_startup().set_user_math_error(handler);
        Ok(())
    }

    // The legacy CRT's way into the same startup state (#632). `__getmainargs`
    // is how the statically linked startup of a msvcrt-linked program reaches
    // the arguments; the answers are the same table the modern configuration
    // builds, copied through the caller's pointers.

    pub fn getmainargs(
        context: &mut ServiceContext<'_>,
        argc: u64,
        argv: u64,
        envp: u64,
        dowildcard: i32,
        _start_info: u64,
    ) -> Outcome<i32> {
        if argc == 0 || argv == 0 || envp == 0 {
            crt::set_errno(context.memory, context.teb, crt::EINVAL)?;
            return Ok(-1);
        }
        let fault = crate::cpu::ExitReason::MemoryFault;
        let mut arguments = context.state.crt_arguments();
        // A nonzero `dowildcard` asks for wildcard expansion. Xenora does not
        // expand either way, as `_configure_narrow_argv` already documents:
        // the two modes build the same table.
        let mode = if dowildcard == 0 { 1 } else { 2 };
        arguments.configure(context.memory, mode)?;
        let entries = context.state.environment_block_entries();
        let mut crt_environment = context
            .state
            .crt_environment
            .lock()
            .expect("crt environment");
        arguments.initialize_environment(context.memory, &entries, &mut crt_environment)?;
        let count_address = arguments.address(context.memory, crt_arguments::Variable::Argc)?;
        let argv_address = arguments.address(context.memory, crt_arguments::Variable::Argv)?;
        let environ_address =
            arguments.address(context.memory, crt_arguments::Variable::Environ)?;
        let count = context.memory.read_u32(count_address).map_err(fault)?;
        let table = context.memory.read_u64(argv_address).map_err(fault)?;
        let environment = context.memory.read_u64(environ_address).map_err(fault)?;
        context.memory.write_u32(argc, count).map_err(fault)?;
        context.memory.write_u64(argv, table).map_err(fault)?;
        context.memory.write_u64(envp, environment).map_err(fault)?;
        Ok(0)
    }

    /// The legacy CRT's largest multibyte character in the C locale: one
    /// byte, coherent with the byte-oriented narrow conversions of the C
    /// locale documented in `crt_wide.rs`.
    pub fn mb_cur_max_legacy(_: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(1)
    }

    /// `_amsg_exit` ends the process after a runtime error. Partial: the
    /// message the CRT writes is not modelled.
    pub fn amsg_exit(context: &mut ServiceContext<'_>, code: i32) -> Outcome<()> {
        Err(crate::cpu::ExitReason::ProcessExit(
            context.state.exit_process(code as u32),
        ))
    }

    pub fn set_invalid_parameter_handler(
        context: &mut ServiceContext<'_>,
        handler: u64,
    ) -> Outcome<u64> {
        Ok(context
            .state
            .crt_startup()
            .set_invalid_parameter_handler(handler))
    }

    pub fn file_mode_pointer(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        context
            .state
            .crt_startup()
            .file_mode_address(context.memory, 0)
    }

    /// `_set_fmode` answers zero after writing the shared process `_fmode`
    /// cell. An unsupported mode keeps that cell untouched, sets `errno` to
    /// `EINVAL` and returns `EINVAL`; the invalid-parameter callback path is
    /// deliberately not modelled.
    pub fn set_file_mode(context: &mut ServiceContext<'_>, mode: i32) -> Outcome<i32> {
        match context
            .state
            .crt_startup()
            .set_file_mode(context.memory, mode)?
        {
            Some(()) => Ok(0),
            None => {
                crt::set_errno(context.memory, context.teb, crt::EINVAL)?;
                Ok(crt::EINVAL as i32)
            }
        }
    }

    pub fn commit_mode_pointer(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        context
            .state
            .crt_startup()
            .file_mode_address(context.memory, 1)
    }

    pub fn signal(context: &mut ServiceContext<'_>, signal: i32, handler: u64) -> Outcome<u64> {
        let previous = context.state.crt_startup().signal(signal, handler);
        match previous {
            Some(previous) => Ok(previous),
            None => {
                crt::set_errno(context.memory, context.teb, crt::EINVAL)?;
                // SIG_ERR is (void (*)(int))-1.
                Ok(u64::MAX)
            }
        }
    }

    pub fn set_unhandled_exception_filter(
        context: &mut ServiceContext<'_>,
        filter: u64,
    ) -> Outcome<u64> {
        // Kept with the guest memory, where the exception dispatcher that
        // calls it at the end of an unhandled search can reach it.
        Ok(std::mem::replace(
            &mut context.memory.unhandled_filter,
            filter,
        ))
    }

    // The Universal C runtime services that a C++ guest's runtime imports.
    // Their implementations are in `crt.rs` and `crt_streams.rs`.
    pub use super::crt::{_lock_file, _unlock_file, fputc, localeconv, mbrtowc, strerror, wcrtomb};

    // The C time services of package 5 of #459. `crt_clock.rs` documents
    // the UTC clock they share.
    pub fn _gmtime64(context: &mut ServiceContext<'_>, time: u64) -> Outcome<u64> {
        context
            .state
            .crt_clock()
            .break_time(context.memory, context.teb, time)
    }

    pub fn _mktime64(context: &mut ServiceContext<'_>, tm: u64) -> Outcome<u64> {
        context
            .state
            .crt_clock()
            .compose_time(context.memory, context.teb, tm)
    }

    pub fn asctime(context: &mut ServiceContext<'_>, tm: u64) -> Outcome<u64> {
        context
            .state
            .crt_clock()
            .ascii_time(context.memory, context.teb, tm)
    }

    pub fn _ctime64(context: &mut ServiceContext<'_>, time: u64) -> Outcome<u64> {
        context
            .state
            .crt_clock()
            .ascii_clock(context.memory, context.teb, time)
    }

    pub fn asctime_s(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
        tm: u64,
    ) -> Outcome<u32> {
        context
            .state
            .crt_clock()
            .ascii_time_s(context.memory, context.teb, buffer, size, tm)
            .map(|value| value as u32)
    }

    pub fn _ctime64_s(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
        time: u64,
    ) -> Outcome<u32> {
        context
            .state
            .crt_clock()
            .ascii_clock_s(context.memory, context.teb, buffer, size, time)
            .map(|value| value as u32)
    }

    pub fn strftime(
        context: &mut ServiceContext<'_>,
        out: u64,
        size: u64,
        format: u64,
        tm: u64,
    ) -> Outcome<u64> {
        context
            .state
            .crt_clock()
            .format_time(context.memory, context.teb, out, size, format, tm)
    }

    pub fn clock(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        // `clock` counts in units of CLOCKS_PER_SEC, 1000; the performance
        // count is in 100-nanosecond ticks, so ten thousand of them are
        // one of its units.
        Ok(context.state.clock.performance_count() / 10_000)
    }

    pub fn _difftime64(
        _context: &mut ServiceContext<'_>,
        time1: u64,
        time2: u64,
    ) -> Outcome<Float64> {
        Ok(Float64(
            (time1 as i64 as f64 - time2 as i64 as f64).to_bits(),
        ))
    }

    pub fn file_time_to_local_file_time(
        context: &mut ServiceContext<'_>,
        input: u64,
        output: u64,
    ) -> Outcome<u32> {
        // The machine's local time is UTC, so the conversion is the
        // identity. Failure for an unrepresentable time cannot occur.
        let time = context.memory.read_u64(input).map_err(crt_streams::fault)?;
        context
            .memory
            .write_u64(output, time)
            .map_err(crt_streams::fault)?;
        Ok(1)
    }

    // The wide-character conversions and classification of package 6 of
    // #459. `crt_wide.rs` documents the C locale's identity encoding they
    // convert in.
    pub fn mbtowc(
        context: &mut ServiceContext<'_>,
        wide: u64,
        text: u64,
        count: u64,
    ) -> Outcome<i32> {
        crt_wide::multibyte_to_wide(context.memory, context.teb, wide, text, count)
            .map(|value| value as i32)
    }

    pub fn wctomb(context: &mut ServiceContext<'_>, text: u64, wide: u32) -> Outcome<i32> {
        crt_wide::wide_to_multibyte(context.memory, context.teb, text, u64::from(wide))
            .map(|value| value as i32)
    }

    pub fn mblen(context: &mut ServiceContext<'_>, text: u64, count: u64) -> Outcome<i32> {
        crt_wide::multibyte_length(context.memory, context.teb, text, count)
            .map(|value| value as i32)
    }

    pub fn mbstowcs(
        context: &mut ServiceContext<'_>,
        wide: u64,
        text: u64,
        count: u64,
    ) -> Outcome<u64> {
        crt_wide::multibyte_string_to_wide(context.memory, context.teb, wide, text, count)
    }

    pub fn wcstombs(
        context: &mut ServiceContext<'_>,
        text: u64,
        wide: u64,
        count: u64,
    ) -> Outcome<u64> {
        crt_wide::wide_string_to_multibyte(context.memory, context.teb, text, wide, count)
    }

    pub fn mbsrtowcs(
        context: &mut ServiceContext<'_>,
        wide: u64,
        source: u64,
        count: u64,
        _state: u64,
    ) -> Outcome<u64> {
        crt_wide::mbsrtowcs(context.memory, context.teb, wide, source, count)
    }

    pub fn wcsrtombs(
        context: &mut ServiceContext<'_>,
        text: u64,
        source: u64,
        count: u64,
        _state: u64,
    ) -> Outcome<u64> {
        crt_wide::wcsrtombs(context.memory, context.teb, text, source, count)
    }

    pub fn iswalpha(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<i32> {
        crt_wide::iswalpha(context.memory, context.teb, u64::from(wide)).map(|value| value as i32)
    }

    pub fn iswdigit(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<i32> {
        crt_wide::iswdigit(context.memory, context.teb, u64::from(wide)).map(|value| value as i32)
    }

    pub fn iswalnum(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<i32> {
        crt_wide::iswalnum(context.memory, context.teb, u64::from(wide)).map(|value| value as i32)
    }

    pub fn iswlower(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<i32> {
        crt_wide::iswlower(context.memory, context.teb, u64::from(wide)).map(|value| value as i32)
    }

    pub fn iswupper(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<i32> {
        crt_wide::iswupper(context.memory, context.teb, u64::from(wide)).map(|value| value as i32)
    }

    pub fn iswspace(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<i32> {
        crt_wide::iswspace(context.memory, context.teb, u64::from(wide)).map(|value| value as i32)
    }

    pub fn towlower(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<u32> {
        crt_wide::towlower(context.memory, context.teb, u64::from(wide)).map(|value| value as u32)
    }

    pub fn towupper(context: &mut ServiceContext<'_>, wide: u32) -> Outcome<u32> {
        crt_wide::towupper(context.memory, context.teb, u64::from(wide)).map(|value| value as u32)
    }

    pub fn iswctype(context: &mut ServiceContext<'_>, wide: u32, mask: u32) -> Outcome<i32> {
        crt_wide::iswctype(
            context.memory,
            context.teb,
            u64::from(wide),
            u64::from(mask),
        )
        .map(|value| value as i32)
    }

    pub fn wcsncat(
        context: &mut ServiceContext<'_>,
        start: u64,
        end: u64,
        count: u64,
    ) -> Outcome<u64> {
        crt_wide::wcsncat(context.memory, context.teb, start, end, count)
    }

    // The narrow ctype.h of the C locale, `atoi` and `atof` (#459 measured
    // gap): `crt_ctype.rs` documents the honest edges.
    pub fn isalpha(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isalpha(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isdigit(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isdigit(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isalnum(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isalnum(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn islower(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::islower(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isupper(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isupper(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isspace(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isspace(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn ispunct(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::ispunct(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn iscntrl(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::iscntrl(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isprint(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isprint(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isgraph(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isgraph(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isblank(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isblank(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn isxdigit(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::isxdigit(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn tolower(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::tolower(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn toupper(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        crt_ctype::toupper(context.memory, context.teb, character as u32 as u64)
            .map(|value| value as i32)
    }

    pub fn atoi(context: &mut ServiceContext<'_>, text: u64) -> Outcome<i32> {
        crt_ctype::atoi(context.memory, context.teb, text).map(|value| value as u32 as i32)
    }

    pub fn atof(context: &mut ServiceContext<'_>, text: u64) -> Outcome<Float64> {
        crt_ctype::atof(context.memory, context.teb, text).map(Float64)
    }

    pub fn wcscpy(context: &mut ServiceContext<'_>, start: u64, end: u64) -> Outcome<u64> {
        crt_wide::wcscpy(context.memory, start, end)
    }

    pub fn _wcsnicmp(
        context: &mut ServiceContext<'_>,
        first: u64,
        second: u64,
        count: u64,
    ) -> Outcome<i32> {
        match crt_wide::wcsnicmp(context.memory, first, second, count) {
            Ok(value) => Ok(value as u32 as i32),
            Err(reason) => Err(reason),
        }
    }

    /// `_strdup` is the narrow form of `_wcsdup`: a copy of the string the
    /// CRT heap owns, as the CRT hands out.
    pub fn _strdup(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        let mut bytes = Vec::new();
        let mut at = text;
        loop {
            let byte = context
                .memory
                .read_u8(at)
                .map_err(ExitReason::MemoryFault)?;
            bytes.push(byte);
            if byte == 0 {
                break;
            }
            at = at.checked_add(1).ok_or(ExitReason::MemoryFault(
                crate::memory::MemoryError::Overflow,
            ))?;
            if bytes.len() > 65_536 {
                return Ok(0);
            }
        }
        let copy = context
            .memory
            .map_heap_allocation(crate::memory::PROCESS_HEAP, bytes.len())
            .map_err(ExitReason::MemoryFault)?;
        context
            .memory
            .write_bytes(copy, &bytes)
            .map_err(ExitReason::MemoryFault)?;
        Ok(copy)
    }

    pub fn _wcsdup(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        crt_wide::wcsdup(context.memory, context.teb, text)
    }

    // The rest of math.h (#468); `crt_math.rs` says which are exact.
    pub use super::crt_math::{
        acos, acosf, asin, asinf, atan, atan2, atan2f, atanf, cbrt, cbrtf, ceil, ceilf, copysign,
        cos, cosf, cosh, dtest, erf, erff, exp, exp2, exp2f, expf, expm1, fdim, fdsign, fdtest, isnan,
        floor, floorf, fmax, fmin, fmod, fmodf, frexp, hypot, ldexp, llround, log, log1p, log2,
        log2f, log10, log10f, logf, lround, lroundf, modf, modff, nearbyint, nextafterf,
        nexttowardf, pow, powf, remainder, remainderf, rint, round, roundf, sin, sinf, sinh, sinhf,
        tan, tanf, tanh, tgamma, trunc,
    };
