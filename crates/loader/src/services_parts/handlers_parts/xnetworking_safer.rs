    /// XNetworkingGetConnectivityHint answers the bounded loopback truth.
    pub fn xnetworking_get_connectivity_hint(
        context: &mut ServiceContext<'_>,
        output: u64,
    ) -> Outcome<u64> {
        Ok(super::xnetworking::connectivity_hint_typed(
            context.memory,
            output,
        ))
    }

    /// XNetworkingQueryStatistics answers the honestly zeroed counters.
    pub fn xnetworking_query_statistics(
        context: &mut ServiceContext<'_>,
        statistics_type: u32,
        output: u64,
    ) -> Outcome<u64> {
        Ok(super::xnetworking::query_statistics_typed(
            context.memory,
            statistics_type,
            output,
        ))
    }

    /// XNetworkingQueryConfigurationSetting answers the exact machine limit.
    pub fn xnetworking_query_configuration_setting(
        context: &mut ServiceContext<'_>,
        setting: u32,
        output: u64,
    ) -> Outcome<u64> {
        Ok(super::xnetworking::query_configuration_setting_typed(
            context.memory,
            setting,
            output,
        ))
    }

    /// XNetworkingQueryPreferredLocalUdpMultiplayerPort answers the fixed loopback default.
    pub fn xnetworking_query_preferred_local_udp_multiplayer_port(
        context: &mut ServiceContext<'_>,
        output: u64,
    ) -> Outcome<u64> {
        Ok(
            super::xnetworking::query_preferred_local_udp_multiplayer_port_typed(
                context.memory,
                output,
            ),
        )
    }

    pub(crate) use super::gdk_queue::{
        xtask_queue_close_handle, xtask_queue_create, xtask_queue_create_composite,
        xtask_queue_duplicate_handle, xtask_queue_get_current_process, xtask_queue_get_port,
        xtask_queue_set_current_process,
    };

    pub fn safer_create_level(
        context: &mut ServiceContext<'_>,
        scope: u64,
        level: u64,
        flags: u64,
        output: u64,
        reserved: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::safer_create_level_typed(
            context.state,
            context.memory,
            teb,
            scope,
            level,
            flags,
            output,
            reserved,
        )
    }

    /// SaferComputeTokenFromLevel answers the machine's one token.
    pub fn safer_compute_token_from_level(
        context: &mut ServiceContext<'_>,
        level: u64,
        token: u64,
        output: u64,
        _flags: u64,
        _reserved: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::safer_compute_token_from_level_typed(
            context.state,
            context.memory,
            teb,
            level,
            token,
            output,
        )
    }

    /// SaferCloseLevel ends the handle's life.
    pub fn safer_close_level(context: &mut ServiceContext<'_>, level: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::advapi::safer_close_level_typed(context.state, teb, level)
    }

    /// AreFileApisANSI answers the selected file API mode.
    pub fn are_file_apis_ansi(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::files::are_file_apis_ansi_typed(context.state)
    }

    /// SetFileApisToANSI selects the ANSI mode.
    pub fn set_file_apis_to_ansi(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::files::set_file_apis_to_ansi_typed(context.state)
    }

    /// SetFileApisToOEM selects the OEM mode.
    pub fn set_file_apis_to_oem(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        super::files::set_file_apis_to_oem_typed(context.state)
    }

    /// IsDBCSLeadByteEx answers false: no double-byte codepage exists here.
    pub fn is_dbcs_lead_byte_ex(
        context: &mut ServiceContext<'_>,
        _test_char: u64,
        _codepage: u64,
    ) -> Outcome<u64> {
        let _ = context;
        super::files::is_dbcs_lead_byte_ex_typed()
    }

    /// LocalFileTimeToFileTime is the bounded UTC identity.
    pub fn local_filetime_to_filetime(
        context: &mut ServiceContext<'_>,
        input: u64,
        output: u64,
    ) -> Outcome<u64> {
        let teb = context.teb;
        super::files::local_filetime_to_filetime_typed(
            context.state,
            context.memory,
            teb,
            input,
            output,
        )
    }

    /// GetFileType answers the documented type of the handle.
    pub fn get_file_type(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<u64> {
        let teb = context.teb;
        super::files::get_file_type_typed(context.state, teb, handle)
    }
