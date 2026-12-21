    pub fn release_srw_lock_shared(context: &mut ServiceContext<'_>, lock: u64) -> Outcome<()> {
        super::synch::release_srw(
            context.state,
            context.memory,
            lock,
            context.teb,
            super::synch::SrwMode::Shared,
        )
    }

    pub fn try_acquire_srw_lock_exclusive(
        context: &mut ServiceContext<'_>,
        lock: u64,
    ) -> Outcome<u32> {
        Ok(u32::from(super::synch::try_acquire_srw_fair(
            context.state,
            context.memory,
            lock,
            context.teb,
            super::synch::SrwMode::Exclusive,
        )?))
    }

    pub fn acquire_srw_lock_exclusive(context: &mut ServiceContext<'_>, lock: u64) -> Outcome<()> {
        super::synch::acquire_srw(
            context.state,
            context.memory,
            lock,
            context.teb,
            super::synch::SrwMode::Exclusive,
        )
        .map(|_| ())
    }

    pub fn initialize_srw_lock(context: &mut ServiceContext<'_>, lock: u64) -> Outcome<()> {
        super::synch::initialize_srw(context.state, context.memory, lock)
    }

    pub fn acquire_srw_lock_shared(context: &mut ServiceContext<'_>, lock: u64) -> Outcome<()> {
        super::synch::acquire_srw(
            context.state,
            context.memory,
            lock,
            context.teb,
            super::synch::SrwMode::Shared,
        )
        .map(|_| ())
    }

    pub fn try_acquire_srw_lock_shared(
        context: &mut ServiceContext<'_>,
        lock: u64,
    ) -> Outcome<u32> {
        Ok(u32::from(super::synch::try_acquire_srw_fair(
            context.state,
            context.memory,
            lock,
            context.teb,
            super::synch::SrwMode::Shared,
        )?))
    }

    pub fn release_srw_lock_exclusive(context: &mut ServiceContext<'_>, lock: u64) -> Outcome<()> {
        super::synch::release_srw(
            context.state,
            context.memory,
            lock,
            context.teb,
            super::synch::SrwMode::Exclusive,
        )
    }

    pub fn delete_critical_section(context: &mut ServiceContext<'_>, section: u64) -> Outcome<()> {
        super::synch::delete_critical_section(context.state, context.memory, section)
    }

    pub fn initialize_critical_section_ex(
        context: &mut ServiceContext<'_>,
        section: u64,
        spin: u32,
        flags: u32,
    ) -> Outcome<u32> {
        super::synch::initialize_critical_section_ex(
            context.state,
            context.memory,
            context.teb,
            section,
            spin,
            flags,
        )
    }

    pub fn enter_critical_section(context: &mut ServiceContext<'_>, section: u64) -> Outcome<()> {
        super::synch::enter_critical_section(context.state, context.memory, context.teb, section)
    }

    pub fn initialize_critical_section(
        context: &mut ServiceContext<'_>,
        section: u64,
    ) -> Outcome<()> {
        super::synch::initialize_critical_section(context.state, context.memory, section)
    }

    pub fn leave_critical_section(context: &mut ServiceContext<'_>, section: u64) -> Outcome<()> {
        super::synch::leave_critical_section(context.state, context.memory, context.teb, section)
    }

    pub fn try_enter_critical_section(
        context: &mut ServiceContext<'_>,
        section: u64,
    ) -> Outcome<u32> {
        super::synch::try_enter_critical_section(
            context.state,
            context.memory,
            context.teb,
            section,
        )
    }

    pub fn initialize_critical_section_and_spin_count(
        context: &mut ServiceContext<'_>,
        section: u64,
        spin: u32,
    ) -> Outcome<u32> {
        super::synch::initialize_critical_section_and_spin_count(
            context.state,
            context.memory,
            context.teb,
            section,
            spin,
        )
    }

    pub fn set_critical_section_spin_count(
        context: &mut ServiceContext<'_>,
        section: u64,
        spin: u32,
    ) -> Outcome<u32> {
        super::synch::set_critical_section_spin_count(context.state, context.memory, section, spin)
    }

    pub fn wait_for_single_object(
        context: &mut ServiceContext<'_>,
        handle: u64,
        timeout: u32,
    ) -> Outcome<u32> {
        super::events::wait_for_single(
            context.state,
            context.memory,
            context.teb,
            handle,
            timeout,
            0,
            false,
        )
    }

    pub fn signal_and_wait(
        context: &mut ServiceContext<'_>,
        signal: u64,
        wait: u64,
        timeout: u32,
        alertable: u32,
    ) -> Outcome<u32> {
        super::events::signal_object_and_wait(
            context.state,
            context.teb,
            signal,
            wait,
            timeout,
            alertable,
        )
    }

    pub fn wait_for_multiple_objects_ex(
        context: &mut ServiceContext<'_>,
        count: u32,
        address: u64,
        all: u32,
        timeout: u32,
        alertable: u32,
    ) -> Outcome<u32> {
        super::events::wait_for_multiple(
            context.state,
            context.memory,
            context.teb,
            count,
            address,
            all,
            timeout,
            alertable,
            true,
        )
    }

    pub fn wait_for_single_object_ex(
        context: &mut ServiceContext<'_>,
        handle: u64,
        timeout: u32,
        alertable: u32,
    ) -> Outcome<u32> {
        super::events::wait_for_single(
            context.state,
            context.memory,
            context.teb,
            handle,
            timeout,
            alertable,
            true,
        )
    }

    pub fn wait_for_multiple_objects(
        context: &mut ServiceContext<'_>,
        count: u32,
        address: u64,
        all: u32,
        timeout: u32,
    ) -> Outcome<u32> {
        super::events::wait_for_multiple(
            context.state,
            context.memory,
            context.teb,
            count,
            address,
            all,
            timeout,
            0,
            false,
        )
    }

    pub fn yarn_copy_ctor_wide(
        context: &mut ServiceContext<'_>,
        object: u64,
        source_object: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_copy_ctor_wide_typed(context.memory, object, source_object)
    }

    pub fn yarn_pointer_assign_wide(
        context: &mut ServiceContext<'_>,
        object: u64,
        source: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_pointer_assign_wide_typed(context.memory, object, source)
    }

    pub fn yarn_dtor_wide(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_dtor_wide_typed(context.memory, object)
    }

    pub fn yarn_default_ctor_narrow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_default_ctor_narrow_typed(context.memory, object)
    }

    pub fn yarn_pointer_ctor_wide(
        context: &mut ServiceContext<'_>,
        object: u64,
        source: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_pointer_ctor_wide_typed(context.memory, object, source)
    }

    pub fn yarn_copy_assign_wide(
        context: &mut ServiceContext<'_>,
        object: u64,
        source_object: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_copy_assign_wide_typed(context.memory, object, source_object)
    }

    pub fn yarn_tidy_narrow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_tidy_narrow_typed(context.memory, object)
    }

    pub fn yarn_tidy_wide(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_tidy_wide_typed(context.memory, object)
    }

    pub fn yarn_pointer_ctor_narrow(
        context: &mut ServiceContext<'_>,
        object: u64,
        source: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_pointer_ctor_narrow_typed(context.memory, object, source)
    }

    pub fn yarn_pointer_assign_narrow(
        context: &mut ServiceContext<'_>,
        object: u64,
        source: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_pointer_assign_narrow_typed(context.memory, object, source)
    }

    pub fn yarn_empty_wide(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_empty_wide_typed(context.memory, object)
    }

    pub fn yarn_dtor_narrow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_dtor_narrow_typed(context.memory, object)
    }

    pub fn yarn_c_str_narrow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_c_str_narrow_typed(context.memory, object)
    }

    pub fn yarn_c_str_wide(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_c_str_wide_typed(context.memory, object)
    }

    pub fn yarn_copy_assign_narrow(
        context: &mut ServiceContext<'_>,
        object: u64,
        source_object: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_copy_assign_narrow_typed(context.memory, object, source_object)
    }

    pub fn yarn_copy_ctor_narrow(
        context: &mut ServiceContext<'_>,
        object: u64,
        source_object: u64,
    ) -> Outcome<u64> {
        super::msvc_yarn::yarn_copy_ctor_narrow_typed(context.memory, object, source_object)
    }

    pub fn yarn_default_ctor_wide(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_default_ctor_wide_typed(context.memory, object)
    }

    pub fn yarn_empty_narrow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_yarn::yarn_empty_narrow_typed(context.memory, object)
    }

    pub fn basic_ios_clear(context: &mut ServiceContext<'_>, ios: u64, bits: u32) -> Outcome<u64> {
        super::msvc_stl::basic_ios_clear_typed(context.memory, ios, bits)
    }

    pub fn ios_fail(context: &mut ServiceContext<'_>, ios: u64) -> Outcome<u64> {
        super::msvc_stl::ios_fail_typed(context.memory, ios)
    }

    pub fn ios_exceptions_set(
        context: &mut ServiceContext<'_>,
        ios: u64,
        mask: u32,
    ) -> Outcome<u64> {
        super::msvc_stl::ios_exceptions_set_typed(context.memory, ios, mask)
    }

    pub fn ios_base_clear(context: &mut ServiceContext<'_>, ios: u64, bits: u32) -> Outcome<u64> {
        super::msvc_stl::ios_base_clear_typed(context.memory, ios, bits)
    }

    pub fn ios_good(context: &mut ServiceContext<'_>, ios: u64) -> Outcome<u64> {
        super::msvc_stl::ios_good_typed(context.memory, ios)
    }

    pub fn basic_ios_setstate(
        context: &mut ServiceContext<'_>,
        ios: u64,
        bits: u32,
    ) -> Outcome<u64> {
        super::msvc_stl::basic_ios_setstate_typed(context.memory, ios, bits)
    }

    pub fn ios_exceptions_get(context: &mut ServiceContext<'_>, ios: u64) -> Outcome<u64> {
        super::msvc_stl::ios_exceptions_get_typed(context.memory, ios)
    }

    pub fn ios_bad(context: &mut ServiceContext<'_>, ios: u64) -> Outcome<u64> {
        super::msvc_stl::ios_bad_typed(context.memory, ios)
    }

    pub fn ios_rdstate(context: &mut ServiceContext<'_>, ios: u64) -> Outcome<u64> {
        super::msvc_stl::ios_rdstate_typed(context.memory, ios)
    }

    pub fn ios_base_setstate(
        context: &mut ServiceContext<'_>,
        ios: u64,
        bits: u32,
    ) -> Outcome<u64> {
        super::msvc_stl::ios_base_setstate_typed(context.memory, ios, bits)
    }

    pub fn ios_eof(context: &mut ServiceContext<'_>, ios: u64) -> Outcome<u64> {
        super::msvc_stl::ios_eof_typed(context.memory, ios)
    }

    pub fn facet_incref(context: &mut ServiceContext<'_>, facet: u64) -> Outcome<u64> {
        super::msvc_stl::facet_incref_typed(context.memory, facet)
    }

    pub fn facet_decref(context: &mut ServiceContext<'_>, facet: u64) -> Outcome<u64> {
        super::msvc_stl::facet_decref_typed(context.memory, facet)
    }

    pub fn ctype_do_widen(
        _context: &mut ServiceContext<'_>,
        _facet: u64,
        narrow: u64,
    ) -> Outcome<u64> {
        super::msvc_stl::ctype_do_widen_typed(narrow)
    }

    pub fn sb_wide_ctor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_ctor_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_showmanyc(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_showmanyc_typed(context.state, context.memory, object)
    }

    pub fn sb_narrow_getloc(
        context: &mut ServiceContext<'_>,
        object: u64,
        result: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_narrow_getloc_typed(context.state, context.memory, object, result)
    }

    pub fn sb_overflow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_overflow_typed(context.state, context.memory, object)
    }

    pub fn sb_setbuf(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_setbuf_typed(context.state, context.memory, object, buffer, count)
    }

    pub fn sb_pptr(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_pptr_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_dtor_typed(context.state, context.memory, object)
    }

    pub fn sb_lock(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_lock_typed(context.state, context.memory, object)
    }

    pub fn sb_epptr(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_epptr_typed(context.state, context.memory, object)
    }

    pub fn sb_showmanyc(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_showmanyc_typed(context.state, context.memory, object)
    }

    pub fn sb_eback(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_eback_typed(context.state, context.memory, object)
    }

    pub fn sb_imbue(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_imbue_typed(context.state, context.memory, object)
    }

    pub fn sb_gninc(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_gninc_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_xsgetn(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_xsgetn_typed(context.state, context.memory, object)
    }

    pub fn sb_gptr(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_gptr_typed(context.state, context.memory, object)
    }

    pub fn sb_seekpos(
        context: &mut ServiceContext<'_>,
        object: u64,
        result: u64,
        a: u64,
        b: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_seekpos_typed(context.state, context.memory, object, result, a, b)
    }

    pub fn sb_pninc(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_pninc_typed(context.state, context.memory, object)
    }

    pub fn sb_sync(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_sync_typed(context.state, context.memory, object)
    }

    pub fn sb_gnpreinc(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_gnpreinc_typed(context.state, context.memory, object)
    }

    pub fn sb_gnavail(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_gnavail_typed(context.state, context.memory, object)
    }

    pub fn sb_unlock(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_unlock_typed(context.state, context.memory, object)
    }

    pub fn sb_gbump(context: &mut ServiceContext<'_>, object: u64, offset: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_gbump_typed(context.state, context.memory, object, offset)
    }

    pub fn sb_setp3(
        context: &mut ServiceContext<'_>,
        object: u64,
        first: u64,
        next: u64,
        last: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_setp3_typed(
            context.state,
            context.memory,
            object,
            first,
            next,
            last,
        )
    }

    pub fn sb_gndec(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_gndec_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_lock(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_lock_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_pninc(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_pninc_typed(context.state, context.memory, object)
    }

    pub fn sb_egptr(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_egptr_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_unlock(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_unlock_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_uflow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_uflow_typed(context.state, context.memory, object)
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn sb_init_fields(
        context: &mut ServiceContext<'_>,
        object: u64,
        gf: u64,
        gn: u64,
        gc: u64,
        pf: u64,
        pn: u64,
        pc: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_init_fields_typed(
            context.state,
            context.memory,
            object,
            gf,
            gn,
            gc,
            pf,
            pn,
            pc,
        )
    }

    pub fn sb_wide_xsputn(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_xsputn_typed(
            context.state,
            context.memory,
            object,
            buffer,
            count,
        )
    }

    pub fn sb_pbase(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_pbase_typed(context.state, context.memory, object)
    }

    pub fn sb_pbackfail(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_pbackfail_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_imbue(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_imbue_typed(context.state, context.memory, object)
    }

    pub fn sb_seekoff(
        context: &mut ServiceContext<'_>,
        object: u64,
        result: u64,
        a: u64,
        b: u64,
        c: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_seekoff_typed(
            context.state,
            context.memory,
            object,
            result,
            a,
            b,
            c,
        )
    }

    pub fn sb_setp2(
        context: &mut ServiceContext<'_>,
        object: u64,
        first: u64,
        last: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_setp2_typed(context.state, context.memory, object, first, last)
    }

    pub fn sb_setg(
        context: &mut ServiceContext<'_>,
        object: u64,
        first: u64,
        next: u64,
        last: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_setg_typed(
            context.state,
            context.memory,
            object,
            first,
            next,
            last,
        )
    }

    pub fn sb_init(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_init_typed(context.state, context.memory, object)
    }

    pub fn sb_pbump(context: &mut ServiceContext<'_>, object: u64, offset: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_pbump_typed(context.state, context.memory, object, offset)
    }

    pub fn sb_underflow(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_underflow_typed(context.state, context.memory, object)
    }

    pub fn sb_pnavail(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_pnavail_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_setbuf(
        context: &mut ServiceContext<'_>,
        object: u64,
        buffer: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_setbuf_typed(
            context.state,
            context.memory,
            object,
            buffer,
            count,
        )
    }

    pub fn sb_wide_sputc(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_sputc_typed(context.state, context.memory, object)
    }

    pub fn sb_wide_sync(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_streambuf::sb_wide_sync_typed(context.state, context.memory, object)
    }

    pub fn crt_strnlen(context: &mut ServiceContext<'_>, text: u64, bound: u64) -> Outcome<u64> {
        super::crt::crt_strnlen(context.memory, text, bound)
    }

    pub fn crt_wcscmp(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<u64> {
        super::crt::crt_wcscmp(context.memory, left, right)
    }

    pub fn crt_wcsncmp(
        context: &mut ServiceContext<'_>,
        left: u64,
        right: u64,
        bound: u64,
    ) -> Outcome<u64> {
        super::crt::crt_wcsncmp(context.memory, left, right, bound)
    }

    pub fn crt_memmove(
        context: &mut ServiceContext<'_>,
        dest: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_memcpy(context.memory, dest, source, count)
    }

    pub fn crt_memcpy(
        context: &mut ServiceContext<'_>,
        dest: u64,
        source: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_memcpy(context.memory, dest, source, count)
    }

    pub fn crt_memset(
        context: &mut ServiceContext<'_>,
        dest: u64,
        value: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_memset(context.memory, dest, value, count)
    }

    pub fn crt_strlen(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        super::crt::crt_strlen(context.memory, text)
    }

    pub fn crt_strncmp(
        context: &mut ServiceContext<'_>,
        left: u64,
        right: u64,
        bound: u64,
    ) -> Outcome<u64> {
        super::crt::crt_strncmp(context.memory, left, right, bound)
    }

    pub fn crt_memcmp(
        context: &mut ServiceContext<'_>,
        left: u64,
        right: u64,
        count: u64,
    ) -> Outcome<u64> {
        super::crt::crt_memcmp(context.memory, left, right, count)
    }

    pub fn crt_strcmp(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<u64> {
        super::crt::crt_strcmp(context.memory, left, right)
    }

    pub fn crt_wcslen(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u64> {
        super::crt::crt_wcslen(context.memory, text)
    }

    pub fn crt_wcsnlen(context: &mut ServiceContext<'_>, text: u64, bound: u64) -> Outcome<u64> {
        super::crt::crt_wcsnlen(context.memory, text, bound)
    }

    pub fn crt_realloc(context: &mut ServiceContext<'_>, address: u64, size: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_realloc(context.memory, teb, address, size)
    }

    pub fn crt_calloc(context: &mut ServiceContext<'_>, count: u64, size: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_calloc(context.memory, teb, count, size)
    }

    pub fn crt_free(context: &mut ServiceContext<'_>, address: u64) -> Outcome<u64> {
        super::crt::crt_free(context.memory, address)
    }

    pub fn crt_malloc(context: &mut ServiceContext<'_>, size: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::crt::crt_malloc(context.memory, teb, size)
    }
