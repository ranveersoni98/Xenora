/// Implementations behind the generated adapters. A failure the guest can
/// observe sets its last error; `Err` stops the guest.
pub(crate) mod handlers {

    pub(crate) use super::cabinet::{
        close_compressor, close_decompressor, compress, create_compressor, create_decompressor,
        decompress, query_compressor_information, query_decompressor_information, reset_compressor,
        reset_decompressor, set_compressor_information, set_decompressor_information,
    };
    pub(crate) use super::cabinet_guest::{
        fci_add_file, fci_create, fci_destroy, fci_flush_cabinet, fci_flush_folder, fdi_copy,
        fdi_create, fdi_destroy, fdi_is_cabinet,
    };
    pub(crate) use super::modules::{
        get_module_file_name_a, get_module_file_name_w, get_module_handle_a,
        get_module_handle_ex_a, get_module_handle_ex_w, get_module_handle_w, get_proc_address,
        k32_get_module_information, rtl_pc_to_file_header,
    };

    include!("handlers_parts/heap_fixture.rs");

    include!("handlers_parts/crypto_crt_strings.rs");

    include!("handlers_parts/xnetworking_safer.rs");

    // The probe string and conversion services; `crt_probe_strings.rs`
    // documents the secure-copy and tokenizing contracts.
    pub use super::crt_probe_strings::{
        atoll_s, strcat_s_s, strcpy_s_s, strncpy_s_s, strtof_s, strtok_s_s, wcscat_s_s, wcsicoll_s,
        wcsncpy_s,
    };
    use super::*;
    use crate::runtime::{Float32, Float64, OutPtr, ServiceContext};
    use crate::softfloat::{Control, F32, F64, square_root};

    type Outcome<T> = Result<T, ExitReason>;

    // The startup-information forms live in `services/startup_info.rs` next
    // to the command-line storage they expose.
    pub(crate) use super::startup_info::{
        get_command_line_a, get_command_line_w, get_narrow_winmain, get_startup_info_a,
        get_startup_info_w, get_wide_winmain,
    };

    // The COM base surface lives in `services/com.rs` so its state and its
    // handlers stay together; the generated adapters still reach them here.
    pub(crate) use super::com::{
        clsid_from_string, co_create_guid, co_create_instance, co_create_instance_ex,
        co_get_class_object, co_get_current_process, co_get_ps_clsid, co_initialize,
        co_initialize_ex, co_register_ps_clsid, co_task_mem_alloc, co_task_mem_free,
        co_task_mem_realloc, co_uninitialize, iid_from_string, prop_variant_clear,
        string_from_guid2,
    };

    // Event tracing and UUID services.
    pub(crate) use super::eventing::{
        event_activity_id_control, event_enabled, event_provider_enabled, event_register,
        event_set_information, event_unregister, event_write, event_write_string,
        event_write_transfer, uuid_create,
    };

    // Controlled networking and IP Helper services.
    pub(crate) use super::network::{
        convert_interface_alias_to_luid, convert_interface_guid_to_luid,
        convert_interface_index_to_luid, convert_interface_luid_to_alias,
        convert_interface_luid_to_guid, convert_interface_luid_to_index,
        convert_interface_luid_to_name_a, convert_interface_luid_to_name_w,
        convert_interface_name_to_luid_a, convert_interface_name_to_luid_w,
        convert_ipv4_mask_to_length, convert_length_to_ipv4_mask, free_addr_info_w, free_mib_table,
        get_adapter_index, get_adapters_addresses, get_addr_info_w, get_best_interface,
        get_best_interface_ex, get_extended_udp_table, get_friendly_if_index, get_if_entry,
        get_if_table, get_ip_addr_table, get_ip_net_table, get_name_info_w,
        get_number_of_interfaces, if_indextoname, if_nametoindex,
        initialize_unicast_ip_address_entry, rtl_ethernet_address_to_string_a,
        rtl_ethernet_address_to_string_w, rtl_ethernet_string_to_address_a,
        rtl_ethernet_string_to_address_w, rtl_ipv4_address_to_string_a,
        rtl_ipv4_address_to_string_ex_a, rtl_ipv4_address_to_string_ex_w,
        rtl_ipv4_address_to_string_w, rtl_ipv4_string_to_address_a,
        rtl_ipv4_string_to_address_ex_a, rtl_ipv4_string_to_address_ex_w,
        rtl_ipv4_string_to_address_w, rtl_ipv6_address_to_string_a,
        rtl_ipv6_address_to_string_ex_a, rtl_ipv6_address_to_string_ex_w,
        rtl_ipv6_address_to_string_w, rtl_ipv6_string_to_address_a,
        rtl_ipv6_string_to_address_ex_a, rtl_ipv6_string_to_address_ex_w,
        rtl_ipv6_string_to_address_w,
    };

