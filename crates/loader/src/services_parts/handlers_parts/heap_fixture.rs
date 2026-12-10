    /// GetProcessHeap answers the process heap handle.
    pub fn get_process_heap(_context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::heap::get_process_heap_typed()
    }

    /// HeapAlloc allocates from a public heap.
    pub fn heap_alloc(
        context: &mut ServiceContext<'_>,
        handle: u64,
        flags: u64,
        size: u64,
    ) -> Outcome<u64> {
        super::heap::heap_alloc_typed(context.state, context.memory, handle, flags, size)
    }

    /// HeapReAlloc resizes a live allocation of a public heap.
    pub fn heap_realloc(
        context: &mut ServiceContext<'_>,
        handle: u64,
        flags: u64,
        address: u64,
        size: u64,
    ) -> Outcome<u64> {
        super::heap::heap_realloc_typed(context.state, context.memory, handle, flags, address, size)
    }

    /// HeapCompact answers zero: there is no free-block list to compact.
    pub fn heap_compact(
        _context: &mut ServiceContext<'_>,
        _handle: u64,
        _flags: u64,
    ) -> Outcome<u64> {
        super::heap::heap_compact_typed()
    }

    /// HeapValidate checks the heap handle or the exact live block.
    pub fn heap_validate(
        context: &mut ServiceContext<'_>,
        handle: u64,
        _flags: u64,
        address: u64,
    ) -> Outcome<u64> {
        super::heap::heap_validate_typed(context.state, context.memory, handle, address)
    }

    /// HeapSize answers the size of a live allocation.
    pub fn heap_size(
        context: &mut ServiceContext<'_>,
        handle: u64,
        flags: u64,
        address: u64,
    ) -> Outcome<u64> {
        super::heap::heap_size_typed(context.state, context.memory, handle, flags, address)
    }

    /// HeapCreate creates a private heap.
    pub fn heap_create(
        context: &mut ServiceContext<'_>,
        flags: u64,
        initial: u64,
        maximum: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::heap::heap_create_typed(context.state, context.memory, teb, flags, initial, maximum)
    }

    /// HeapDestroy destroys a private heap.
    pub fn heap_destroy(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::heap::heap_destroy_typed(context.state, context.memory, teb, handle)
    }

    /// HeapFree releases a live allocation of a public heap.
    pub fn heap_free(
        context: &mut ServiceContext<'_>,
        handle: u64,
        flags: u64,
        address: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::heap::heap_free_typed(context.state, context.memory, teb, handle, flags, address)
    }

    /// GlobalAlloc allocates a fixed block of the process heap.
    pub fn global_alloc(context: &mut ServiceContext<'_>, flags: u64, size: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::heap::global_alloc_typed(context.state, context.memory, teb, flags, size)
    }

    /// GlobalFree releases a fixed process-heap block.
    pub fn global_free(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::heap::global_free_typed(context.state, context.memory, teb, handle)
    }

    /// EncodePointer answers the reversibly encoded form of the process cookie.
    pub fn encode_pointer(context: &mut ServiceContext<'_>, value: u64) -> Outcome<u64> {
        Ok(super::pointer::encode_pointer_typed(context.state, value))
    }

    /// DecodePointer reverses the encoding of the process cookie.
    pub fn decode_pointer(context: &mut ServiceContext<'_>, value: u64) -> Outcome<u64> {
        Ok(super::pointer::decode_pointer_typed(context.state, value))
    }

    /// OpenFixturePlatform: flip the lifecycle flag open.
    pub fn open_fixture_platform(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::platform_fixture::set_fixture_platform_active(context.state, context.teb, true)
    }

    /// CloseFixturePlatform: flip the lifecycle flag closed.
    pub fn close_fixture_platform(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::platform_fixture::set_fixture_platform_active(context.state, context.teb, false)
    }

    /// GetFixtureApplicationId: the fixture application identifier while open.
    pub fn get_fixture_application_id(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::platform_fixture::get_fixture_application_id(context.state, context.teb)
    }

    /// SetFixtureSetting: store one setting value.
    pub fn set_fixture_setting(
        context: &mut ServiceContext<'_>,
        key: u64,
        value: u64,
    ) -> Outcome<u64> {
        super::platform_fixture::set_fixture_setting(context.state, context.teb, key, value)
    }

    /// GetFixtureSetting: read one setting value through the out pointer.
    pub fn get_fixture_setting(
        context: &mut ServiceContext<'_>,
        key: u64,
        output: u64,
    ) -> Outcome<u64> {
        super::platform_fixture::get_fixture_setting(
            context.state,
            context.memory,
            context.teb,
            key,
            output,
        )
    }

    /// GetFixturePlatformCapabilities: the local capability bits while open.
    pub fn get_fixture_platform_capabilities(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::platform_fixture::get_fixture_platform_capabilities(context.state, context.teb)
    }

    /// GetFixtureSaveQuota: the byte quota and the bytes in use.
    pub fn get_fixture_save_quota(context: &mut ServiceContext<'_>, output: u64) -> Outcome<u64> {
        super::platform_fixture::get_fixture_save_quota(
            context.state,
            context.memory,
            context.teb,
            output,
        )
    }

    /// WriteFixtureSave: store one slot payload within the quotas.
    pub fn write_fixture_save(
        context: &mut ServiceContext<'_>,
        slot: u64,
        source: u64,
        size: u64,
    ) -> Outcome<u64> {
        super::platform_fixture::write_fixture_save(
            context.state,
            context.memory,
            context.teb,
            slot,
            source,
            size,
        )
    }

    /// GetFixtureSaveSize: the payload byte count.
    pub fn get_fixture_save_size(context: &mut ServiceContext<'_>, slot: u64) -> Outcome<u64> {
        super::platform_fixture::get_fixture_save_size(context.state, context.teb, slot)
    }

    /// ReadFixtureSave: copy the slot payload into the caller's buffer.
    pub fn read_fixture_save(
        context: &mut ServiceContext<'_>,
        slot: u64,
        output: u64,
        capacity: u64,
    ) -> Outcome<u64> {
        super::platform_fixture::read_fixture_save(
            context.state,
            context.memory,
            context.teb,
            slot,
            output,
            capacity,
        )
    }

    /// DeleteFixtureSave: drop the slot.
    pub fn delete_fixture_save(context: &mut ServiceContext<'_>, slot: u64) -> Outcome<u64> {
        super::platform_fixture::delete_fixture_save(context.state, context.teb, slot)
    }

    /// CreateFixtureProfile: mint the next profile identifier.
    pub fn create_fixture_profile(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::platform_fixture::create_fixture_profile(context.state, context.teb)
    }

    /// SelectFixtureProfile: select an existing profile.
    pub fn select_fixture_profile(context: &mut ServiceContext<'_>, next: u64) -> Outcome<u64> {
        super::platform_fixture::select_fixture_profile(context.state, context.teb, next)
    }

    /// GetSelectedFixtureProfile: the current selection.
    pub fn get_selected_fixture_profile(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::platform_fixture::get_selected_fixture_profile(context.state, context.teb)
    }

    /// PollFixtureProfileChange: deliver the oldest queued change record.
    pub fn poll_fixture_profile_change(
        context: &mut ServiceContext<'_>,
        output: u64,
    ) -> Outcome<u64> {
        super::platform_fixture::poll_fixture_profile_change(
            context.state,
            context.memory,
            context.teb,
            output,
        )
    }
