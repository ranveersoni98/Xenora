    pub fn crypt_acquire_context_a(
        context: &mut ServiceContext<'_>,
        output: u64,
        _container: u64,
        _provider: u64,
        provider_type: u64,
        flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::crypt_acquire_context_a_typed(
            context.state,
            context.memory,
            teb,
            output,
            provider_type,
            flags,
        )
    }

    /// CryptReleaseContext destroys a live provider token.
    pub fn crypt_release_context(context: &mut ServiceContext<'_>, provider: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::crypt_release_context_typed(context.state, teb, provider)
    }

    /// CryptGenRandom fills the buffer with real host entropy.
    pub fn crypt_gen_random(
        context: &mut ServiceContext<'_>,
        provider: u64,
        length: u64,
        buffer: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::crypt_gen_random_typed(
            context.state,
            context.memory,
            teb,
            provider,
            length,
            buffer,
        )
    }

    /// SystemFunction036 is RtlGenRandom, the unexported-by-name form.
    pub fn system_function_036(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        length: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::system_function_036_typed(context.state, context.memory, teb, buffer, length)
    }

    /// GetUserNameA answers the machine's one fixed user.
    pub fn get_user_name_a(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::get_user_name_a_typed(context.state, context.memory, teb, buffer, size)
    }

    /// SetErrorMode exchanges the error mode, answering the previous one.
    pub fn set_error_mode(context: &mut ServiceContext<'_>, mode: u64) -> Outcome<u64> {
        super::errors::set_error_mode_typed(context.state, mode)
    }

    /// IsDebuggerPresent answers false: no debugger is attached.
    pub fn is_debugger_present(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let _ = context;
        super::errors::is_debugger_present_typed()
    }

    /// OutputDebugStringA drops the narrow text with no debugger attached.
    pub fn output_debug_string_a(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        super::errors::output_debug_string_typed(context.memory, text, 1)
    }

    /// OutputDebugStringW drops the wide text with no debugger attached.
    pub fn output_debug_string_w(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        super::errors::output_debug_string_typed(context.memory, text, 2)
    }

    /// wcsrchr: the last occurrence of the wide character, scanning the
    /// string once within its unit budget.
    pub fn wcsrchr(context: &mut ServiceContext<'_>, input: u64, wanted: u32) -> Outcome<u64> {
        super::crt_legacy::wcsrchr_typed(context.memory, input, wanted)
    }

    /// __iob_func: the legacy CRT's array of three stream objects.
    pub fn iob_func(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::crt_legacy::iob_func_typed(context.state, context.memory)
    }

    /// _time64 (msvcrt): the seconds since the Unix epoch, optionally stored.
    pub fn time64_legacy(context: &mut ServiceContext<'_>, destination: u64) -> Outcome<u64> {
        super::crt_legacy::time64_legacy_typed(context.state, context.memory, destination)
    }

    /// _time64 (UCRT): the same read, clamped at the documented maximum.
    pub fn time64_ucrt(context: &mut ServiceContext<'_>, destination: u64) -> Outcome<u64> {
        super::crt_legacy::time64_ucrt_typed(context.state, context.memory, destination)
    }

    /// _mkgmtime64: compose a UTC calendar value from a caller-owned `tm`.
    pub fn mkgmtime64(context: &mut ServiceContext<'_>, time: u64) -> Outcome<u64> {
        super::crt_legacy::mkgmtime64_typed(context.state, context.memory, context.teb, time)
    }

    /// _tzset: nothing to compute in the hosted UTC environment.
    pub fn tzset(_context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::crt_legacy::tzset_typed()
    }

    /// _getpid: the same identifier as GetCurrentProcessId.
    pub fn getpid(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::crt_legacy::getpid_typed(context.state)
    }

    pub(crate) use super::static_cxx::{
        getenv_impl, getenv_s_impl, memchr_impl, pthread_getspecific, pthread_key_create,
        pthread_mutex_destroy, pthread_mutex_init, pthread_mutex_lock, pthread_mutex_unlock,
        pthread_setspecific, putenv_impl, rand_s_impl, strchr_impl,
    };

    /// strrchr finds the last occurrence.
    pub fn crt_strrchr(context: &mut ServiceContext<'_>, text: u64, wanted: u64) -> Outcome<u64> {
        super::crt::crt_strrchr(context.memory, text, wanted)
    }

    /// _strlwr folds to lowercase in place.
    pub fn crt_strlwr(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        super::crt::crt_strcase(context.memory, text, false)
    }

    /// _strupr folds to uppercase in place.
    pub fn crt_strupr(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        super::crt::crt_strcase(context.memory, text, true)
    }

    /// _strrev reverses in place.
    pub fn crt_strrev(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        super::crt::crt_strrev(context.memory, text)
    }

    /// strcoll collates byte-wise in the C locale.
    pub fn crt_strcoll(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<u64> {
        super::crt::crt_strcoll(context.memory, left, right)
    }

    /// wcscoll collates unit-wise in the C locale.
    pub fn crt_wcscoll(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<u64> {
        super::crt::crt_wcscoll(context.memory, left, right)
    }

    /// strxfrm is the identity transformation in the C locale.
    pub fn crt_strxfrm(
        context: &mut ServiceContext<'_>,
        dest: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strxfrm(context.memory, dest, source, count)
    }

    /// wcsxfrm is the wide identity transformation in the C locale.
    pub fn crt_wcsxfrm(
        context: &mut ServiceContext<'_>,
        dest: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_wcsxfrm(context.memory, dest, source, count)
    }

    /// memcpy_s copies with the Annex K constraints.
    pub fn crt_memcpy_s(
        context: &mut ServiceContext<'_>,
        dest: u64,
        dest_size: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_memcpy_s(context.memory, teb, dest, dest_size, source, count, false)
    }

    /// memmove_s copies with overlap tolerance and the Annex K constraints.
    pub fn crt_memmove_s(
        context: &mut ServiceContext<'_>,
        dest: u64,
        dest_size: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_memcpy_s(context.memory, teb, dest, dest_size, source, count, true)
    }

    /// _itoa formats the 32-bit signed integer.
    pub fn crt_itoa(
        context: &mut ServiceContext<'_>,
        value: u64,
        buffer: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_format_integer(context.memory, teb, value, buffer, radix, 32, true)
    }

    /// _ltoa formats the 32-bit signed long.
    pub fn crt_ltoa(
        context: &mut ServiceContext<'_>,
        value: u64,
        buffer: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_format_integer(context.memory, teb, value, buffer, radix, 32, true)
    }

    /// _i64toa formats the 64-bit signed integer.
    pub fn crt_i64toa(
        context: &mut ServiceContext<'_>,
        value: u64,
        buffer: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_format_integer(context.memory, teb, value, buffer, radix, 64, true)
    }

    /// _ultoa formats the 32-bit unsigned integer.
    pub fn crt_ultoa(
        context: &mut ServiceContext<'_>,
        value: u64,
        buffer: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_format_integer(context.memory, teb, value, buffer, radix, 32, false)
    }

    /// _ui64toa formats the 64-bit unsigned integer.
    pub fn crt_ui64toa(
        context: &mut ServiceContext<'_>,
        value: u64,
        buffer: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_format_integer(context.memory, teb, value, buffer, radix, 64, false)
    }

    /// _itoa_s formats with the Annex K buffer constraint.
    pub fn crt_itoa_s(
        context: &mut ServiceContext<'_>,
        value: u64,
        buffer: u64,
        size: u64,
        radix: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_itoa_s(context.memory, teb, value, buffer, size, radix)
    }

    /// strcpy copies with the terminator.
    pub fn crt_strcpy(context: &mut ServiceContext<'_>, dest: u64, source: u64) -> Outcome<u64> {
        super::crt::crt_strcpy(context.memory, dest, source)
    }

    /// strncpy copies zero-padded to the count.
    pub fn crt_strncpy(
        context: &mut ServiceContext<'_>,
        dest: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strncpy(context.memory, dest, source, count)
    }

    /// strcat appends at the end.
    pub fn crt_strcat(context: &mut ServiceContext<'_>, dest: u64, source: u64) -> Outcome<u64> {
        super::crt::crt_strcat(context.memory, dest, source)
    }

    /// strncat appends at most the count and always terminates.
    pub fn crt_strncat(
        context: &mut ServiceContext<'_>,
        dest: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strncat(context.memory, dest, source, count)
    }

    /// strstr finds the needle.
    pub fn crt_strstr(
        context: &mut ServiceContext<'_>,
        haystack: u64,
        needle: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strstr(context.memory, haystack, needle)
    }

    /// strcspn measures the leading run outside the reject set.
    pub fn crt_strcspn(
        context: &mut ServiceContext<'_>,
        text: u64,
        reject_set: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strcspn(context.memory, text, reject_set)
    }

    /// strspn measures the leading run inside the accept set.
    pub fn crt_strspn(
        context: &mut ServiceContext<'_>,
        text: u64,
        accept_set: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strspn(context.memory, text, accept_set)
    }

    /// strpbrk finds the first byte inside the accept set.
    pub fn crt_strpbrk(
        context: &mut ServiceContext<'_>,
        text: u64,
        accept_set: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strpbrk(context.memory, text, accept_set)
    }

    /// strtok tokenizes with the shared scan position.
    pub fn crt_strtok(
        context: &mut ServiceContext<'_>,
        text: u64,
        delimiters: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strtok(context.state, context.memory, text, delimiters)
    }

    /// _stricmp compares case-folded.
    pub fn crt_stricmp(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<u64> {
        super::crt::crt_stricmp(context.memory, left, right, u64::MAX)
    }

    /// _strnicmp compares case-folded up to the count.
    pub fn crt_strnicmp(
        context: &mut ServiceContext<'_>,
        left: u64,
        right: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_stricmp(context.memory, left, right, count)
    }
