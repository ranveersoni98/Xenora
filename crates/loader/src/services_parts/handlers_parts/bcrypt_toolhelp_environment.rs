    /// BCryptOpenAlgorithmProvider opens the RNG provider.
    pub fn bcrypt_open_algorithm_provider(
        context: &mut ServiceContext<'_>,
        output: u64,
        algorithm: u64,
        implementation: u64,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_open_algorithm_provider_typed(
            context.state,
            context.memory,
            output,
            algorithm,
            implementation,
            flags,
        )
    }

    /// BCryptGenRandom fills the buffer with real host entropy.
    pub fn bcrypt_gen_random(
        context: &mut ServiceContext<'_>,
        provider: u64,
        buffer: u64,
        length: u64,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_gen_random_typed(
            context.state,
            context.memory,
            provider,
            buffer,
            length,
            flags,
        )
    }

    /// BCryptCloseAlgorithmProvider ends the provider's life.
    pub fn bcrypt_close_algorithm_provider(
        context: &mut ServiceContext<'_>,
        provider: u64,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_close_algorithm_provider_typed(context.state, provider, flags)
    }

    /// BCryptCreateHash creates independent incremental hash state.
    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn bcrypt_create_hash(
        context: &mut ServiceContext<'_>,
        algorithm: u64,
        output: u64,
        object: u64,
        object_length: u32,
        secret: u64,
        secret_length: u32,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_create_hash_typed(
            context.state,
            context.memory,
            algorithm,
            output,
            object,
            object_length,
            secret,
            secret_length,
            flags,
        )
    }

    /// BCryptHash performs one complete hash or MAC operation.
    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn bcrypt_hash(
        context: &mut ServiceContext<'_>,
        algorithm: u64,
        secret: u64,
        secret_length: u32,
        input: u64,
        input_length: u32,
        output: u64,
        output_length: u32,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_hash_typed(
            context.state,
            context.memory,
            algorithm,
            secret,
            secret_length,
            input,
            input_length,
            output,
            output_length,
        )
    }

    /// BCryptDuplicateHash clones all state of an existing hash object.
    pub fn bcrypt_duplicate_hash(
        context: &mut ServiceContext<'_>,
        hash: u64,
        output: u64,
        object: u64,
        object_length: u32,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_duplicate_hash_typed(
            context.state,
            context.memory,
            hash,
            output,
            object,
            object_length,
            flags,
        )
    }

    /// BCryptHashData appends bytes to a live hash.
    pub fn bcrypt_hash_data(
        context: &mut ServiceContext<'_>,
        hash: u64,
        input: u64,
        input_length: u32,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_hash_data_typed(
            context.state,
            context.memory,
            hash,
            input,
            input_length,
            flags,
        )
    }

    /// BCryptFinishHash writes the exact digest length.
    pub fn bcrypt_finish_hash(
        context: &mut ServiceContext<'_>,
        hash: u64,
        output: u64,
        output_length: u32,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_finish_hash_typed(
            context.state,
            context.memory,
            hash,
            output,
            output_length,
            flags,
        )
    }

    /// BCryptDestroyHash destroys one hash handle.
    pub fn bcrypt_destroy_hash(context: &mut ServiceContext<'_>, hash: u64) -> Outcome<u64> {
        super::advapi::bcrypt_destroy_hash_typed(context.state, context.memory, hash)
    }

    /// BCryptGetProperty reports documented CNG properties.
    pub fn bcrypt_get_property(
        context: &mut ServiceContext<'_>,
        object: u64,
        property: u64,
        output: u64,
        output_length: u32,
        result_length: u64,
        flags: u64,
    ) -> Outcome<u64> {
        super::advapi::bcrypt_get_property_typed(
            context.state,
            context.memory,
            object,
            property,
            output,
            output_length,
            result_length,
            flags,
        )
    }

    /// CreateToolhelp32Snapshot opens the process enumeration.
    pub fn create_toolhelp32_snapshot(
        context: &mut ServiceContext<'_>,
        flags: u64,
        pid: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::process::create_toolhelp32_snapshot_typed(context.state, teb, flags, pid)
    }

    /// Process32FirstW packs the one process entry in the wide width.
    pub fn process32_first_w(
        context: &mut ServiceContext<'_>,
        handle: u64,
        entry: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::process::process32_typed(
            context.state,
            context.memory,
            teb,
            handle,
            entry,
            true,
            true,
        )
    }

    /// Process32NextW ends the one-process enumeration in the wide width.
    pub fn process32_next_w(
        context: &mut ServiceContext<'_>,
        handle: u64,
        entry: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::process::process32_typed(
            context.state,
            context.memory,
            teb,
            handle,
            entry,
            false,
            true,
        )
    }

    /// Process32First packs the one process entry in the narrow width.
    pub fn process32_first(
        context: &mut ServiceContext<'_>,
        handle: u64,
        entry: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::process::process32_typed(
            context.state,
            context.memory,
            teb,
            handle,
            entry,
            true,
            false,
        )
    }

    /// Process32Next ends the one-process enumeration in the narrow width.
    pub fn process32_next(
        context: &mut ServiceContext<'_>,
        handle: u64,
        entry: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::process::process32_typed(
            context.state,
            context.memory,
            teb,
            handle,
            entry,
            false,
            false,
        )
    }

    /// ExpandEnvironmentStringsW resolves the percent tokens in the wide width.
    pub fn expand_environment_strings_w(
        context: &mut ServiceContext<'_>,
        source: u64,
        target: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        super::environment::expand_environment_strings_typed(
            context.state,
            context.memory,
            source,
            target,
            capacity,
            true,
        )
    }

    /// ExpandEnvironmentStringsA resolves the percent tokens in the narrow width.
    pub fn expand_environment_strings_a(
        context: &mut ServiceContext<'_>,
        source: u64,
        target: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        super::environment::expand_environment_strings_typed(
            context.state,
            context.memory,
            source,
            target,
            capacity,
            false,
        )
    }

    /// GetEnvironmentStringsW hands the caller its own copy of the block.
    pub fn get_environment_strings_w(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::environment::get_environment_strings_w_typed(context.state, context.memory)
    }

    /// The narrow GetEnvironmentStrings hands copies from their own owner.
    pub fn get_environment_strings_narrow(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let teb = context.teb;
        super::environment::get_environment_strings_narrow_typed(context.state, context.memory, teb)
    }

    /// FreeEnvironmentStringsW releases the block copy.
    pub fn free_environment_strings_w(
        context: &mut ServiceContext<'_>,
        block: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::environment::free_environment_strings_w_typed(
            context.state,
            context.memory,
            teb,
            block,
        )
    }

    /// FreeEnvironmentStringsA releases a narrow block copy.
    pub fn free_environment_strings_a(
        context: &mut ServiceContext<'_>,
        block: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::environment::free_environment_strings_a_typed(
            context.state,
            context.memory,
            teb,
            block,
        )
    }

    /// SetEnvironmentVariableW sets and deletes variables in the wide width.
    pub fn set_environment_variable_w(
        context: &mut ServiceContext<'_>,
        name: u64,
        value: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::environment::set_environment_variable_typed(
            context.state,
            context.memory,
            teb,
            name,
            value,
            true,
        )
    }

    /// SetEnvironmentVariableA sets and deletes variables in the narrow width.
    pub fn set_environment_variable_a(
        context: &mut ServiceContext<'_>,
        name: u64,
        value: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::environment::set_environment_variable_typed(
            context.state,
            context.memory,
            teb,
            name,
            value,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn format_message_w(
        context: &mut ServiceContext<'_>,
        flags: u64,
        source: u64,
        identifier: u64,
        language: u64,
        buffer: u64,
        size: u64,
        arguments: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = language;
        super::errors::format_message(
            context.state,
            teb,
            context.memory,
            flags as u32,
            source,
            identifier as u32,
            buffer,
            size as u32,
            arguments,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn format_message_a(
        context: &mut ServiceContext<'_>,
        flags: u64,
        source: u64,
        identifier: u64,
        language: u64,
        buffer: u64,
        size: u64,
        arguments: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = language;
        super::errors::format_message(
            context.state,
            teb,
            context.memory,
            flags as u32,
            source,
            identifier as u32,
            buffer,
            size as u32,
            arguments,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn create_remote_thread(
        context: &mut ServiceContext<'_>,
        process: u64,
        security: u64,
        stack: u64,
        start: u64,
        parameter: u64,
        flags: u64,
        id_out: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (process, security, stack, start, parameter, flags, id_out);
        super::process::cross_process_unsupported_typed(context.state, teb)
    }

    #[allow(clippy::too_many_arguments)] // Catalog adapter preserves the guest ABI.
    pub fn read_directory_changes_w(
        context: &mut ServiceContext<'_>,
        directory: u64,
        buffer: u64,
        length: u64,
        subtree: u64,
        filter: u64,
        returned: u64,
        overlapped: u64,
        completion: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        let _ = (
            directory, buffer, length, subtree, filter, returned, overlapped, completion,
        );
        super::process::cross_process_unsupported_typed(context.state, teb)
    }
