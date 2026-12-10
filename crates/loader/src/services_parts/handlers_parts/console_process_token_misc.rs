    /// WriteConsoleOutputW transfers wide caller cells into the clipped screen rectangle.
    pub fn write_console_output_w(
        context: &mut ServiceContext<'_>,
        console: u64,
        buffer: u64,
        dimensions: u64,
        origin: u64,
        region: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::console_output_transfer_typed(
            context.state,
            teb,
            context.memory,
            console,
            buffer,
            dimensions,
            origin,
            region,
            true,
            false,
        )
    }

    /// WriteConsoleOutputA transfers narrow caller cells into the clipped screen rectangle.
    pub fn write_console_output_a(
        context: &mut ServiceContext<'_>,
        console: u64,
        buffer: u64,
        dimensions: u64,
        origin: u64,
        region: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::console_output_transfer_typed(
            context.state,
            teb,
            context.memory,
            console,
            buffer,
            dimensions,
            origin,
            region,
            true,
            true,
        )
    }

    /// ReadConsoleOutputW transfers the clipped screen rectangle into wide caller cells.
    pub fn read_console_output_w(
        context: &mut ServiceContext<'_>,
        console: u64,
        buffer: u64,
        dimensions: u64,
        origin: u64,
        region: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::console_output_transfer_typed(
            context.state,
            teb,
            context.memory,
            console,
            buffer,
            dimensions,
            origin,
            region,
            false,
            false,
        )
    }

    /// ReadConsoleOutputA transfers the clipped screen rectangle into narrow caller cells.
    pub fn read_console_output_a(
        context: &mut ServiceContext<'_>,
        console: u64,
        buffer: u64,
        dimensions: u64,
        origin: u64,
        region: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::console_output_transfer_typed(
            context.state,
            teb,
            context.memory,
            console,
            buffer,
            dimensions,
            origin,
            region,
            false,
            false,
        )
    }

    pub fn set_console_cursor_position(
        context: &mut ServiceContext<'_>,
        handle: u64,
        position: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::set_console_cursor_position_typed(context.state, teb, handle, position)
    }

    pub fn set_console_active_screen_buffer(
        context: &mut ServiceContext<'_>,
        handle: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::set_console_active_screen_buffer_typed(context.state, teb, handle)
    }

    pub fn get_console_screen_buffer_info(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::get_console_screen_buffer_info_typed(
            context.state,
            context.memory,
            teb,
            handle,
            output,
        )
    }

    pub fn fill_console_output_attribute(
        context: &mut ServiceContext<'_>,
        handle: u64,
        value: u64,
        count: u64,
        position: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::fill_console_output_typed(
            context.state,
            context.memory,
            teb,
            handle,
            value,
            count,
            position,
            output,
            true,
        )
    }

    pub fn set_console_text_attribute(
        context: &mut ServiceContext<'_>,
        handle: u64,
        attribute: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::set_console_text_attribute_typed(context.state, teb, handle, attribute)
    }

    pub fn set_console_screen_buffer_size(
        context: &mut ServiceContext<'_>,
        handle: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::set_console_screen_buffer_size_typed(context.state, teb, handle, size)
    }

    pub fn fill_console_output_character(
        context: &mut ServiceContext<'_>,
        handle: u64,
        value: u64,
        count: u64,
        position: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::fill_console_output_typed(
            context.state,
            context.memory,
            teb,
            handle,
            value,
            count,
            position,
            output,
            false,
        )
    }

    pub fn create_console_screen_buffer(
        context: &mut ServiceContext<'_>,
        access: u64,
        share: u64,
        security: u64,
        flags: u64,
        reserved: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (access, share);
        super::console::create_console_screen_buffer_typed(
            context.state,
            context.memory,
            teb,
            security,
            flags,
            reserved,
        )
    }

    pub fn set_console_cp(context: &mut ServiceContext<'_>, codepage: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::console::set_console_cp_typed(context.state, teb, codepage)
    }

    pub fn peek_console_input(
        context: &mut ServiceContext<'_>,
        handle: u64,
        buffer: u64,
        length: u64,
        count_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (buffer, length);
        super::console::peek_console_input_typed(
            context.state,
            context.memory,
            teb,
            handle,
            count_out,
        )
    }

    pub fn set_console_ctrl_handler(
        context: &mut ServiceContext<'_>,
        handler: u64,
        add: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::set_console_ctrl_handler_typed(context.state, teb, handler, add)
    }

    pub fn set_console_output_cp(context: &mut ServiceContext<'_>, codepage: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::console::set_console_cp_typed(context.state, teb, codepage)
    }

    pub fn generate_console_ctrl_event(
        context: &mut ServiceContext<'_>,
        event: u64,
        process_group: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (event, process_group);
        super::console::generate_console_ctrl_event_typed(context.state, teb)
    }

    pub fn get_number_of_console_input_events(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::console::get_number_of_console_input_events_typed(
            context.state,
            context.memory,
            teb,
            handle,
            output,
        )
    }

    pub fn read_console_input(
        context: &mut ServiceContext<'_>,
        handle: u64,
        buffer: u64,
        length: u64,
        count_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (handle, buffer, length, count_out);
        super::console::read_console_input_typed(context.state, teb)
    }

    pub fn get_thread_group_affinity(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::threads::get_thread_group_affinity_typed(
            context.state,
            context.memory,
            teb,
            handle,
            output,
        )
    }

    pub fn set_thread_group_affinity(
        context: &mut ServiceContext<'_>,
        handle: u64,
        requested: u64,
        previous: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::threads::set_thread_group_affinity_typed(
            context.state,
            context.memory,
            teb,
            handle,
            requested,
            previous,
        )
    }

    pub fn get_process_id_of_thread(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::threads::get_process_id_of_thread_typed(context.state, teb, handle)
    }

    pub fn get_current_thread_stack_limits(
        context: &mut ServiceContext<'_>,
        low_out: u64,
        high_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::threads::get_current_thread_stack_limits_typed(
            context.memory,
            teb,
            low_out,
            high_out,
        )
    }

    pub fn open_process(
        context: &mut ServiceContext<'_>,
        access: u64,
        inherit: u64,
        pid: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (access, inherit);
        super::process::open_process_typed(context.state, teb, pid)
    }

    pub fn get_process_times(
        context: &mut ServiceContext<'_>,
        handle: u64,
        creation_out: u64,
        exit_out: u64,
        kernel_out: u64,
        user_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::process::get_process_times_typed(
            context.state,
            context.memory,
            teb,
            handle,
            creation_out,
            exit_out,
            kernel_out,
            user_out,
        )
    }

    pub fn read_process_memory(
        context: &mut ServiceContext<'_>,
        handle: u64,
        source: u64,
        dest: u64,
        count: u64,
        read_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::process::read_process_memory_typed(
            context.state,
            context.memory,
            teb,
            handle,
            source,
            dest,
            count,
            read_out,
        )
    }

    pub fn is_wow64_process(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = handle;
        super::process::is_wow64_process_typed(context.state, context.memory, teb, output)
    }

    pub fn duplicate_token(
        context: &mut ServiceContext<'_>,
        token: u64,
        level: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::duplicate_token_typed(context.state, context.memory, teb, token, level, output)
    }

    pub fn open_process_token(
        context: &mut ServiceContext<'_>,
        process: u64,
        access: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::open_process_token_typed(context.state, context.memory, teb, process, access, output)
    }

    pub fn check_token_membership(
        context: &mut ServiceContext<'_>,
        token: u64,
        sid: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::check_token_membership_typed(
            context.state,
            context.memory,
            teb,
            token,
            sid,
            output,
        )
    }

    pub fn set_token_information(
        context: &mut ServiceContext<'_>,
        token: u64,
        _class: u64,
        _info: u64,
        _length: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::set_token_information_typed(context.state, teb, token)
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn access_check(
        context: &mut ServiceContext<'_>,
        descriptor: u64,
        token: u64,
        desired: u64,
        mapping: u64,
        privilege_set: u64,
        privilege_length: u64,
        granted_out: u64,
        status_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::access_check_typed(
            context.state,
            context.memory,
            teb,
            descriptor,
            token,
            desired,
            mapping,
            privilege_set,
            privilege_length,
            granted_out,
            status_out,
        )
    }

    pub fn get_token_information(
        context: &mut ServiceContext<'_>,
        token: u64,
        class: u64,
        output: u64,
        length: u64,
        return_length: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::get_token_information_typed(
            context.state,
            context.memory,
            teb,
            token,
            class,
            output,
            length,
            return_length,
        )
    }

    pub fn equal_sid(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<u64> {
        super::advapi::equal_sid_typed(context.memory, left, right)
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn device_io_control(
        context: &mut ServiceContext<'_>,
        handle: u64,
        code: u64,
        in_buffer: u64,
        in_size: u64,
        out_buffer: u64,
        out_size: u64,
        returned: u64,
        overlapped: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (in_buffer, in_size, overlapped);
        super::files::device_io_control_typed(
            context.state,
            teb,
            context.memory,
            handle,
            code,
            out_buffer,
            out_size,
            returned,
        )
    }

    pub fn fls_free(
        state: &Arc<ServicesState>,
        _memory: &mut GuestMemory,
        teb: u64,
        _scratch: u64,
        index: u32,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::synch::fls_free(state, teb, index)
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn qsort(
        _state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        _teb: u64,
        _scratch: u64,
        base: u64,
        count: u64,
        width: u64,
        compare: u64,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::qsort_typed(memory, base, count, width, compare)
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn qsort_s(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        teb: u64,
        scratch: u64,
        base: u64,
        count: u64,
        width: u64,
        compare: u64,
        context: u64,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::qsort_s_typed(
            state, memory, teb, scratch, base, count, width, compare, context,
        )
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn bsearch(
        _state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        _teb: u64,
        _scratch: u64,
        key: u64,
        base: u64,
        count: u64,
        width: u64,
        compare: u64,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::bsearch_typed(memory, key, base, count, width, compare)
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn bsearch_s(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        teb: u64,
        scratch: u64,
        key: u64,
        base: u64,
        count: u64,
        width: u64,
        compare: u64,
        context: u64,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::bsearch_s_typed(
            state, memory, teb, scratch, key, base, count, width, compare, context,
        )
    }

    pub fn cexit(
        state: &Arc<ServicesState>,
        _memory: &mut GuestMemory,
        _teb: u64,
        _scratch: u64,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::cexit_typed(state)
    }

    pub fn exit(
        state: &Arc<ServicesState>,
        _memory: &mut GuestMemory,
        _teb: u64,
        _scratch: u64,
        status: u32,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::exit_typed(state, status)
    }

    pub fn initterm(
        _state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        _teb: u64,
        _scratch: u64,
        first: u64,
        last: u64,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::initterm_typed(memory, first, last, false)
    }

    pub fn initterm_e(
        _state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        _teb: u64,
        _scratch: u64,
        first: u64,
        last: u64,
    ) -> Result<crate::imports::CallbackStart, ExitReason> {
        super::crt_callbacks::initterm_typed(memory, first, last, true)
    }

    /// InitOnceInitialize: zero the caller's cell.
    pub fn init_once_initialize(context: &mut ServiceContext<'_>, once: u64) -> Outcome<()> {
        super::synch::init_once_initialize(context.state, context.memory, once)
    }

    /// InitOnceBeginInitialize: begin or observe the initialization.
    pub fn init_once_begin_initialize(
        context: &mut ServiceContext<'_>,
        once: u64,
        flags: u32,
        pending: u64,
        context_out: u64,
    ) -> Outcome<u32> {
        super::synch::init_once_begin_initialize(
            context.state,
            context.memory,
            context.teb,
            once,
            flags,
            pending,
            context_out,
        )
    }

    /// InitOnceComplete: finish the pending initialization the caller owns.
    pub fn init_once_complete(
        context: &mut ServiceContext<'_>,
        once: u64,
        flags: u32,
        context_value: u64,
    ) -> Outcome<u32> {
        super::synch::init_once_complete(
            context.state,
            context.memory,
            context.teb,
            once,
            flags,
            context_value,
        )
    }

    /// InitOnceExecuteOnce: the callback form - run the initializer through
    /// the task machinery when the cell is fresh.
    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn init_once_execute_once(
        state: &Arc<ServicesState>,
        memory: &mut crate::memory::GuestMemory,
        teb: u64,
        scratch: u64,
        once: u64,
        initializer: u64,
        parameter: u64,
        context_out: u64,
    ) -> Result<crate::imports::CallbackStart, crate::cpu::ExitReason> {
        super::synch::init_once_execute_once(
            state,
            memory,
            teb,
            scratch,
            once,
            initializer,
            parameter,
            context_out,
        )
    }

    /// InitializeSListHead resets the header.
    pub fn initialize_slist_head(context: &mut ServiceContext<'_>, header: u64) -> Outcome<u64> {
        super::synch::initialize_slist_head_typed(context.memory, header)
    }

    /// QueryDepthSList answers the depth field.
    pub fn query_depth_slist(context: &mut ServiceContext<'_>, header: u64) -> Outcome<u64> {
        super::synch::query_depth_slist_typed(context.memory, header)
    }

    /// InterlockedPushEntrySList pushes one entry.
    pub fn interlocked_push_entry_slist(
        context: &mut ServiceContext<'_>,
        header: u64,
        entry: u64,
    ) -> Outcome<u64> {
        super::synch::interlocked_push_entry_slist_typed(
            context.state,
            context.memory,
            header,
            entry,
        )
    }

    /// InterlockedPopEntrySList pops one entry, answering null when empty.
    pub fn interlocked_pop_entry_slist(
        context: &mut ServiceContext<'_>,
        header: u64,
    ) -> Outcome<u64> {
        super::synch::interlocked_pop_entry_slist_typed(context.state, context.memory, header)
    }

    /// InterlockedFlushSList removes every entry.
    pub fn interlocked_flush_slist(context: &mut ServiceContext<'_>, header: u64) -> Outcome<u64> {
        super::synch::interlocked_flush_slist_typed(context.state, context.memory, header)
    }

    /// CopyFileW copies the file.
    pub fn copy_file_w(
        context: &mut ServiceContext<'_>,
        source: u64,
        target: u64,
        fail_if_exists: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::copy_file_typed(
            context.state,
            context.memory,
            teb,
            source,
            target,
            fail_if_exists,
            false,
        )
    }

    /// CopyFileA copies the file.
    pub fn copy_file_a(
        context: &mut ServiceContext<'_>,
        source: u64,
        target: u64,
        fail_if_exists: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::copy_file_typed(
            context.state,
            context.memory,
            teb,
            source,
            target,
            fail_if_exists,
            true,
        )
    }

    /// GetTempFileNameA creates the uniquely named empty file.
    pub fn get_temp_file_name_a(
        context: &mut ServiceContext<'_>,
        directory: u64,
        prefix: u64,
        unique: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_temp_file_name_typed(
            context.state,
            context.memory,
            teb,
            directory,
            prefix,
            unique,
            output,
        )
    }
