// SPDX-License-Identifier: GPL-3.0-or-later

//! API-Set Redirection and Alias Resolution.
//!
//! Windows uses virtual DLL names (e.g. `api-ms-win-core-processthreads-l1-1-0.dll`)
//! that are redirected to canonical underlying modules (e.g. `kernel32.dll`, `KernelBase.dll`).
//!
//! This module resolves these virtual API-sets to canonical modules and vice-versa,
//! preventing duplicate stub generation and allowing unified handler lookup.
//! Source: Public Windows SDK `apisetcounters.h` and documented Microsoft API-set schema.

/// Resolve an API-set virtual DLL name to its canonical Windows module name.
///
/// API sets are matched exactly against [`get_api_sets_for_canonical`]. A name
/// that merely starts like a known family is not assumed to forward anywhere.
pub fn resolve_api_set_canonical(module: &str) -> &'static str {
    let lower = module.to_ascii_lowercase();
    for canonical in [
        "kernel32.dll",
        "ucrtbase.dll",
        "combase.dll",
        "advapi32.dll",
    ] {
        if get_api_sets_for_canonical(canonical).contains(&lower.as_str()) {
            return canonical;
        }
    }
    match lower.as_str() {
        "kernel32.dll" | "kernelbase.dll" => "kernel32.dll",
        "ucrtbase.dll" => "ucrtbase.dll",
        "combase.dll" | "ole32.dll" => "combase.dll",
        "ntdll.dll" => "ntdll.dll",
        "ws2_32.dll" => "ws2_32.dll",
        "advapi32.dll" => "advapi32.dll",
        "vcruntime140.dll" | "vcruntime140_1.dll" => "vcruntime140.dll",
        "msvcp140.dll" | "msvcp140_1.dll" | "msvcp140_2.dll" => "msvcp140.dll",
        _ => "unknown.dll",
    }
}

