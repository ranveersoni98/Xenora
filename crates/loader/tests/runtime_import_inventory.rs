// SPDX-License-Identifier: GPL-3.0-or-later
//! Import names observed in the user-supplied PHOENIX II diagnostic.
//! This inventory measures registration only, not execution compatibility.
use std::sync::Arc;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::{ImportRegistry, import_table::ImportName};
const IMPORTS: &[(&str, &str)] = &[
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__mktime64"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__purecall"),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o__register_onexit_function",
    ),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__seh_filter_dll"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__set_errno"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__stricmp"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__ultow_s"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__wcsicmp"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__wcsnicmp"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__wcstoi64"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__wcstoui64"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__wtoi"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o_atol"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o_free"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o_malloc"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o_mbstowcs_s"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o_rand"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o_realloc"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o_strcpy_s"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o_strncpy_s"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o_strtol"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o_terminate"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o_toupper"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o_wcscpy_s"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o_wcstod"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o_wcstoul"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o_wcstoull"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_CxxThrowException"),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o__invalid_parameter_noinfo_noreturn",
    ),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o__invalid_parameter_noinfo",
    ),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o__initialize_onexit_table",
    ),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o__initialize_narrow_environment",
    ),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o__execute_onexit_table",
    ),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__errno"),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "__std_type_info_compare",
    ),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__crt_atexit"),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o__configure_narrow_argv",
    ),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__cexit"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__callnewh"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__aligned_malloc"),
    ("api-ms-win-crt-private-l1-1-0.dll", "_o__aligned_free"),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o___stdio_common_vswprintf_s",
    ),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o___stdio_common_vswprintf",
    ),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o___stdio_common_vsprintf_s",
    ),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o___stdio_common_vsprintf",
    ),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o___stdio_common_vsnprintf_s",
    ),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o___std_type_info_destroy_list",
    ),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o___std_exception_destroy",
    ),
    (
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o___std_exception_copy",
    ),
    ("api-ms-win-crt-private-l1-1-0.dll", "__std_terminate"),
    ("api-ms-win-crt-private-l1-1-0.dll", "__CxxFrameHandler3"),
    ("user32.dll", "GetWindowLongW"),
    ("user32.dll", "GetWindowThreadProcessId"),
    ("user32.dll", "EnumWindows"),
    ("user32.dll", "UnhookWindowsHook"),
    ("user32.dll", "SetForegroundWindow"),
    ("user32.dll", "SetWindowsHookW"),
    ("user32.dll", "CallWindowProcW"),
    ("user32.dll", "GetWindow"),
    ("user32.dll", "MessageBoxW"),
    ("user32.dll", "SetWindowLongPtrW"),
    ("user32.dll", "GetForegroundWindow"),
    ("user32.dll", "CallNextHookEx"),
    ("user32.dll", "AllowSetForegroundWindow"),
    ("user32.dll", "GetWindowPlacement"),
    (
        "api-ms-win-core-libraryloader-l1-2-0.dll",
        "DisableThreadLibraryCalls",
    ),
    ("api-ms-win-core-com-l1-1-0.dll", "CoIncrementMTAUsage"),
    ("api-ms-win-core-com-l1-1-0.dll", "CoDecrementMTAUsage"),
    (
        "api-ms-win-core-com-l1-1-0.dll",
        "CoCreateFreeThreadedMarshaler",
    ),
    ("api-ms-win-core-com-l1-1-0.dll", "CoGetApartmentType"),
    (
        "api-ms-win-core-com-l1-1-0.dll",
        "CoGetInterfaceAndReleaseStream",
    ),
    ("api-ms-win-core-com-l1-1-0.dll", "CoReleaseMarshalData"),
    ("api-ms-win-core-com-l1-1-0.dll", "CreateStreamOnHGlobal"),
    ("api-ms-win-core-com-l1-1-0.dll", "CoMarshalInterface"),
    ("api-ms-win-core-com-l1-1-0.dll", "CoWaitForMultipleHandles"),
    ("api-ms-win-core-winrt-error-l1-1-0.dll", "RoTransformError"),
    ("api-ms-win-core-winrt-error-l1-1-0.dll", "RoOriginateError"),
    (
        "api-ms-win-core-winrt-error-l1-1-0.dll",
        "SetRestrictedErrorInfo",
    ),
    (
        "api-ms-win-core-winrt-error-l1-1-0.dll",
        "GetRestrictedErrorInfo",
    ),
    (
        "api-ms-win-core-winrt-error-l1-1-0.dll",
        "RoOriginateErrorW",
    ),
    ("api-ms-win-eventing-provider-l1-1-0.dll", "EventUnregister"),
    (
        "api-ms-win-eventing-provider-l1-1-0.dll",
        "EventSetInformation",
    ),
    (
        "api-ms-win-eventing-provider-l1-1-0.dll",
        "EventWriteTransfer",
    ),
    ("api-ms-win-eventing-provider-l1-1-0.dll", "EventRegister"),
    (
        "api-ms-win-eventing-provider-l1-1-0.dll",
        "EventActivityIdControl",
    ),
    ("api-ms-win-core-registry-l1-1-0.dll", "RegCreateKeyExW"),
    ("api-ms-win-core-registry-l1-1-0.dll", "RegSetValueExW"),
    ("api-ms-win-core-registry-l1-1-0.dll", "RegGetValueW"),
    (
        "api-ms-win-core-winrt-string-l1-1-0.dll",
        "WindowsDeleteStringBuffer",
    ),
    (
        "api-ms-win-core-winrt-string-l1-1-0.dll",
        "WindowsCompareStringOrdinal",
    ),
    (
        "api-ms-win-core-winrt-string-l1-1-0.dll",
        "WindowsPromoteStringBuffer",
    ),
    (
        "api-ms-win-core-winrt-string-l1-1-0.dll",
        "WindowsPreallocateStringBuffer",
    ),
    (
        "api-ms-win-core-winrt-string-l1-1-0.dll",
        "WindowsGetStringLen",
    ),
    (
        "api-ms-win-core-winrt-string-l1-1-0.dll",
        "WindowsGetStringRawBuffer",
    ),
    (
        "api-ms-win-core-winrt-string-l1-1-0.dll",
        "WindowsDeleteString",
    ),
    (
        "api-ms-win-core-winrt-string-l1-1-0.dll",
        "WindowsConcatString",
    ),
    (
        "api-ms-win-core-winrt-string-l1-1-0.dll",
        "WindowsTrimStringStart",
    ),
    (
        "api-ms-win-core-winrt-string-l1-1-0.dll",
        "WindowsIsStringEmpty",
    ),
    (
        "api-ms-win-core-winrt-string-l1-1-0.dll",
        "WindowsDuplicateString",
    ),
    (
        "api-ms-win-core-winrt-string-l1-1-0.dll",
        "WindowsCreateStringReference",
    ),
    (
        "api-ms-win-core-winrt-string-l1-1-0.dll",
        "WindowsCreateString",
    ),
    (
        "api-ms-win-core-winrt-string-l1-1-0.dll",
        "WindowsTrimStringEnd",
    ),
    ("api-ms-win-core-winrt-l1-1-0.dll", "RoActivateInstance"),
    ("api-ms-win-core-winrt-l1-1-0.dll", "RoGetActivationFactory"),
    ("dxgi.dll", "CreateDXGIFactory2"),
    ("api-ms-win-core-processthreads-l1-1-0.dll", "QueueUserAPC"),
    (
        "api-ms-win-core-processthreads-l1-1-0.dll",
        "OpenProcessToken",
    ),
    (
        "api-ms-win-core-processthreads-l1-1-0.dll",
        "ProcessIdToSessionId",
    ),
    ("api-ms-win-core-processthreads-l1-1-1.dll", "OpenProcess"),
    (
        "api-ms-win-core-winrt-error-l1-1-1.dll",
        "RoGetMatchingRestrictedErrorInfo",
    ),
    (
        "api-ms-win-core-winrt-error-l1-1-1.dll",
        "IsErrorPropagationEnabled",
    ),
    (
        "api-ms-win-core-winrt-error-l1-1-1.dll",
        "RoReportFailedDelegate",
    ),
    ("gameconfighelper.dll", "GetCurrentPackageGameConfig"),
    (
        "msvcp_win.dll",
        "?setstate@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z",
    ),
    (
        "msvcp_win.dll",
        "??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ",
    ),
    (
        "msvcp_win.dll",
        "?_Pninc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ",
    ),
    (
        "msvcp_win.dll",
        "?gbump@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXH@Z",
    ),
    (
        "msvcp_win.dll",
        "?pptr@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEBAPEADXZ",
    ),
    (
        "msvcp_win.dll",
        "?gptr@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEBAPEADXZ",
    ),
    (
        "msvcp_win.dll",
        "?snextc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ",
    ),
    (
        "msvcp_win.dll",
        "?sgetc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ",
    ),
    (
        "msvcp_win.dll",
        "?sbumpc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ",
    ),
    (
        "msvcp_win.dll",
        "??1?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAA@XZ",
    ),
    (
        "msvcp_win.dll",
        "??0?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAA@XZ",
    ),
    ("msvcp_win.dll", "??Bios_base@std@@QEBA_NXZ"),
    ("msvcp_win.dll", "?_Xout_of_range@std@@YAXPEBD@Z"),
    ("msvcp_win.dll", "?_Xinvalid_argument@std@@YAXPEBD@Z"),
    ("msvcp_win.dll", "?_Xbad_function_call@std@@YAXXZ"),
    (
        "msvcp_win.dll",
        "?uflow@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ",
    ),
    (
        "msvcp_win.dll",
        "?xsgetn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEAD_J@Z",
    ),
    (
        "msvcp_win.dll",
        "??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ",
    ),
    (
        "msvcp_win.dll",
        "??0?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z",
    ),
    ("msvcp_win.dll", "?_Incref@facet@locale@std@@UEAAXXZ"),
    (
        "msvcp_win.dll",
        "?sync@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ",
    ),
    (
        "msvcp_win.dll",
        "?_Xregex_error@std@@YAXW4error_type@regex_constants@1@@Z",
    ),
    (
        "msvcp_win.dll",
        "?_Getcat@?$ctype@D@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z",
    ),
    (
        "msvcp_win.dll",
        "?tolower@?$ctype@D@std@@QEBAPEBDPEADPEBD@Z",
    ),
    ("msvcp_win.dll", "?tolower@?$ctype@D@std@@QEBADD@Z"),
    (
        "msvcp_win.dll",
        "?xsputn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEBD_J@Z",
    ),
    ("msvcp_win.dll", "?is@?$ctype@D@std@@QEBA_NFD@Z"),
    (
        "msvcp_win.dll",
        "?_Getgloballocale@locale@std@@CAPEAV_Locimp@12@XZ",
    ),
    ("msvcp_win.dll", "?_Init@locale@std@@CAPEAV_Locimp@12@_N@Z"),
    ("msvcp_win.dll", "??1facet@locale@std@@MEAA@XZ"),
    ("msvcp_win.dll", "??0facet@locale@std@@IEAA@_K@Z"),
    (
        "msvcp_win.dll",
        "?showmanyc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JXZ",
    ),
    ("msvcp_win.dll", "??Bid@locale@std@@QEAA_KXZ"),
    ("msvcp_win.dll", "?c_str@?$_Yarn@D@std@@QEBAPEBDXZ"),
    (
        "msvcp_win.dll",
        "??1?$basic_istream@DU?$char_traits@D@std@@@std@@UEAA@XZ",
    ),
    (
        "msvcp_win.dll",
        "?_Ipfx@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA_N_N@Z",
    ),
    (
        "msvcp_win.dll",
        "?_Lock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ",
    ),
    (
        "msvcp_win.dll",
        "?_Getcoll@_Locinfo@std@@QEBA?AU_Collvec@@XZ",
    ),
    ("msvcp_win.dll", "??1_Locinfo@std@@QEAA@XZ"),
    (
        "msvcp_win.dll",
        "?_Unlock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ",
    ),
    (
        "msvcp_win.dll",
        "?imbue@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAXAEBVlocale@2@@Z",
    ),
    ("msvcp_win.dll", "??0_Locinfo@std@@QEAA@PEBD@Z"),
    ("msvcp_win.dll", "_Strxfrm"),
    ("msvcp_win.dll", "_Strcoll"),
    ("msvcp_win.dll", "?_Xbad_alloc@std@@YAXXZ"),
    ("msvcp_win.dll", "??1_Lockit@std@@QEAA@XZ"),
    ("msvcp_win.dll", "??0_Lockit@std@@QEAA@H@Z"),
    ("msvcp_win.dll", "?_Throw_C_error@std@@YAXH@Z"),
    ("msvcp_win.dll", "_Cnd_broadcast"),
    ("msvcp_win.dll", "_Cnd_wait"),
    ("msvcp_win.dll", "_Cnd_destroy_in_situ"),
    ("msvcp_win.dll", "_Cnd_init_in_situ"),
    ("msvcp_win.dll", "_Mtx_unlock"),
    ("msvcp_win.dll", "_Mtx_lock"),
    ("msvcp_win.dll", "_Mtx_destroy_in_situ"),
    (
        "msvcp_win.dll",
        "?_Decref@facet@locale@std@@UEAAPEAV_Facet_base@3@XZ",
    ),
    ("msvcp_win.dll", "_Mtx_init_in_situ"),
    ("msvcp_win.dll", "?_Syserror_map@std@@YAPEBDH@Z"),
    (
        "msvcp_win.dll",
        "?_Execute_once@std@@YAHAEAUonce_flag@1@P6AHPEAX1PEAPEAX@Z1@Z",
    ),
    ("msvcp_win.dll", "?_Xlength_error@std@@YAXPEBD@Z"),
    (
        "msvcp_win.dll",
        "?setbuf@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAPEAV12@PEAD_J@Z",
    ),
    ("msvcp_win.dll", "?id@?$collate@D@std@@2V0locale@2@A"),
    ("msvcp_win.dll", "?id@?$ctype@D@std@@2V0locale@2@A"),
    ("ws2_32.dll", "GetNameInfoW"),
    ("ws2_32.dll", "FreeAddrInfoW"),
    ("ws2_32.dll", "GetAddrInfoW"),
    ("api-ms-win-core-com-l1-1-1.dll", "RoGetAgileReference"),
    ("ntdll.dll", "NtQueryWnfStateData"),
    ("ntdll.dll", "NtQueryInformationProcess"),
    ("ntdll.dll", "RtlSubscribeWnfStateChangeNotification"),
    (
        "ntdll.dll",
        "RtlUnsubscribeWnfNotificationWaitForCompletion",
    ),
    ("ntdll.dll", "RtlConvertDeviceFamilyInfoToString"),
    ("ntdll.dll", "RtlIpv4StringToAddressExW"),
    ("ntdll.dll", "RtlIpv4AddressToStringW"),
    ("rpcrt4.dll", "UuidCreate"),
    (
        "api-ms-win-eventing-classicprovider-l1-1-0.dll",
        "TraceMessage",
    ),
    ("crypt32.dll", "CertFreeCertificateChain"),
    ("crypt32.dll", "CertGetCertificateContextProperty"),
    ("crypt32.dll", "CertGetCertificateChain"),
    ("crypt32.dll", "CertFreeCertificateContext"),
    ("iphlpapi.dll", "GetAdaptersAddresses"),
    ("iphlpapi.dll", "ConvertInterfaceLuidToGuid"),
    ("iphlpapi.dll", "GetExtendedUdpTable"),
    ("iphlpapi.dll", "GetIpAddrTable"),
    ("iphlpapi.dll", "ConvertInterfaceIndexToLuid"),
    (
        "api-ms-win-security-lsalookup-l2-1-0.dll",
        "LookupAccountNameW",
    ),
    (
        "api-ms-win-security-sddl-l1-1-0.dll",
        "ConvertSidToStringSidW",
    ),
    ("bcrypt.dll", "BCryptDestroyHash"),
    ("bcrypt.dll", "BCryptCreateHash"),
    ("bcrypt.dll", "BCryptHashData"),
    ("bcrypt.dll", "BCryptFinishHash"),
    ("bcrypt.dll", "BCryptGetProperty"),
    (
        "api-ms-win-core-processenvironment-l1-1-0.dll",
        "SearchPathW",
    ),
    ("api-ms-win-security-base-l1-1-0.dll", "GetTokenInformation"),
    (
        "api-ms-win-shcore-unicodeansi-l1-1-0.dll",
        "SHUnicodeToAnsi",
    ),
    ("api-ms-win-core-registry-l2-1-0.dll", "RegDeleteKeyW"),
    (
        "api-ms-win-appmodel-runtime-l1-1-0.dll",
        "GetCurrentPackageId",
    ),
    (
        "api-ms-win-core-registry-l1-1-2.dll",
        "RegQueryMultipleValuesW",
    ),
    (
        "api-ms-win-core-winrt-robuffer-l1-1-0.dll",
        "RoGetBufferMarshaler",
    ),
    (
        "api-ms-win-core-delayload-l1-1-1.dll",
        "ResolveDelayLoadedAPI",
    ),
    (
        "api-ms-win-core-delayload-l1-1-0.dll",
        "DelayLoadFailureHook",
    ),
    ("nsi.dll", "NsiGetAllParameters"),
    ("oleaut32.dll", "Ordinal#8"),
    ("oleaut32.dll", "Ordinal#2"),
    ("oleaut32.dll", "Ordinal#6"),
    ("oleaut32.dll", "Ordinal#19"),
    ("oleaut32.dll", "Ordinal#26"),
    ("oleaut32.dll", "Ordinal#7"),
    ("oleaut32.dll", "Ordinal#20"),
    ("oleaut32.dll", "Ordinal#25"),
    ("oleaut32.dll", "Ordinal#411"),
    ("oleaut32.dll", "Ordinal#9"),
];
#[test]
fn report_remaining_runtime_imports() {
    let mut registry = ImportRegistry::new();
    register_standard_services(
        &mut registry,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    let mut resolved = 0;
    for &(module, symbol) in IMPORTS {
        let name = symbol
            .strip_prefix("Ordinal#")
            .map(|value| ImportName::Ordinal(value.parse().unwrap()))
            .unwrap_or_else(|| ImportName::Name(symbol.to_owned()));
        if registry
            .resolve(module, &name)
            .is_some_and(|service| service.status != xenora_loader::imports::ServiceStatus::Stub)
        {
            resolved += 1;
        } else {
            println!("unresolved {module}!{symbol}");
        }
    }
    println!(
        "inventory total={} resolved={} unresolved={}",
        IMPORTS.len(),
        resolved,
        IMPORTS.len() - resolved
    );
    assert_eq!(IMPORTS.len(), 225);
}

mod support;
#[test]
fn process_and_token_api_sets_preserve_checked_failure_results() {
    const CALLS: &[(&str, &str)] = &[
        (
            "api-ms-win-core-processthreads-l1-1-0.dll",
            "OpenProcessToken",
        ),
        ("api-ms-win-core-processthreads-l1-1-1.dll", "OpenProcess"),
        ("api-ms-win-security-base-l1-1-0.dll", "GetTokenInformation"),
        ("kernel32.dll", "GetLastError"),
    ];
    let mut guest = support::Guest::new(CALLS, &[]);
    assert_eq!(
        guest.call("OpenProcessToken", &[0xdead, 0, support::SCRATCH]),
        0
    );
    assert_eq!(guest.call("GetLastError", &[]), 6);
    assert_eq!(guest.call("OpenProcess", &[0, 0, 0xdead]), 0);
    assert_eq!(guest.call("GetLastError", &[]), 87);
    assert_eq!(
        guest.call("GetTokenInformation", &[0xdead, 1, 0, 0, support::SCRATCH]),
        0
    );
    assert_eq!(guest.call("GetLastError", &[]), 6);
}
