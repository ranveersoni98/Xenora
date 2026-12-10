    /// __std_smf_hypot3: the three-argument double-precision norm.
    pub fn std_smf_hypot3(
        context: &mut ServiceContext<'_>,
        x: Float64,
        y: Float64,
        z: Float64,
    ) -> Outcome<Float64> {
        super::crt_math::hypot3(context, x, y, z)
    }

    /// __std_smf_hypot3f: the three-argument single-precision norm.
    pub fn std_smf_hypot3f(
        context: &mut ServiceContext<'_>,
        x: Float32,
        y: Float32,
        z: Float32,
    ) -> Outcome<Float32> {
        super::crt_math::hypot3f(context, x, y, z)
    }
    /// operator<< for a boolean value.
    pub fn ostream_insert_bool(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_bool_typed(context.memory, ostream, value)
    }

    /// operator<< for a signed 16-bit value.
    pub fn ostream_insert_i16(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_i16_typed(context.memory, ostream, value)
    }

    /// operator<< for a unsigned 16-bit value.
    pub fn ostream_insert_u16(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_u16_typed(context.memory, ostream, value)
    }

    /// operator<< for a signed 32-bit value.
    pub fn ostream_insert_i32(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_i32_typed(context.memory, ostream, value)
    }

    /// operator<< for a unsigned 32-bit value.
    pub fn ostream_insert_u32(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_u32_typed(context.memory, ostream, value)
    }

    /// operator<< for a signed 64-bit value.
    pub fn ostream_insert_i64(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_i64_typed(context.memory, ostream, value)
    }

    /// operator<< for a unsigned 64-bit value.
    pub fn ostream_insert_u64(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_u64_typed(context.memory, ostream, value)
    }

    /// operator<< for a single-precision floating-point value.
    pub fn ostream_insert_float(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: Float32,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_float_typed(
            context.memory,
            ostream,
            f32::from_bits(value.0),
        )
    }

    /// operator<< for a double-precision floating-point value.
    pub fn ostream_insert_double(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: Float64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_double_typed(
            context.memory,
            ostream,
            f64::from_bits(value.0),
        )
    }

    /// operator<< for a pointer value.
    pub fn ostream_insert_ptr(
        context: &mut ServiceContext<'_>,
        ostream: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::msvc_ostream_insert::insert_ptr_typed(context.memory, ostream, value)
    }

    /// _Init_cnt data provider: the initialization count cell.
    pub fn init_cnt_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        super::msvc_stl::init_cnt_data(state, memory)
    }

    /// cout data provider: the standard output stream object cell.
    pub fn cout_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        super::msvc_stl::cout_data(state, memory)
    }

    /// clog data provider: the standard log stream object cell.
    pub fn clog_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        super::msvc_stl::clog_data(state, memory)
    }

    /// _Init_cnt_func: the initialization count cell's address.
    pub fn init_cnt_func(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_stl::init_cnt_func_typed(context.state, context.memory)
    }

    /// Init constructor, static form: increment the initialization count.
    pub fn init_static_ctor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_stl::init_static_ctor_typed(context.state, context.memory, object)
    }

    /// Init constructor, public form: increment, answering the object.
    pub fn init_public_ctor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_stl::init_public_ctor_typed(context.state, context.memory, object)
    }

    /// Init destructor, both forms: decrement, flushing the standards at zero.
    pub fn init_dtor(context: &mut ServiceContext<'_>, _object: u64) -> Outcome<u64> {
        super::msvc_stl::init_dtor_typed(context.state, context.memory)
    }

    /// _Mtx_init_in_situ: initialize the caller-owned storage.
    pub fn mtx_init_in_situ(context: &mut ServiceContext<'_>, mtx: u64, kind: u32) -> Outcome<u64> {
        super::msvc_mutex::mtx_init_in_situ_typed(context.memory, mtx, kind)
    }

    /// _Mtx_destroy_in_situ: release semantics — destruction is a no-op.
    pub fn mtx_destroy_in_situ(_context: &mut ServiceContext<'_>, _mtx: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_destroy_in_situ_typed()
    }

    /// _Mtx_init: allocate and initialize the object.
    pub fn mtx_init(context: &mut ServiceContext<'_>, out: u64, kind: u32) -> Outcome<u64> {
        super::msvc_mutex::mtx_init_typed(context.memory, out, kind)
    }

    /// _Mtx_destroy: release the object.
    pub fn mtx_destroy(context: &mut ServiceContext<'_>, mtx: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_destroy_typed(context.memory, mtx)
    }

    /// _Mtx_lock: exclusive admission, parking when contended.
    pub fn mtx_lock(context: &mut ServiceContext<'_>, mtx: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_lock_typed(context.state, context.memory, context.teb, mtx)
    }

    /// _Mtx_trylock: admission without parking.
    pub fn mtx_trylock(context: &mut ServiceContext<'_>, mtx: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_trylock_typed(context.state, context.memory, context.teb, mtx)
    }

    /// _Mtx_timedlock: admission with the caller's deadline.
    pub fn mtx_timedlock(context: &mut ServiceContext<'_>, mtx: u64, target: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_timedlock_typed(
            context.state,
            context.memory,
            context.teb,
            mtx,
            target,
        )
    }

    /// _Mtx_unlock: release one recursion level.
    pub fn mtx_unlock(context: &mut ServiceContext<'_>, mtx: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_unlock_typed(context.state, context.memory, context.teb, mtx)
    }

    /// _Mtx_current_owns: the documented ownership query.
    pub fn mtx_current_owns(context: &mut ServiceContext<'_>, mtx: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_current_owns_typed(context.state, context.memory, context.teb, mtx)
    }

    /// _Mtx_getconcrtcs: the critical-section storage address inside the object.
    pub fn mtx_getconcrtcs(context: &mut ServiceContext<'_>, mtx: u64) -> Outcome<u64> {
        super::msvc_mutex::mtx_getconcrtcs_typed(context.memory, mtx)
    }

    /// WerRegisterFile: bounded fail-safe success; no host WER integration
    /// exists, so registration is accepted and forgotten exactly as the
    /// handwritten service documented.
    pub fn wer_register_file(
        _context: &mut ServiceContext<'_>,
        _file: u64,
        _kind: u32,
        _flags: u32,
    ) -> Outcome<i32> {
        Ok(0)
    }

    /// InitializeConditionVariable: zero the caller's cell.
    pub fn initialize_condition_variable(
        context: &mut ServiceContext<'_>,
        variable: u64,
    ) -> Outcome<()> {
        super::synch::initialize_condition_variable(context.memory, variable)
    }

    /// WakeConditionVariable: wake one sleeper parked on the variable.
    pub fn wake_condition_variable(context: &mut ServiceContext<'_>, variable: u64) -> Outcome<()> {
        super::synch::wake_condition_variable(context.state, context.memory, variable, false)
    }

    /// WakeAllConditionVariable: wake every sleeper parked on the variable.
    pub fn wake_all_condition_variable(
        context: &mut ServiceContext<'_>,
        variable: u64,
    ) -> Outcome<()> {
        super::synch::wake_condition_variable(context.state, context.memory, variable, true)
    }

    /// SleepConditionVariableCS: sleep on the variable, releasing one entry
    /// of the caller's critical section.
    pub fn sleep_condition_variable_cs(
        context: &mut ServiceContext<'_>,
        variable: u64,
        section: u64,
        timeout: u32,
    ) -> Outcome<u32> {
        super::synch::sleep_condition_variable_cs(
            context.state,
            context.memory,
            context.teb,
            variable,
            section,
            timeout,
        )
        .map(|result| result as u32)
    }

    /// SleepConditionVariableSRW: sleep on the variable, releasing the
    /// caller's SRW entry in the mode the flags carry.
    pub fn sleep_condition_variable_srw(
        context: &mut ServiceContext<'_>,
        variable: u64,
        lock: u64,
        timeout: u32,
        flags: u32,
    ) -> Outcome<u32> {
        super::synch::sleep_condition_variable_srw(
            context.state,
            context.memory,
            context.teb,
            variable,
            lock,
            timeout,
            flags,
        )
        .map(|result| result as u32)
    }

    /// istream extraction operator, Ptr output form.
    pub fn istream_extract_ptr_fp(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_float_ptr::extract_ptr_typed(
            context.state,
            context.memory,
            istream,
            out,
        )
    }

    /// istream extraction operator, F32 output form.
    pub fn istream_extract_f32_fp(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_float_ptr::extract_f32_typed(
            context.state,
            context.memory,
            istream,
            out,
        )
    }

    /// istream extraction operator, F64 output form.
    pub fn istream_extract_f64_fp(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_float_ptr::extract_f64_typed(
            context.state,
            context.memory,
            istream,
            out,
        )
    }

    /// _Getctype: the documented ctype structure with a classic table.
    pub fn ctype_getctype(context: &mut ServiceContext<'_>, result: u64) -> Outcome<u64> {
        super::msvc_ctype::getctype_typed(context.state, context.memory, result)
    }

    /// _Tolower ASCII case conversion.
    pub fn ctype_tolower(context: &mut ServiceContext<'_>, c: u64, locale: u64) -> Outcome<u64> {
        super::msvc_ctype::tolower_typed(context.state, context.memory, c, locale)
    }

    /// _Toupper ASCII case conversion.
    pub fn ctype_toupper(context: &mut ServiceContext<'_>, c: u64, locale: u64) -> Outcome<u64> {
        super::msvc_ctype::toupper_typed(context.state, context.memory, c, locale)
    }

    /// _get_stream_buffer_pointers: the standard-stream field triple.
    pub fn get_stream_buffer_pointers(
        context: &mut ServiceContext<'_>,
        file: u64,
        out_a: u64,
        out_b: u64,
        out_c: u64,
    ) -> Outcome<u64> {
        super::msvc_stl::get_stream_buffer_pointers_typed(
            context.state,
            context.memory,
            context.teb,
            file,
            out_a,
            out_b,
            out_c,
        )
    }

    /// istream extraction operator, I16 output form.
    pub fn istream_extract_i16(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_extract::extract_i16_typed(context.state, context.memory, istream, out)
    }

    /// istream extraction operator, I32 output form.
    pub fn istream_extract_i32(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_extract::extract_i32_typed(context.state, context.memory, istream, out)
    }

    /// istream extraction operator, I64 output form.
    pub fn istream_extract_i64(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_extract::extract_i64_typed(context.state, context.memory, istream, out)
    }

    /// istream extraction operator, U16 output form.
    pub fn istream_extract_u16(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_extract::extract_u16_typed(context.state, context.memory, istream, out)
    }

    /// istream extraction operator, U32 output form.
    pub fn istream_extract_u32(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_extract::extract_u32_typed(context.state, context.memory, istream, out)
    }

    /// istream extraction operator, U64 output form.
    pub fn istream_extract_u64(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_extract::extract_u64_typed(context.state, context.memory, istream, out)
    }

    /// istream extraction operator, bool output form.
    pub fn istream_extract_bool(
        context: &mut ServiceContext<'_>,
        istream: u64,
        out: u64,
    ) -> Outcome<u64> {
        super::msvc_istream_extract::extract_bool_typed(context.state, context.memory, istream, out)
    }

    /// ios_base::flags replacement.
    pub fn ios_flags(context: &mut ServiceContext<'_>, object: u64, new: u64) -> Outcome<u64> {
        super::msvc_basic_ios::ios_flags_typed(context.state, context.memory, object, new)
    }

    /// ios_base::setf, two-argument form.
    pub fn ios_setf(context: &mut ServiceContext<'_>, object: u64, new: u64) -> Outcome<u64> {
        super::msvc_basic_ios::ios_setf_typed(context.state, context.memory, object, new)
    }

    /// ios_base::setf, three-argument masked form.
    pub fn ios_setf_masked(
        context: &mut ServiceContext<'_>,
        object: u64,
        new: u64,
        mask: u64,
    ) -> Outcome<u64> {
        super::msvc_basic_ios::ios_setf_masked_typed(
            context.state,
            context.memory,
            object,
            new,
            mask,
        )
    }

    /// ios_base::unsetf mask clearing.
    pub fn ios_unsetf(context: &mut ServiceContext<'_>, object: u64, mask: u64) -> Outcome<u64> {
        super::msvc_basic_ios::ios_unsetf_typed(context.state, context.memory, object, mask)
    }

    /// ios_base::precision replacement.
    pub fn ios_precision(context: &mut ServiceContext<'_>, object: u64, new: u64) -> Outcome<u64> {
        super::msvc_basic_ios::ios_precision_typed(context.state, context.memory, object, new)
    }

    /// ios_base::width replacement.
    pub fn ios_width(context: &mut ServiceContext<'_>, object: u64, new: u64) -> Outcome<u64> {
        super::msvc_basic_ios::ios_width_typed(context.state, context.memory, object, new)
    }

    /// basic_ios::fill replacement.
    pub fn ios_fill(context: &mut ServiceContext<'_>, object: u64, new: u64) -> Outcome<u64> {
        super::msvc_basic_ios::ios_fill_typed(context.state, context.memory, object, new)
    }

    /// ios_base::xalloc sparse-index allocation.
    pub fn ios_xalloc(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_ios_storage::xalloc_typed(context.state, context.memory)
    }

    /// ios_base::_Findarr sparse-array node resolution.
    pub fn ios_findarr(context: &mut ServiceContext<'_>, ios: u64, index: u64) -> Outcome<u64> {
        super::msvc_ios_storage::findarr_typed(context.state, context.memory, ios, index)
    }

    /// ios_base::iword integer-slot reference.
    pub fn ios_iword(context: &mut ServiceContext<'_>, ios: u64, index: u64) -> Outcome<u64> {
        super::msvc_ios_storage::iword_typed(context.state, context.memory, ios, index)
    }

    /// ios_base::pword pointer-slot reference.
    pub fn ios_pword(context: &mut ServiceContext<'_>, ios: u64, index: u64) -> Outcome<u64> {
        super::msvc_ios_storage::pword_typed(context.state, context.memory, ios, index)
    }

    /// The ios_base::_Index data provider.
    pub fn ios_index_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        super::msvc_ios_storage::index_data(state, memory)
    }

    /// _Xtime_get_ticks: the current time in documented tick units.
    pub fn xtime_get_ticks(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_xtime::xtime_get_ticks_typed(context.state)
    }

    /// _Xtime_diff_to_millis: milliseconds from now to the target timespec.
    pub fn xtime_diff_to_millis(context: &mut ServiceContext<'_>, target: u64) -> Outcome<u64> {
        super::msvc_xtime::xtime_diff_to_millis_typed(context.state, context.memory, target)
    }

    /// _Xtime_diff_to_millis2: milliseconds between two caller-supplied timespecs.
    pub fn xtime_diff_to_millis2(
        context: &mut ServiceContext<'_>,
        target: u64,
        now: u64,
    ) -> Outcome<u64> {
        super::msvc_xtime::xtime_diff_to_millis2_typed(context.memory, target, now)
    }

    /// xtime_get: write the current timespec, honoring the TIME_UTC contract.
    pub fn xtime_get(context: &mut ServiceContext<'_>, out: u64, base: u32) -> Outcome<u64> {
        super::msvc_xtime::xtime_get_typed(context.state, context.memory, out, base)
    }

    /// _Query_perf_counter: the current performance-counter value.
    pub fn query_perf_counter(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_xtime::query_perf_counter_typed(context.state)
    }

    /// _Query_perf_frequency: the documented performance-counter frequency.
    pub fn query_perf_frequency(_context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_xtime::query_perf_frequency_typed()
    }

    /// _Mtxinit: initialize the guest-owned critical-section storage.
    pub fn mtx_legacy_init(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_lockit::mtx_init_typed(context.state, context.memory, object)
    }

    /// _Mtxdst: delete the guest-owned critical-section storage.
    pub fn mtx_dst(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_lockit::mtx_dst_typed(context.state, object)
    }

    /// _Mtxlock: enter the section, parking through the cooperative machinery
    /// when it is contended.
    pub fn mtx_legacy_lock(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_lockit::mtx_lock_typed(context.state, context.memory, context.teb, object)
    }

    /// _Mtxunlock: leave the section.
    pub fn mtx_legacy_unlock(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_lockit::mtx_unlock_typed(context.state, context.memory, context.teb, object)
    }

    /// _lock_locales: the shared CRT locale lock.
    pub fn lock_locales(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_lockit::lock_locales_typed(context.state, context.memory, context.teb)
    }

    /// _unlock_locales: release the shared CRT locale lock.
    pub fn unlock_locales(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_lockit::unlock_locales_typed(context.state, context.memory, context.teb)
    }

    /// ??0_Lockit@std@@QEAA@XZ: the default guard constructor.
    pub fn lockit_ctor_default(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_lockit::lockit_ctor_default_typed(
            context.state,
            context.memory,
            context.teb,
            object,
        )
    }

    /// ??0_Lockit@std@@QEAA@H@Z: the kind constructor.
    pub fn lockit_ctor_kind(
        context: &mut ServiceContext<'_>,
        object: u64,
        kind: u32,
    ) -> Outcome<u64> {
        super::msvc_lockit::lockit_ctor_kind_typed(
            context.state,
            context.memory,
            context.teb,
            object,
            kind,
        )
    }

    /// ??1_Lockit@std@@QEAA@XZ: the guard destructor.
    pub fn lockit_dtor(context: &mut ServiceContext<'_>, object: u64) -> Outcome<u64> {
        super::msvc_lockit::lockit_dtor_typed(context.state, context.memory, context.teb, object)
    }

    /// ?_Lockit_ctor@_Lockit@std@@SAXH@Z: the legacy static lock by kind.
    pub fn lockit_legacy_ctor_kind(context: &mut ServiceContext<'_>, kind: u32) -> Outcome<u64> {
        super::msvc_lockit::lockit_legacy_ctor_kind_typed(
            context.state,
            context.memory,
            context.teb,
            kind,
        )
    }

    /// ?_Lockit_dtor@_Lockit@std@@SAXH@Z: the legacy static unlock by kind.
    pub fn lockit_legacy_dtor_kind(context: &mut ServiceContext<'_>, kind: u32) -> Outcome<u64> {
        super::msvc_lockit::lockit_legacy_dtor_kind_typed(
            context.state,
            context.memory,
            context.teb,
            kind,
        )
    }

    /// ?_Lockit_ctor@_Lockit@std@@SAXPEAV12@@Z: the object form, slot zero.
    pub fn lockit_static_ctor_object(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::msvc_lockit::lockit_static_ctor_object_typed(
            context.state,
            context.memory,
            context.teb,
        )
    }

    /// ?_Lockit_ctor@_Lockit@std@@SAXPEAV12@H@Z: the object-and-kind form.
    pub fn lockit_static_ctor_object_kind(
        context: &mut ServiceContext<'_>,
        object: u64,
        kind: u32,
    ) -> Outcome<u64> {
        super::msvc_lockit::lockit_static_ctor_object_kind_typed(
            context.state,
            context.memory,
            context.teb,
            object,
            kind,
        )
    }

    /// ?_Lockit_dtor@_Lockit@std@@SAXPEAV12@@Z: the object form destructor.
    pub fn lockit_static_dtor_object(
        context: &mut ServiceContext<'_>,
        object: u64,
    ) -> Outcome<u64> {
        super::msvc_lockit::lockit_static_dtor_object_typed(
            context.state,
            context.memory,
            context.teb,
            object,
        )
    }

    /// ??0_Locinfo@std@@QEAA@HPEBD@Z: the locale object constructor.
    pub fn locinfo_ctor(
        context: &mut ServiceContext<'_>,
        this: u64,
        category: u32,
        name: u64,
    ) -> Outcome<u64> {
        super::msvc_lockit::locinfo_ctor_typed(context.memory, this, category, name)
    }

    /// ??1_Locinfo@std@@QEAA@XZ: the locale object destructor.
    pub fn locinfo_dtor(context: &mut ServiceContext<'_>, this: u64) -> Outcome<u64> {
        super::msvc_lockit::locinfo_dtor_typed(context.memory, this)
    }

    /// codecvt id provider: the lazy zero-initialized cell for one specialization.
    fn codecvt_id_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        index: usize,
    ) -> Result<u64, MemoryError> {
        let mut slots = state.codecvt_ids.lock().expect("codecvt id slots");
        if let Some(existing) = slots[index] {
            return Ok(existing);
        }
        let value = memory.map_heap_allocation(crate::memory::PROCESS_HEAP, 8)?;
        memory.write_u64(value, 0)?;
        slots[index] = Some(value);
        Ok(value)
    }

    /// The signed-char codecvt locale::id cell.
    pub fn codecvt_id_schar_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        codecvt_id_data(state, memory, 0)
    }

    /// The signed-char char16 codecvt locale::id cell.
    pub fn codecvt_id_schar16_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        codecvt_id_data(state, memory, 1)
    }

    /// The unsigned-char codecvt locale::id cell.
    pub fn codecvt_id_uchar_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        codecvt_id_data(state, memory, 2)
    }

    /// The unsigned-char char16 codecvt locale::id cell.
    pub fn codecvt_id_uchar16_data(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
    ) -> Result<u64, MemoryError> {
        codecvt_id_data(state, memory, 3)
    }
