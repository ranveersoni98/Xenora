    /// __std_atomic_wait_get_deadline: the uptime deadline for a relative timeout.
    pub fn atomic_wait_get_deadline(
        context: &mut ServiceContext<'_>,
        timeout: u64,
    ) -> Outcome<u64> {
        super::msvc_stl::atomic_wait_get_deadline_typed(context.state, timeout)
    }

    /// __std_atomic_wait_get_remaining_timeout: remaining milliseconds to a deadline.
    pub fn atomic_wait_get_remaining_timeout(
        context: &mut ServiceContext<'_>,
        deadline: u64,
    ) -> Outcome<u64> {
        super::msvc_stl::atomic_wait_get_remaining_timeout_typed(context.state, deadline)
    }

    /// ios_base constructor.
    pub fn ios_base_ctor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::ios_base_ctor_typed(context.state, context.memory, object)
    }

    /// basic_ios constructor, narrow and wide spellings.
    pub fn basic_ios_ctor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_ios_ctor_typed(context.state, context.memory, object)
    }

    /// basic_ios::init, binding the stream buffer.
    pub fn basic_ios_init(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
        noinit: u64,
    ) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_ios_init_typed(
            context.state,
            context.memory,
            object,
            buffer,
            noinit,
        )
    }

    /// ios_base destructor, releasing the sparse storage nodes.
    pub fn ios_base_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::ios_base_dtor_typed(context.state, context.memory, object)
    }

    /// basic_ios destructor, narrow and wide spellings.
    pub fn basic_ios_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_ios_dtor_typed(context.state, context.memory, object)
    }

    /// basic_istream constructor.
    pub fn basic_istream_ctor(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
        noinit: u64,
        vbase: u64,
    ) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_istream_ctor_typed(
            context.state,
            context.memory,
            object,
            buffer,
            noinit,
            vbase,
        )
    }

    /// basic_istream destructor.
    pub fn basic_istream_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_istream_dtor_typed(context.state, context.memory, object)
    }

    /// basic_istream virtual-base destructor.
    pub fn basic_istream_vbase_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_istream_vbase_dtor_typed(
            context.state,
            context.memory,
            object,
        )
    }

    /// basic_iostream constructor, narrow spelling.
    pub fn basic_iostream_ctor(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
        most_derived: u64,
    ) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_iostream_ctor_typed(
            context.state,
            context.memory,
            object,
            buffer,
            most_derived,
        )
    }

    /// basic_iostream constructor, wide spelling.
    pub fn wide_basic_iostream_ctor(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
        most_derived: u64,
    ) -> Outcome<u64> {
        super::msvc_ios_lifecycle::wide_basic_iostream_ctor_typed(
            context.state,
            context.memory,
            object,
            buffer,
            most_derived,
        )
    }

    /// basic_iostream destructor, narrow and wide spellings.
    pub fn basic_iostream_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::basic_iostream_dtor_typed(context.state, context.memory, object)
    }

    /// Wide basic_iostream destructor: optional compiler-adjusted base ABI.
    pub fn wide_basic_iostream_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::wide_basic_iostream_dtor_typed(
            context.state,
            context.memory,
            object,
        )
    }

    /// rdbuf query.
    pub fn ios_rdbuf_get(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_ios_lifecycle::rdbuf_get_typed(context.state, context.memory, object)
    }

    /// rdbuf replacement.
    pub fn ios_rdbuf_set(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
    ) -> Outcome<u64> {
        super::msvc_ios_lifecycle::rdbuf_set_typed(context.state, context.memory, object, buffer)
    }

    /// set_rdbuf overwrite.
    pub fn ios_set_rdbuf(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
    ) -> Outcome<u64> {
        super::msvc_ios_lifecycle::set_rdbuf_typed(context.state, context.memory, object, buffer)
    }

    /// strtol parses the integer and reports through errno.
    pub fn crt_strtol(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_strtol(context.memory, teb, text, end, radix)
    }

    /// strtoul parses the integer and reports through errno.
    pub fn crt_strtoul(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_strtoul(context.memory, teb, text, end, radix)
    }

    /// wcstol parses the integer and reports through errno.
    pub fn crt_wcstol(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_wcstol(context.memory, teb, text, end, radix)
    }

    /// wcstoul parses the integer and reports through errno.
    pub fn crt_wcstoul(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_wcstoul(context.memory, teb, text, end, radix)
    }

    /// strtoll parses the integer and reports through errno.
    pub fn crt_strtoll(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_strtoll(context.memory, teb, text, end, radix)
    }

    /// strtoull parses the integer and reports through errno.
    pub fn crt_strtoull(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_strtoull(context.memory, teb, text, end, radix)
    }

    /// wcstoll parses the integer and reports through errno.
    pub fn crt_wcstoll(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_wcstoll(context.memory, teb, text, end, radix)
    }

    /// wcstoull parses the integer and reports through errno.
    pub fn crt_wcstoull(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_wcstoull(context.memory, teb, text, end, radix)
    }

    /// _strtoi64 parses the integer and reports through errno.
    pub fn crt_strtoi64(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_strtoi64(context.memory, teb, text, end, radix)
    }

    /// _strtoui64 parses the integer and reports through errno.
    pub fn crt_strtoui64(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_strtoui64(context.memory, teb, text, end, radix)
    }

    /// _wcstoi64 parses the integer and reports through errno.
    pub fn crt_wcstoi64(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_wcstoi64(context.memory, teb, text, end, radix)
    }

    /// _wcstoui64 parses the integer and reports through errno.
    pub fn crt_wcstoui64(
        context: &mut ServiceContext<'_>,
        text: u64,
        end: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_wcstoui64(context.memory, teb, text, end, radix)
    }

    /// _errno answers the thread errno address.
    pub fn crt_errno(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_errno_address_typed(context.memory, teb)
    }

    /// _set_errno stores the errno value.
    pub fn crt_set_errno(context: &mut ServiceContext<'_>, value: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_set_errno_typed(context.memory, teb, value)
    }

    /// _get_errno copies the errno value through the out pointer.
    pub fn crt_get_errno(context: &mut ServiceContext<'_>, out: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_get_errno_typed(context.memory, teb, out)
    }

    /// _getcwd answers the working directory.
    pub fn crt_getcwd(context: &mut ServiceContext<'_>, buffer: u64, size: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_getcwd(context.state, context.memory, teb, buffer, size)
    }

    /// _chdir changes the working directory.
    pub fn crt_chdir(context: &mut ServiceContext<'_>, path: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_chdir(context.state, context.memory, teb, path)
    }

    /// _getch stops the guest honestly: no keyboard exists.
    pub fn crt_getch(_context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::crt::crt_console_key()
    }

    /// _getche stops the guest honestly: no keyboard exists.
    pub fn crt_getche(_context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::crt::crt_console_key()
    }

    /// _umask: set the file creation mask, answering the previous one.
    pub fn umask(context: &mut ServiceContext<'_>, mask: u64) -> Outcome<u64> {
        super::crt_legacy::umask_typed(context.state, mask)
    }

    /// rand (msvcrt): advance the legacy CRT's per-thread seed.
    pub fn rand_legacy(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::crt_legacy::rand_typed(context.state, &context.state.crt_rand_legacy, context.teb)
    }

    /// srand (msvcrt): reset the legacy CRT's per-thread seed.
    pub fn srand_legacy(context: &mut ServiceContext<'_>, seed: u64) -> Outcome<u64> {
        super::crt_legacy::srand_typed(
            context.state,
            &context.state.crt_rand_legacy,
            context.teb,
            seed,
        )
    }

    /// rand (UCRT): advance the UCRT's per-thread seed.
    pub fn rand_ucrt(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::crt_legacy::rand_typed(context.state, &context.state.crt_rand_ucrt, context.teb)
    }

    /// srand (UCRT): reset the UCRT's per-thread seed.
    pub fn srand_ucrt(context: &mut ServiceContext<'_>, seed: u64) -> Outcome<u64> {
        super::crt_legacy::srand_typed(
            context.state,
            &context.state.crt_rand_ucrt,
            context.teb,
            seed,
        )
    }

    /// Sleep suspends the calling thread for the requested milliseconds.
    pub fn sleep(context: &mut ServiceContext<'_>, millis: u32) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::sleep_typed(context.state, teb, millis)
    }

    /// SleepEx is the alertable form; no APCs can be queued, so it always
    /// runs to completion exactly as documented.
    pub fn sleep_ex(
        context: &mut ServiceContext<'_>,
        millis: u32,
        _alertable: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::sleep_typed(context.state, teb, millis)
    }

    /// FlushProcessWriteBuffers records one synthetic barrier of hardware
    /// memory ordering.
    pub fn flush_process_write_buffers(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::process::flush_process_write_buffers_typed(context.state)
    }