/// Known API sets that forward to the given canonical host module.
pub fn get_api_sets_for_canonical(canonical: &str) -> &'static [&'static str] {
    match canonical {
        "kernel32.dll" => &[
            // The heap sets carry the heapapi.h allocation services
            // (HeapAlloc, HeapFree, GetProcessHeap and the obsolete
            // Global/Local allocation family) and forward to kernel32 in the
            // Windows API-set schema.
            "api-ms-win-core-heap-l1-1-0.dll",
            "api-ms-win-core-heap-obsolete-l1-1-0.dll",
            // The processthreads set versions l1-1-0 through l1-1-8 all ship
            // in the Windows API-set schema and forward to kernel32; the
            // handwritten registry aliased the full range for the startup
            // information services, and the catalog preserves that resolution
            // exactly.
            "api-ms-win-core-processthreads-l1-1-0.dll",
            "api-ms-win-core-processthreads-l1-1-1.dll",
            "api-ms-win-core-processtopology-l1-1-0.dll",
            "api-ms-win-core-processthreads-l1-1-2.dll",
            "api-ms-win-core-processthreads-l1-1-3.dll",
            "api-ms-win-core-processthreads-l1-1-4.dll",
            "api-ms-win-core-processthreads-l1-1-5.dll",
            "api-ms-win-core-processthreads-l1-1-6.dll",
            "api-ms-win-core-processthreads-l1-1-7.dll",
            "api-ms-win-core-processthreads-l1-1-8.dll",
            // The kernel32-legacy umbrella versions ship in the schema for
            // downlevel reach; the downlevel kernel32 sets cover versions of
            // Windows before the API-set rearrangement.
            "api-ms-win-core-kernel32-legacy-l1-1-0.dll",
            "api-ms-win-core-kernel32-legacy-l1-1-1.dll",
            "api-ms-win-core-kernel32-legacy-l1-1-2.dll",
            "api-ms-win-core-kernel32-legacy-l1-1-3.dll",
            "api-ms-win-core-kernel32-legacy-l1-1-4.dll",
            "api-ms-win-core-kernel32-legacy-l1-1-5.dll",
            "api-ms-win-core-kernel32-legacy-l1-1-6.dll",
            "api-ms-win-downlevel-kernel32-l1-1-0.dll",
            "api-ms-win-downlevel-kernel32-l2-1-0.dll",
            "api-ms-win-core-synch-l1-1-0.dll",
            "api-ms-win-core-synch-l1-2-0.dll",
            "api-ms-win-core-synch-l1-2-1.dll",
            "api-ms-win-core-synch-ansi-l1-1-0.dll",
            "api-ms-win-core-sysinfo-l1-1-0.dll",
            "api-ms-win-core-sysinfo-l1-2-0.dll",
            "api-ms-win-core-version-l1-1-0.dll",
            "api-ms-win-core-profile-l1-1-0.dll",
            // These exact module-service aliases already existed in the handwritten registry.
            "api-ms-win-core-libraryloader-l1-1-0.dll",
            "api-ms-win-core-libraryloader-l1-1-1.dll",
            "api-ms-win-core-libraryloader-l1-2-0.dll",
            "api-ms-win-core-libraryloader-l1-2-1.dll",
            "api-ms-win-core-libraryloader-l1-2-2.dll",
            "api-ms-win-core-libraryloader-l1-2-3.dll",
            "api-ms-win-core-rtlsupport-l1-1-0.dll",
            "api-ms-win-core-rtlsupport-l1-2-0.dll",
            "api-ms-win-core-rtlsupport-l1-2-1.dll",
            "api-ms-win-core-rtlsupport-l1-2-2.dll",
            "api-ms-win-core-psapi-l1-1-0.dll",
            "api-ms-win-core-psapi-obsolete-l1-1-0.dll",
            "api-ms-win-core-file-l1-1-0.dll",
            "api-ms-win-core-file-l2-1-0.dll",
            "api-ms-win-core-errorhandling-l1-1-0.dll",
            "api-ms-win-core-windowserrorreporting-l1-1-0.dll",
            "api-ms-win-core-string-l1-1-0.dll",
            // The obsolete string set is on Microsoft's "Windows API sets"
            // page as well: it carries the legacy lstr family beside the
            // supported string set above.
            "api-ms-win-core-string-obsolete-l1-1-0.dll",
            "api-ms-win-core-localization-l1-2-0.dll",
            "api-ms-win-core-localization-l1-2-3.dll",
            "api-ms-win-core-console-l1-1-0.dll",
            "api-ms-win-core-console-l1-2-0.dll",
            "api-ms-win-core-console-l2-1-0.dll",
            "api-ms-win-core-processenvironment-l1-1-0.dll",
            "api-ms-win-core-processenvironment-l1-2-0.dll",
            "api-ms-win-core-debug-l1-1-0.dll",
            "api-ms-win-core-handle-l1-1-0.dll",
            "api-ms-win-core-interlocked-l1-1-0.dll",
            "api-ms-win-core-fibers-l1-1-0.dll",
            "api-ms-win-core-datetime-l1-1-1.dll",
            "api-ms-win-core-timezone-l1-1-0.dll",
            "api-ms-win-core-realtime-l1-1-0.dll",
            "api-ms-win-core-memory-l1-1-0.dll",
            // On Microsoft's "Windows API sets" page: the named-pipe set
            // carries the namedpipeapi.h services of kernel32.
            "api-ms-win-core-namedpipe-l1-1-0.dll",
            // Both are on Microsoft's "Windows API sets" page: the string
            // set carries the encoding conversions of stringapiset.h, the
            // localization set the code pages of winnls.h.
            "api-ms-win-core-string-l1-1-0.dll",
            "api-ms-win-core-localization-l1-2-0.dll",
            // The delay-load resolve functions are documented exports of the
            // l1-1-1 set only; the l1-1-0 set forwards DelayLoadFailureHook,
            // which Xenora does not implement.
            "api-ms-win-core-delayload-l1-1-1.dll",
        ],
        "ucrtbase.dll" => &[
            "api-ms-win-crt-math-l1-1-0.dll",
            "api-ms-win-crt-string-l1-1-0.dll",
            "api-ms-win-crt-stdio-l1-1-0.dll",
            "api-ms-win-crt-runtime-l1-1-0.dll",
            "api-ms-win-crt-heap-l1-1-0.dll",
            "api-ms-win-crt-time-l1-1-0.dll",
            "api-ms-win-crt-convert-l1-1-0.dll",
            "api-ms-win-crt-utility-l1-1-0.dll",
            "api-ms-win-crt-filesystem-l1-1-0.dll",
            "api-ms-win-crt-locale-l1-1-0.dll",
            "api-ms-win-crt-environment-l1-1-0.dll",
            "api-ms-win-crt-process-l1-1-0.dll",
            // The API set a program built with the mingw-w64 UCRT runtime
            // imports `memcpy` and `__C_specific_handler` from. That it
            // forwards to ucrtbase.dll is inferred from its name and from
            // Microsoft's "Universal CRT deployment" page, which says the
            // Universal CRT ships as ucrtbase.dll plus `api-ms-win-*.dll`
            // forwarders. No document naming this set was found.
            "api-ms-win-crt-private-l1-1-0.dll",
        ],
        // PSAPI's unprefixed exports share these API-set module names with
        // kernel32's K32-prefixed exports. Individual aliases remain explicit.
        "psapi.dll" => &[
            "api-ms-win-core-psapi-l1-1-0.dll",
            "api-ms-win-core-psapi-obsolete-l1-1-0.dll",
        ],
        "advapi32.dll" => &[
            // On Microsoft's "Windows API sets" page: the registry set
            // carries the current-user hive services of winreg.h.
            "api-ms-win-core-registry-l1-1-0.dll",
        ],
        // Microsoft's "Windows API sets" page lists the COM base set as
        // forwarding to combase.dll, the module that has carried the COM base
        // entry points since Windows 8.
        "combase.dll" => &[
            "api-ms-win-core-com-l1-1-0.dll",
            "api-ms-win-core-com-l1-1-1.dll",
            // Microsoft's winstring.h API metadata names these WinRT string
            // sets and ComBase.dll as the exporting module.
            "api-ms-win-core-winrt-string-l1-1-0.dll",
            "api-ms-win-core-winrt-string-l1-1-1.dll",
        ],
        _ => &[],
    }
}

