// SPDX-License-Identifier: GPL-3.0-or-later

//! Truthful version query for the opt-in synthetic Gaming Runtime fixture.
//!
//! No installed Gaming Runtime service is represented by this fixture. It
//! therefore has neither a current nor an available service version.

use crate::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};

pub(super) fn register_unavailable_runtime_info(registry: &mut ImportRegistry) {
    registry.register_with_status(
        "xgameruntime.dll",
        "XSystemGetRuntimeInfo",
        ServiceStatus::Partial,
        move |args, _, memory| {
            // MSVC x64 returns the 16-byte aggregate through a hidden pointer
            // in RCX. The callee returns that same pointer in RAX.
            memory
                .check_write(args.rcx, 16)
                .map_err(ExitReason::MemoryFault)?;
            memory
                .write_bytes(args.rcx, &[0; 16])
                .map_err(ExitReason::MemoryFault)?;
            Ok(args.rcx)
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExitReason;
    use crate::cpu::CpuState;
    use crate::imports::Win64Args;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::{MockClock, ServicesState, gaming_runtime};
    use crate::startup::{StartupLayout, run_synthetic_startup};
    use std::sync::Arc;

    #[test]
    fn returns_exact_zero_versions_and_hidden_pointer() {
        let mut registry = ImportRegistry::new();
        register_unavailable_runtime_info(&mut registry);
        let handler = &registry
            .binding("xgameruntime.dll", "XSystemGetRuntimeInfo")
            .unwrap()
            .handler;
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x10000, &[0xa5; 24]).unwrap();
        let args = Win64Args {
            rcx: 0x10004,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0x8000,
        };
        assert_eq!(handler(&args, &mut cpu, &mut memory).unwrap(), args.rcx);
        let mut actual = [0; 24];
        memory.read_bytes(0x10000, &mut actual).unwrap();
        assert_eq!(&actual[..4], &[0xa5; 4]);
        assert_eq!(&actual[4..20], &[0; 16]);
        assert_eq!(&actual[20..], &[0xa5; 4]);
    }

    #[test]
    fn authored_pe_calls_query_before_and_after_synthetic_init() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let out = root.join("artifacts/gdk-runtime-info-test");
        assert!(
            std::process::Command::new("sh")
                .arg(root.join("tests/compat_fixtures/gdk_runtime_info/build.sh"))
                .arg(&out)
                .status()
                .unwrap()
                .success()
        );
        let bytes = std::fs::read(out.join("runtime-info.exe")).unwrap();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        gaming_runtime::register_synthetic_lifecycle(&mut registry, state);
        let result = run_synthetic_startup(
            &bytes,
            StartupLayout {
                image_base: 0x1_4000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: 0x3_0000_0000,
            },
            registry,
            1000,
        )
        .unwrap();
        assert_eq!(result.bound_imports, 3);
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    }
}
