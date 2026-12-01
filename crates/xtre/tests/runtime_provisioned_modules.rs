// SPDX-License-Identifier: GPL-3.0-or-later

//! Exercise a provisioned DLL through the public XTRE host and guest APIs.

use xenora_loader::{
    ExitReason, imports::ImportRegistry, module_store::ProvisionedModuleStore,
    services::register_standard_services,
};
use xenora_xtre::{ApplicationConfig, RuntimeSession};

const LOADLIB: (&str, &[u8]) = (
    "loadlib-consumer.exe",
    include_bytes!("../../../fixtures/pe/loadlib/loadlib-consumer.exe"),
);
const REFCOUNT: (&str, &[u8]) = (
    "refcount-consumer.exe",
    include_bytes!("../../../fixtures/pe/refcount/refcount-consumer.exe"),
);
const FAIL_ATTACH: (&str, &[u8]) = (
    "failattach-consumer.exe",
    include_bytes!("../../../fixtures/pe/failattach/failattach-consumer.exe"),
);
const MODULE: &str = "xenora_loadlib.dll";
const PROVIDER: &[u8] = include_bytes!("../../../fixtures/pe/loadlib/xenora_loadlib.dll");
const MISSING_EXPORT: &[u8] =
    include_bytes!("../../../fixtures/pe/loadlib/xenora_loadlib_missing.dll");
const REFUSED_ATTACH: &[u8] =
    include_bytes!("../../../fixtures/pe/loadlib/xenora_loadlib_fail.dll");

fn assert_guest_result(
    label: &str,
    (name, image): (&str, &[u8]),
    providers: &[(&str, &[u8])],
    exit_status: u32,
    stdout: &[u8],
) {
    let session = RuntimeSession::new(ApplicationConfig::single(name, image, exit_status))
        .expect("prepare an isolated XTRE session");
    if !providers.is_empty() {
        let state = session.state();
        let mut services = ImportRegistry::new();
        register_standard_services(&mut services, state.clone());
        let mut store = ProvisionedModuleStore::new();
        for &(module, bytes) in providers {
            store
                .insert(module, bytes, &services)
                .unwrap_or_else(|error| panic!("admit original DLL {module}: {error}"));
        }
        state.set_provisioned_modules(store);
    }

    let report = session
        .launch()
        .unwrap_or_else(|failure| panic!("{label} failed to launch: {failure}"));
    assert_eq!(
        report.exit_reason,
        ExitReason::ProcessExit(exit_status),
        "{label}"
    );
    assert_eq!(report.exit_status, Some(exit_status), "{label}");
    assert_eq!(report.modules, 0, "{label} has no static companions");
    assert_eq!(report.open_handles, 0, "{label}");
    assert_eq!(report.standard_output, stdout, "{label}");
    assert!(report.standard_error.is_empty(), "{label}");
}

#[test]
fn provisioned_module_runs_attach_export_and_detach_through_xtre() {
    // The successful guest checks the export result and the TLS and DllMain
    // markers. The two console bytes come from the detach callbacks.
    assert_guest_result("initial launch", LOADLIB, &[(MODULE, PROVIDER)], 70, b"..");
    assert_guest_result("without a provider", LOADLIB, &[], 21, b"");
    assert_guest_result(
        "without the export",
        LOADLIB,
        &[(MODULE, MISSING_EXPORT)],
        22,
        b"",
    );
    assert_guest_result(
        "attach refused",
        LOADLIB,
        &[(MODULE, REFUSED_ATTACH)],
        21,
        b"",
    );
    assert_guest_result("fresh launch", LOADLIB, &[(MODULE, PROVIDER)], 70, b"..");
}

#[test]
fn provisioned_module_disappears_after_its_last_guest_reference() {
    // The guest sees the same handle twice, retains the module after its
    // first FreeLibrary and can no longer find it after the second.
    assert_guest_result("without a provider", REFCOUNT, &[], 31, b"");
    assert_guest_result(
        "final reference released",
        REFCOUNT,
        &[(MODULE, PROVIDER)],
        99,
        b"",
    );
}

#[test]
fn refused_nested_module_is_unregistered_in_the_same_xtre_session() {
    // The outer module's guest attach continues after the nested DllMain
    // refusal. The consumer reads two exports to check that the nested
    // call returned null and the refused module stayed unregistered.
    let providers = [
        (
            "xenora_nested_outer.dll",
            include_bytes!("../../../fixtures/pe/failattach/xenora_nested_outer.dll").as_slice(),
        ),
        (
            "xenora_nested_fail.dll",
            include_bytes!("../../../fixtures/pe/failattach/xenora_nested_fail.dll").as_slice(),
        ),
    ];
    assert_guest_result("nested attach refused", FAIL_ATTACH, &providers, 99, b"");
}