/// Legacy modules Xenora serves with the same implementation as the canonical
/// host, as a documented approximation. These are *not* API sets: on real
/// Windows they are separate DLLs with their own CRT implementations and do
/// not forward to the canonical module. `msvcrt.dll` is the legacy CRT that
/// freestanding mingw-w64 binaries link against by default; the entry points
/// it shares with the modern CRT carry the same ABI, and the behavioural
/// differences (the legacy `printf` is not C99-exact, for example) sit in
/// corners a correct implementation accepts, so programs written against the
/// legacy module keep running. Where a real divergence is found, the entry
/// point must grow its own implementation instead of relying on this mapping.
///
/// `ole32.dll` is accepted as a compatibility module for individually listed
/// COM entries; this does not mean that its entire export set matches combase.
pub fn get_compat_modules_for_canonical(canonical: &str) -> &'static [&'static str] {
    match canonical {
        "ucrtbase.dll" => &["msvcrt.dll"],
        "combase.dll" => &["ole32.dll"],
        // kernelbase.dll is the modern implementation module: on real Windows
        // it genuinely exports the entry points kernel32 forwards, so serving
        // it with the same implementation is exact, not an approximation.
        "kernel32.dll" => &["kernelbase.dll"],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_listed_api_sets_resolve() {
        for unknown in [
            "api-ms-win-core-file-l9-9-9.dll",
            "api-ms-win-core-processthreads",
            "api-ms-win-core-filesomething.dll",
            "api-ms-win-crt-unknown-l1-1-0.dll",
            "api-ms-win-core-registry-l9-9-9.dll",
        ] {
            assert_eq!(
                resolve_api_set_canonical(unknown),
                "unknown.dll",
                "{unknown}"
            );
        }
        assert_eq!(
            resolve_api_set_canonical("API-MS-Win-Core-Memory-L1-1-0.DLL"),
            "kernel32.dll"
        );
        assert_eq!(
            resolve_api_set_canonical("API-MS-Win-Core-Registry-L1-1-0.DLL"),
            "advapi32.dll"
        );
    }

    #[test]
    fn compat_modules_are_not_api_sets() {
        assert_eq!(resolve_api_set_canonical("msvcrt.dll"), "unknown.dll");
        assert_eq!(
            get_compat_modules_for_canonical("ucrtbase.dll"),
            &["msvcrt.dll"]
        );
        assert_eq!(
            get_compat_modules_for_canonical("kernel32.dll"),
            &["kernelbase.dll"]
        );
    }

    #[test]
    fn test_api_set_resolution() {
        assert_eq!(
            resolve_api_set_canonical("api-ms-win-core-processthreads-l1-1-0.dll"),
            "kernel32.dll"
        );
        assert_eq!(
            resolve_api_set_canonical("api-ms-win-crt-math-l1-1-0.dll"),
            "ucrtbase.dll"
        );
        assert_eq!(
            resolve_api_set_canonical("api-ms-win-core-synch-l1-2-1.dll"),
            "kernel32.dll"
        );
    }

    #[test]
    fn com_base_resolves_through_its_api_set_and_ole32() {
        assert_eq!(
            resolve_api_set_canonical("api-ms-win-core-com-l1-1-0.dll"),
            "combase.dll"
        );
        assert_eq!(resolve_api_set_canonical("ole32.dll"), "combase.dll");
        assert_eq!(resolve_api_set_canonical("combase.dll"), "combase.dll");
        assert_eq!(
            get_compat_modules_for_canonical("combase.dll"),
            &["ole32.dll"]
        );
    }
}