    // OLE Automation string services.
    pub(crate) use super::oleauto::{
        dos_date_time_to_variant_time, sys_add_ref_string, sys_alloc_string,
        sys_alloc_string_byte_len, sys_alloc_string_len, sys_free_string, sys_realloc_string,
        sys_realloc_string_len, sys_release_string, sys_string_byte_len, sys_string_len,
        system_time_to_variant_time, variant_change_type, variant_change_type_ex, variant_clear,
        variant_copy, variant_copy_ind, variant_init, variant_time_to_dos_date_time,
        variant_time_to_system_time,
    };

    // Extended COM infrastructure services.
    pub(crate) use super::com_ext::{
        co_create_free_threaded_marshaler, co_decrement_mta_usage, co_disconnect_object,
        co_get_apartment_type, co_get_interface_and_release_stream, co_get_marshal_size_max,
        co_increment_mta_usage, co_marshal_inter_thread_interface_in_stream, co_marshal_interface,
        co_release_marshal_data, co_unmarshal_interface, co_wait_for_multiple_handles,
        create_stream_on_hglobal, ro_get_agile_reference,
    };

    // COM call-context services. Their guest-object paths use the existing
    // Phoenix callback task machinery rather than a fabricated security token.
    pub(crate) use super::win32_compat_batch210::{co_get_call_context, co_switch_call_context};

    // WinRT activation and restricted-error services.
    pub(crate) use super::winrt_activation::{
        get_restricted_error_info, is_error_propagation_enabled, ro_activate_instance,
        ro_get_activation_factory, ro_get_buffer_marshaler, ro_get_matching_restricted_error_info,
        ro_initialize, ro_originate_error, ro_originate_error_w, ro_report_failed_delegate,
        ro_transform_error, ro_uninitialize, set_restricted_error_info,
    };

    // WinRT HSTRING services.
    pub(crate) use super::winrt::{
        windows_compare_string_ordinal, windows_concat_string, windows_create_string,
        windows_create_string_reference, windows_delete_string, windows_delete_string_buffer,
        windows_duplicate_string, windows_get_string_len, windows_get_string_raw_buffer,
        windows_is_string_empty, windows_preallocate_string_buffer, windows_promote_string_buffer,
        windows_replace_string, windows_string_has_embedded_null, windows_substring,
        windows_substring_with_specified_length, windows_trim_string_end,
        windows_trim_string_start,
    };

    /// The XInput controller-state services; ordinal 100 stays handwritten.
    pub(crate) use super::xinput::{
        xinput_enable, xinput_get_audio_device_ids, xinput_get_battery_information,
        xinput_get_capabilities, xinput_get_dsound_audio_device_guids, xinput_get_keystroke,
        xinput_get_state, xinput_set_state,
    };

    include!("handlers_parts/atomic_ios_crt_parse.rs");

    include!("handlers_parts/bcrypt_toolhelp_environment.rs");

    include!("handlers_parts/named_pipe_mapping_tls_cnd.rs");

    include!("handlers_parts/msvc_stl_streams_sync.rs");

    include!("handlers_parts/file_registry_volumes.rs");

    include!("handlers_parts/threads_locale_process_pipe.rs");

    include!("handlers_parts/crt_streams_stdio.rs");

    include!("handlers_parts/codepage_locale_console.rs");

    include!("handlers_parts/virtual_memory_crt_misc.rs");

    include!("handlers_parts/sync_yarn_streambuf_crt.rs");

    include!("handlers_parts/sysinfo_sync_objects_files.rs");

    include!("handlers_parts/console_process_token_misc.rs");
}
