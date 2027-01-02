    /// CreateFileW opens or creates the wide path through the shared core.
    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn create_file_w(
        context: &mut ServiceContext<'_>,
        path: u64,
        access: u32,
        share: u32,
        security: u64,
        disposition: u32,
        flags: u32,
        template: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_file_typed(
            context.state,
            teb,
            context.memory,
            path,
            access,
            share,
            security,
            disposition,
            flags,
            template,
            false,
        )
    }

    /// CreateFileA opens or creates the narrow path through the shared core.
    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn create_file_a(
        context: &mut ServiceContext<'_>,
        path: u64,
        access: u32,
        share: u32,
        security: u64,
        disposition: u32,
        flags: u32,
        template: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_file_typed(
            context.state,
            teb,
            context.memory,
            path,
            access,
            share,
            security,
            disposition,
            flags,
            template,
            true,
        )
    }

    /// CreateFile2(path, access, share, disposition, params) opens through
    /// the shared core. `CREATEFILE2_EXTENDED_PARAMETERS` layout: dwSize
    /// (u32 @0), dwFileAttributes (u32 @4, carries FILE_FLAG_OVERLAPPED),
    /// dwSecurityQosFlags (u32 @8), hTemplateFile (handle @16). A null
    /// params pointer means the plain defaults.
    pub fn create_file2(
        context: &mut ServiceContext<'_>,
        path: u64,
        access: u32,
        share: u32,
        disposition: u32,
        params: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let (flags, template) = if params == 0 {
            (0, 0)
        } else {
            let flags = context
                .memory
                .read_u32(params + 4)
                .map_err(crate::cpu::ExitReason::MemoryFault)?;
            let template = context
                .memory
                .read_u64(params + 16)
                .map_err(crate::cpu::ExitReason::MemoryFault)?;
            (flags, template)
        };
        super::files::create_file_typed(
            context.state,
            teb,
            context.memory,
            path,
            access,
            share,
            0,
            disposition,
            flags,
            template,
            false,
        )
    }

    /// RegOpenKeyW answers the legacy wide open of the current-user hive.
    pub fn reg_open_key_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_open_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            0,
            0,
            output,
            true,
            true,
        )
    }

    /// RegOpenKeyExW answers the wide open of the current-user hive.
    pub fn reg_open_key_ex_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        reserved: u64,
        sam: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_open_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            reserved,
            sam,
            output,
            false,
            true,
        )
    }

    /// RegOpenKeyExA answers the narrow open of the current-user hive.
    pub fn reg_open_key_ex_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        reserved: u64,
        sam: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_open_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            reserved,
            sam,
            output,
            false,
            false,
        )
    }

    /// RegCreateKeyExW creates the missing keys of the path.
    #[allow(clippy::too_many_arguments)]
    pub fn reg_create_key_ex_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        subkey: u64,
        reserved: u64,
        class: u64,
        options: u64,
        access: u64,
        security: u64,
        output: u64,
        disposition: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = class;
        super::registry::reg_create_typed(
            context.state,
            teb,
            context.memory,
            key,
            subkey,
            reserved,
            options,
            access,
            security,
            output,
            disposition,
        )
    }

    /// RegSetValueExW stores the dword value under the canonicalized name.
    pub fn reg_set_value_ex_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        name: u64,
        reserved: u64,
        value_type: u64,
        data: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_set_typed(
            context.state,
            teb,
            context.memory,
            key,
            name,
            reserved,
            value_type,
            data,
            size,
        )
    }

    /// RegQueryValueExW answers the type, size and data of the wide value.
    pub fn reg_query_value_ex_w(
        context: &mut ServiceContext<'_>,
        key: u64,
        name: u64,
        reserved: u64,
        type_out: u64,
        data: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_query_typed(
            context.state,
            teb,
            context.memory,
            key,
            name,
            reserved,
            type_out,
            data,
            size,
            true,
        )
    }

    /// RegQueryValueExA answers the type, size and data of the narrow value.
    pub fn reg_query_value_ex_a(
        context: &mut ServiceContext<'_>,
        key: u64,
        name: u64,
        reserved: u64,
        type_out: u64,
        data: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::registry::reg_query_typed(
            context.state,
            teb,
            context.memory,
            key,
            name,
            reserved,
            type_out,
            data,
            size,
            false,
        )
    }

    /// RegCloseKey releases the handle and answers the error directly.
    pub fn reg_close_key(context: &mut ServiceContext<'_>, key: u64) -> Outcome<u64> {
        Ok(super::registry::reg_close_typed(context.state, key))
    }

    /// SubmitFixtureTask: queue the squaring fixture task.
    pub fn submit_fixture_task(
        context: &mut ServiceContext<'_>,
        input: u64,
        deadline_ms: u64,
    ) -> Outcome<u64> {
        super::task_fixture::submit_fixture_task(context.state, context.teb, input, deadline_ms)
    }

    /// CancelFixtureTask: cancel the fixture task.
    pub fn cancel_fixture_task(context: &mut ServiceContext<'_>, id: u64) -> Outcome<u64> {
        super::task_fixture::cancel_fixture_task(context.state, id)
    }

    /// DispatchFixtureWork: run the due fixture work items.
    pub fn dispatch_fixture_work(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::task_fixture::dispatch_fixture_work(context.state)
    }

    /// DispatchFixtureBackground: start the due fixture background items.
    pub fn dispatch_fixture_background(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::task_fixture::dispatch_fixture_background(context.state, context.teb)
    }

    /// DispatchFixtureCompletion: deliver one fixture completion record.
    pub fn dispatch_fixture_completion(
        context: &mut ServiceContext<'_>,
        output: u64,
    ) -> Outcome<u64> {
        super::task_fixture::dispatch_fixture_completion(
            context.state,
            context.memory,
            context.teb,
            output,
        )
    }

    /// ReadFile transfers bytes from the file or pipe at its position.
    pub fn read_file(
        context: &mut ServiceContext<'_>,
        file: u64,
        buffer: u64,
        count: u32,
        transferred: u64,
        overlapped: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let result = super::files::read_write_file_typed(
            context.state,
            teb,
            context.memory,
            file,
            buffer,
            count,
            transferred,
            overlapped,
            false,
        );
        if matches!(result, Ok(0)) && std::env::var_os("XENORA_CXI_IO_TRACE").is_some() {
            let offset = overlapped.checked_add(16).filter(|_| overlapped != 0)
                .and_then(|address| context.memory.read_u64(address).ok());
            let error = context.state.last_error(teb);
            eprintln!("[phoenix-cxi] ReadFile failed teb={teb:#x} handle={file:#x} buffer={buffer:#x} requested={count} offset={offset:x?} error={error}");
        }
        result
    }

    /// WriteFile transfers bytes into the file or pipe at its position.
    pub fn write_file(
        context: &mut ServiceContext<'_>,
        file: u64,
        buffer: u64,
        count: u32,
        transferred: u64,
        overlapped: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::read_write_file_typed(
            context.state,
            teb,
            context.memory,
            file,
            buffer,
            count,
            transferred,
            overlapped,
            true,
        )
    }

    /// _fullpath resolves the narrow CRT form with the errno contract.
    pub fn crt_fullpath(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        input: u64,
        size: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::crt_fullpath_typed(context.state, teb, context.memory, buffer, input, size)
    }

    /// _findfirst64i32 opens the CRT search snapshot in the mingw layout.
    pub fn crt_findfirst(
        context: &mut ServiceContext<'_>,
        input: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::crt_findfirst_typed(context.state, teb, context.memory, input, output)
    }

    /// _findnext64i32 answers the next entry of the CRT search snapshot.
    pub fn crt_findnext(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::crt_findnext_typed(context.state, teb, context.memory, handle, output)
    }

    /// _findclose releases the CRT search snapshot.
    pub fn crt_findclose(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::crt_findclose_typed(context.state, teb, context.memory, handle)
    }

    /// FindFirstVolumeW opens the volume enumeration in the wide width.
    pub fn find_first_volume_w(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_first_volume_typed(
            context.state,
            context.memory,
            teb,
            buffer,
            capacity,
            true,
        )
    }

    /// FindFirstVolumeA opens the volume enumeration in the narrow width.
    pub fn find_first_volume_a(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_first_volume_typed(
            context.state,
            context.memory,
            teb,
            buffer,
            capacity,
            false,
        )
    }

    /// FindNextVolume ends the one-volume enumeration.
    pub fn find_next_volume(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_next_volume_typed(context.state, teb, handle)
    }

    /// GetVolumeInformationW returns fixed volume facts in the wide width.
    #[allow(clippy::too_many_arguments)]
    pub fn get_volume_information_w(
        context: &mut ServiceContext<'_>,
        root: u64,
        label: u64,
        label_capacity: u64,
        serial_out: u64,
        component_out: u64,
        flags_out: u64,
        fs: u64,
        fs_capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_volume_information_typed(
            context.state,
            context.memory,
            teb,
            root,
            label,
            label_capacity,
            serial_out,
            component_out,
            flags_out,
            fs,
            fs_capacity,
            true,
        )
    }

    /// GetVolumeInformationA returns fixed volume facts in the narrow width.
    #[allow(clippy::too_many_arguments)]
    pub fn get_volume_information_a(
        context: &mut ServiceContext<'_>,
        root: u64,
        label: u64,
        label_capacity: u64,
        serial_out: u64,
        component_out: u64,
        flags_out: u64,
        fs: u64,
        fs_capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_volume_information_typed(
            context.state,
            context.memory,
            teb,
            root,
            label,
            label_capacity,
            serial_out,
            component_out,
            flags_out,
            fs,
            fs_capacity,
            false,
        )
    }

    /// GetVolumeNameForVolumeMountPointW translates the mount point in the wide width.
    pub fn get_volume_name_for_mount_point_w(
        context: &mut ServiceContext<'_>,
        point: u64,
        out: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_volume_name_for_mount_point_typed(
            context.state,
            context.memory,
            teb,
            point,
            out,
            capacity,
            true,
        )
    }

    /// GetVolumeNameForVolumeMountPointA translates the mount point in the narrow width.
    pub fn get_volume_name_for_mount_point_a(
        context: &mut ServiceContext<'_>,
        point: u64,
        out: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_volume_name_for_mount_point_typed(
            context.state,
            context.memory,
            teb,
            point,
            out,
            capacity,
            false,
        )
    }

    /// GetVolumePathNamesForVolumeNameW answers the one mounting in the wide width.
    pub fn get_volume_path_names_w(
        context: &mut ServiceContext<'_>,
        name: u64,
        out: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_volume_path_names_typed(
            context.state,
            context.memory,
            teb,
            name,
            out,
            capacity,
            true,
        )
    }

    /// GetVolumePathNamesForVolumeNameA answers the one mounting in the narrow width.
    pub fn get_volume_path_names_a(
        context: &mut ServiceContext<'_>,
        name: u64,
        out: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_volume_path_names_typed(
            context.state,
            context.memory,
            teb,
            name,
            out,
            capacity,
            false,
        )
    }

    /// GetDiskFreeSpaceA answers the volume budget in the narrow width.
    pub fn get_disk_free_space_a(
        context: &mut ServiceContext<'_>,
        root: u64,
        sectors_out: u64,
        bytes_out: u64,
        free_out: u64,
        total_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_disk_free_space_typed(
            context.state,
            context.memory,
            teb,
            root,
            sectors_out,
            bytes_out,
            free_out,
            total_out,
            true,
        )
    }

    /// GetDiskFreeSpaceW answers the volume budget in the wide width.
    pub fn get_disk_free_space_w(
        context: &mut ServiceContext<'_>,
        root: u64,
        sectors_out: u64,
        bytes_out: u64,
        free_out: u64,
        total_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_disk_free_space_typed(
            context.state,
            context.memory,
            teb,
            root,
            sectors_out,
            bytes_out,
            free_out,
            total_out,
            false,
        )
    }

    /// FindFirstFileW opens a search snapshot of the directory, wide form.
    pub fn find_first_file_w(
        context: &mut ServiceContext<'_>,
        input: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_first_file_typed(
            context.state,
            teb,
            context.memory,
            input,
            output,
            false,
        )
    }

    /// FindFirstFileA opens a search snapshot of the directory, narrow form.
    pub fn find_first_file_a(
        context: &mut ServiceContext<'_>,
        input: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_first_file_typed(context.state, teb, context.memory, input, output, true)
    }

    /// FindFirstFileExW opens a filtered search snapshot, wide form.
    pub fn find_first_file_ex_w(
        context: &mut ServiceContext<'_>,
        input: u64,
        level: u64,
        output: u64,
        search_op: u64,
        filter: u64,
        flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (filter, flags);
        super::files::find_first_file_ex_typed(
            context.state,
            teb,
            context.memory,
            input,
            level,
            output,
            search_op,
            false,
        )
    }

    /// FindFirstFileExA opens a filtered search snapshot, narrow form.
    pub fn find_first_file_ex_a(
        context: &mut ServiceContext<'_>,
        input: u64,
        level: u64,
        output: u64,
        search_op: u64,
        filter: u64,
        flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (filter, flags);
        super::files::find_first_file_ex_typed(
            context.state,
            teb,
            context.memory,
            input,
            level,
            output,
            search_op,
            true,
        )
    }

    /// FindNextFileW answers the next entry of the snapshot, wide form.
    pub fn find_next_file_w(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_next_file_typed(
            context.state,
            teb,
            context.memory,
            handle,
            output,
            false,
        )
    }

    /// FindNextFileA answers the next entry of the snapshot, narrow form.
    pub fn find_next_file_a(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::find_next_file_typed(context.state, teb, context.memory, handle, output, true)
    }

    /// CreateHardLinkW links the name to the file the target names, wide form.
    pub fn create_hard_link_w(
        context: &mut ServiceContext<'_>,
        link: u64,
        target: u64,
        security: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_hard_link_typed(
            context.state,
            teb,
            context.memory,
            link,
            target,
            security,
            false,
        )
    }

    /// CreateHardLinkA links the name to the file the target names, narrow form.
    pub fn create_hard_link_a(
        context: &mut ServiceContext<'_>,
        link: u64,
        target: u64,
        security: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_hard_link_typed(
            context.state,
            teb,
            context.memory,
            link,
            target,
            security,
            true,
        )
    }

    /// CreateSymbolicLinkW stores the target text as the link's reparse point, wide form.
    pub fn create_symbolic_link_w(
        context: &mut ServiceContext<'_>,
        link: u64,
        target: u64,
        flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_symbolic_link_typed(
            context.state,
            teb,
            context.memory,
            link,
            target,
            flags,
            false,
        )
    }

    /// CreateSymbolicLinkA stores the target text as the link's reparse point, narrow form.
    pub fn create_symbolic_link_a(
        context: &mut ServiceContext<'_>,
        link: u64,
        target: u64,
        flags: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::create_symbolic_link_typed(
            context.state,
            teb,
            context.memory,
            link,
            target,
            flags,
            true,
        )
    }

    /// GetFileInformationByHandle fills the fixed information layout of an open file.
    pub fn get_file_information_by_handle(
        context: &mut ServiceContext<'_>,
        handle: u64,
        out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_information_by_handle_typed(
            context.state,
            teb,
            context.memory,
            handle,
            out,
        )
    }

    /// GetCompressedFileSizeA answers the size since nothing is compressed.
    pub fn get_compressed_file_size_a(
        context: &mut ServiceContext<'_>,
        name: u64,
        high_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_compressed_file_size_a_typed(
            context.state,
            teb,
            context.memory,
            name,
            high_out,
        )
    }

    /// GetFullPathNameW resolves the name against the synthetic drive in the wide width.
    pub fn get_full_path_name_w(
        context: &mut ServiceContext<'_>,
        input: u64,
        size: u64,
        buffer: u64,
        file_part: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = file_part;
        super::files::get_full_path_name_typed(
            context.state,
            teb,
            context.memory,
            input,
            size,
            buffer,
            false,
        )
    }

    /// GetFullPathNameA resolves the name against the synthetic drive in the narrow width.
    pub fn get_full_path_name_a(
        context: &mut ServiceContext<'_>,
        input: u64,
        size: u64,
        buffer: u64,
        file_part: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = file_part;
        super::files::get_full_path_name_typed(
            context.state,
            teb,
            context.memory,
            input,
            size,
            buffer,
            true,
        )
    }
