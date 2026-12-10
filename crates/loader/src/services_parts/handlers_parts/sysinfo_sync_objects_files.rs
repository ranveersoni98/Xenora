    pub fn query_unbiased_interrupt_time(
        context: &mut ServiceContext<'_>,
        out: u64,
    ) -> Outcome<u64> {
        super::sysinfo::query_unbiased_interrupt_time_typed(context.state, context.memory, out)
    }

    pub fn system_time_to_filetime(
        context: &mut ServiceContext<'_>,
        system_time: u64,
        filetime: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::system_time_to_filetime_typed(
            context.state,
            context.memory,
            teb,
            system_time,
            filetime,
        )
    }

    pub fn filetime_to_system_time(
        context: &mut ServiceContext<'_>,
        filetime: u64,
        system_time: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::filetime_to_system_time_typed(
            context.state,
            context.memory,
            teb,
            filetime,
            system_time,
        )
    }

    pub fn get_computer_name_a(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::get_computer_name_a_typed(context.state, context.memory, teb, buffer, size)
    }

    pub fn global_memory_status_ex(context: &mut ServiceContext<'_>, address: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::global_memory_status_ex_typed(context.state, context.memory, teb, address)
    }

    pub fn get_version_ex_a(context: &mut ServiceContext<'_>, address: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::get_version_ex_a_typed(context.state, context.memory, teb, address)
    }

    pub fn get_logical_processor_information(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::get_logical_processor_information_typed(
            context.state,
            context.memory,
            teb,
            buffer,
            size,
        )
    }

    pub fn get_system_info(context: &mut ServiceContext<'_>, out: u64) -> Outcome<u64> {
        super::sysinfo::get_system_info_typed(context.state, context.memory, out)
    }

    pub fn get_active_processor_count(
        _context: &mut ServiceContext<'_>,
        group: u32,
    ) -> Outcome<u64> {
        super::sysinfo::get_active_processor_count_typed(u64::from(group))
    }

    pub fn get_system_time_precise_as_file_time(
        context: &mut ServiceContext<'_>,
        out: u64,
    ) -> Outcome<u64> {
        super::sysinfo::get_system_time_precise_as_file_time_typed(
            context.state,
            context.memory,
            out,
        )
    }

    pub fn get_system_time(context: &mut ServiceContext<'_>, out: u64) -> Outcome<u64> {
        super::sysinfo::get_system_time_typed(context.state, context.memory, out)
    }

    pub fn get_current_processor_number(_context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::sysinfo::get_current_processor_number_typed()
    }

    pub fn get_logical_processor_information_ex(
        context: &mut ServiceContext<'_>,
        relation: u32,
        buffer: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::get_logical_processor_information_ex_typed(
            context.state,
            context.memory,
            teb,
            u64::from(relation),
            buffer,
            size,
        )
    }

    pub fn get_process_affinity_mask(
        context: &mut ServiceContext<'_>,
        process: u64,
        process_mask: u64,
        system_mask: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::get_process_affinity_mask_typed(
            context.state,
            context.memory,
            teb,
            process,
            process_mask,
            system_mask,
        )
    }

    pub fn is_processor_feature_present(
        _context: &mut ServiceContext<'_>,
        feature: u32,
    ) -> Outcome<u64> {
        super::sysinfo::is_processor_feature_present_typed(u64::from(feature))
    }

    pub fn set_thread_affinity_mask(
        context: &mut ServiceContext<'_>,
        _thread: u64,
        mask: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::set_thread_affinity_mask_typed(context.state, teb, mask)
    }

    pub fn get_windows_directory_a(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        capacity: u32,
    ) -> Outcome<u64> {
        super::sysinfo::get_windows_directory_typed(
            context.memory,
            buffer,
            u64::from(capacity),
            "c:\\windows",
        )
    }

    pub fn get_computer_name_w(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::get_computer_name_w_typed(context.state, context.memory, teb, buffer, size)
    }

    pub fn get_system_directory_a(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        capacity: u32,
    ) -> Outcome<u64> {
        super::sysinfo::get_windows_directory_typed(
            context.memory,
            buffer,
            u64::from(capacity),
            "c:\\windows\\system32",
        )
    }

    pub fn get_version_ex_w(context: &mut ServiceContext<'_>, address: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::sysinfo::get_version_ex_w_typed(context.state, context.memory, teb, address)
    }

    pub fn create_semaphore_a(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        count: i32,
        maximum: i32,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_semaphore_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            count,
            maximum,
            name,
            false,
        )
    }

    pub fn create_semaphore_w(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        count: i32,
        maximum: i32,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_semaphore_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            count,
            maximum,
            name,
            true,
        )
    }

    pub fn create_semaphore_ex_a(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        count: i32,
        maximum: i32,
        name: u64,
        flags: u64,
        access: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_semaphore_ex_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            count,
            maximum,
            name,
            false,
            flags,
            access,
        )
    }

    pub fn create_semaphore_ex_w(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        count: i32,
        maximum: i32,
        name: u64,
        flags: u64,
        access: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_semaphore_ex_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            count,
            maximum,
            name,
            true,
            flags,
            access,
        )
    }

    pub fn open_semaphore_a(
        context: &mut ServiceContext<'_>,
        access: u64,
        inherit: u64,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::open_semaphore_typed(
            context.state,
            context.memory,
            teb,
            access,
            inherit,
            name,
            false,
        )
    }

    pub fn open_semaphore_w(
        context: &mut ServiceContext<'_>,
        access: u64,
        inherit: u64,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::open_semaphore_typed(
            context.state,
            context.memory,
            teb,
            access,
            inherit,
            name,
            true,
        )
    }

    pub fn release_semaphore(
        context: &mut ServiceContext<'_>,
        handle: u64,
        amount: i32,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::release_semaphore_typed(
            context.state,
            context.memory,
            teb,
            handle,
            amount,
            output,
        )
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn get_security_info(
        context: &mut ServiceContext<'_>,
        handle: u64,
        _object_type: u64,
        requested: u64,
        owner_out: u64,
        group_out: u64,
        dacl_out: u64,
        sacl_out: u64,
        descriptor_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::get_security_info_typed(
            context.state,
            context.memory,
            teb,
            handle,
            requested,
            owner_out,
            group_out,
            dacl_out,
            sacl_out,
            descriptor_out,
        )
    }

    pub fn create_event_ex(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        name: u64,
        flags: u64,
        access: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_event_ex_typed(context.state, teb, attributes, name, flags, access)
    }

    pub fn set_event(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::events::set_or_reset_event_typed(context.state, teb, handle, true)
    }

    pub fn create_event_w200(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        manual_reset: u64,
        signaled: u64,
        name: u64,
    ) -> Outcome<u64> {
        let flags = u32::from(manual_reset as u32 != 0) | 2 * u32::from(signaled as u32 != 0);
        super::events::create_named_event200(
            context.state,
            context.memory,
            context.teb,
            attributes,
            name,
            flags,
            super::events::EVENT_ALL_ACCESS,
        )
    }
    pub fn create_event_ex_w200(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        name: u64,
        flags: u64,
        access: u64,
    ) -> Outcome<u64> {
        super::events::create_named_event200(
            context.state,
            context.memory,
            context.teb,
            attributes,
            name,
            flags as u32,
            access as u32,
        )
    }

    pub fn create_event(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        manual_reset: u64,
        signaled: u64,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_event_typed(
            context.state,
            teb,
            attributes,
            manual_reset,
            signaled,
            name,
        )
    }

    pub fn reset_event(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::events::set_or_reset_event_typed(context.state, teb, handle, false)
    }

    pub fn release_mutex(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::events::release_mutex_typed(context.state, teb, handle)
    }

    pub fn create_mutex_ex_a(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        name: u64,
        flags: u64,
        access: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_mutex_ex_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            name,
            flags,
            access,
            false,
        )
    }

    pub fn create_mutex_a(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        initial_owner: u64,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_mutex_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            initial_owner,
            name,
            false,
        )
    }

    pub fn create_mutex_w(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        initial_owner: u64,
        name: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_mutex_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            initial_owner,
            name,
            true,
        )
    }

    pub fn create_mutex_ex_w(
        context: &mut ServiceContext<'_>,
        attributes: u64,
        name: u64,
        flags: u64,
        access: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::events::create_mutex_ex_typed(
            context.state,
            context.memory,
            teb,
            attributes,
            name,
            flags,
            access,
            true,
        )
    }

    pub fn get_disk_free_space_ex(
        context: &mut ServiceContext<'_>,
        _root: u64,
        free_to_user: u64,
        total: u64,
        total_free: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_disk_free_space_ex_typed(
            context.state,
            context.memory,
            teb,
            free_to_user,
            total,
            total_free,
        )
    }

    pub fn set_handle_information(
        context: &mut ServiceContext<'_>,
        handle: u64,
        _mask: u64,
        _flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_handle_information_typed(context.state, teb, handle)
    }

    pub fn get_logical_drives(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let _ = context;
        super::files::get_logical_drives_typed()
    }

    pub fn get_drive_type(context: &mut ServiceContext<'_>, _root: u64) -> Outcome<u64> {
        let _ = context;
        super::files::get_drive_type_typed()
    }

    pub fn get_file_size(
        context: &mut ServiceContext<'_>,
        handle: u64,
        high_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_size_typed(context.state, context.memory, teb, handle, high_out)
    }

    pub fn flush_file_buffers(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::flush_file_buffers_typed(context.state, teb, handle)
    }

    pub fn get_file_size_ex(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_size_ex_typed(context.state, context.memory, teb, handle, output)
    }

    pub fn get_file_time(
        context: &mut ServiceContext<'_>,
        handle: u64,
        creation_out: u64,
        access_out: u64,
        write_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_time_typed(
            context.state,
            context.memory,
            teb,
            handle,
            creation_out,
            access_out,
            write_out,
        )
    }

    pub fn set_file_attributes_w(
        context: &mut ServiceContext<'_>,
        path: u64,
        attributes: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_file_attributes_typed(
            context.state,
            context.memory,
            teb,
            path,
            attributes,
            false,
        )
    }

    pub fn get_file_attributes_w(context: &mut ServiceContext<'_>, path: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_attributes_typed(context.state, context.memory, teb, path, false)
    }

    pub fn get_file_attributes_a(context: &mut ServiceContext<'_>, path: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_attributes_typed(context.state, context.memory, teb, path, true)
    }

    pub fn get_file_attributes_ex_w(
        context: &mut ServiceContext<'_>,
        path: u64,
        class: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_attributes_ex_typed(
            context.state,
            context.memory,
            teb,
            path,
            class,
            output,
            false,
        )
    }

    pub fn set_file_attributes_a(
        context: &mut ServiceContext<'_>,
        path: u64,
        attributes: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_file_attributes_typed(
            context.state,
            context.memory,
            teb,
            path,
            attributes,
            true,
        )
    }

    pub fn get_file_attributes_ex_a(
        context: &mut ServiceContext<'_>,
        path: u64,
        class: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_attributes_ex_typed(
            context.state,
            context.memory,
            teb,
            path,
            class,
            output,
            true,
        )
    }

    pub fn find_volume_close(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_close_typed(context.state, teb, handle)
    }

    pub fn find_close(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_close_typed(context.state, teb, handle)
    }

    pub fn set_file_time(
        context: &mut ServiceContext<'_>,
        handle: u64,
        creation: u64,
        access: u64,
        write: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_file_time_typed(
            context.state,
            context.memory,
            teb,
            handle,
            creation,
            access,
            write,
        )
    }

    pub fn set_system_time(context: &mut ServiceContext<'_>, _time: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_system_time_typed(context.state, teb)
    }

    pub fn move_file_ex_w(
        context: &mut ServiceContext<'_>,
        source: u64,
        target: u64,
        flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::move_file_ex_typed(
            context.state,
            context.memory,
            teb,
            source,
            target,
            flags,
            false,
        )
    }

    pub fn move_file_ex_a(
        context: &mut ServiceContext<'_>,
        source: u64,
        target: u64,
        flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::move_file_ex_typed(
            context.state,
            context.memory,
            teb,
            source,
            target,
            flags,
            true,
        )
    }

    pub fn remove_directory_w(context: &mut ServiceContext<'_>, path: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::remove_directory_typed(context.state, context.memory, teb, path, false)
    }

    pub fn move_file_a(context: &mut ServiceContext<'_>, source: u64, target: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::move_file_typed(context.state, context.memory, teb, source, target, true)
    }

    pub fn create_directory_w(
        context: &mut ServiceContext<'_>,
        path: u64,
        security: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_directory_typed(
            context.state,
            context.memory,
            teb,
            path,
            security,
            false,
        )
    }

    pub fn delete_file_w(context: &mut ServiceContext<'_>, path: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::delete_file_typed(context.state, context.memory, teb, path)
    }

    pub fn move_file_w(context: &mut ServiceContext<'_>, source: u64, target: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::move_file_typed(context.state, context.memory, teb, source, target, false)
    }

    pub fn create_directory_a(
        context: &mut ServiceContext<'_>,
        path: u64,
        security: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_directory_typed(
            context.state,
            context.memory,
            teb,
            path,
            security,
            true,
        )
    }

    pub fn remove_directory_a(context: &mut ServiceContext<'_>, path: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::remove_directory_typed(context.state, context.memory, teb, path, true)
    }

    pub fn unlock_file(
        context: &mut ServiceContext<'_>,
        handle: u64,
        offset_low: u64,
        offset_high: u64,
        length_low: u64,
        length_high: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::lock_file_plain_typed(
            context.state,
            teb,
            handle,
            offset_low,
            offset_high,
            length_low,
            length_high,
            true,
        )
    }

    pub fn lock_file(
        context: &mut ServiceContext<'_>,
        handle: u64,
        offset_low: u64,
        offset_high: u64,
        length_low: u64,
        length_high: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::lock_file_plain_typed(
            context.state,
            teb,
            handle,
            offset_low,
            offset_high,
            length_low,
            length_high,
            false,
        )
    }

    pub fn lock_file_ex(
        context: &mut ServiceContext<'_>,
        handle: u64,
        flags: u64,
        _reserved: u64,
        length_low: u64,
        length_high: u64,
        overlapped: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::lock_file_ex_typed(
            context.state,
            context.memory,
            teb,
            handle,
            flags,
            length_low,
            length_high,
            overlapped,
        )
    }

    pub fn unlock_file_ex(
        context: &mut ServiceContext<'_>,
        handle: u64,
        _reserved: u64,
        length_low: u64,
        length_high: u64,
        overlapped: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::unlock_file_ex_typed(
            context.state,
            context.memory,
            teb,
            handle,
            length_low,
            length_high,
            overlapped,
        )
    }

    pub fn peek_named_pipe(
        context: &mut ServiceContext<'_>,
        handle: u64,
        buffer: u64,
        buffer_size: u64,
        copied_out: u64,
        total_out: u64,
        left_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::peek_named_pipe_typed(
            context.state,
            context.memory,
            teb,
            handle,
            buffer,
            buffer_size,
            copied_out,
            total_out,
            left_out,
        )
    }

    pub fn set_file_pointer(
        context: &mut ServiceContext<'_>,
        handle: u64,
        low: u64,
        high_ptr: u64,
        method: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_file_pointer_typed(
            context.state,
            context.memory,
            teb,
            handle,
            low,
            high_ptr,
            method,
        )
    }

    pub fn set_file_pointer_ex(
        context: &mut ServiceContext<'_>,
        handle: u64,
        distance: u64,
        output: u64,
        method: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_file_pointer_ex_typed(
            context.state,
            context.memory,
            teb,
            handle,
            distance,
            output,
            method,
        )
    }

    pub fn set_end_of_file(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::set_end_of_file_typed(context.state, teb, handle)
    }
