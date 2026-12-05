// SPDX-License-Identifier: GPL-3.0-or-later

//! Original PE32+ loopback guests using the production import registry and
//! cooperative or explicitly opt-in parallel guest-thread schedulers. No host
//! network connections are needed.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{
    StartupLayout, run_synthetic_startup_interpreted_scheduled, run_synthetic_startup_scheduled,
    run_synthetic_startup_scheduled_parallel,
};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

const LOOPBACK_IMPORTS: &[(&str, &str)] = &[
    ("kernel32.dll", "CreateThread"),
    ("kernel32.dll", "CreateEventW"),
    ("kernel32.dll", "SetEvent"),
    ("kernel32.dll", "GetCurrentThreadId"),
    ("kernel32.dll", "WaitForSingleObject"),
    ("kernel32.dll", "GetExitCodeThread"),
    ("kernel32.dll", "CloseHandle"),
    ("ws2_32.dll", "WSAStartup"),
    ("ws2_32.dll", "WSASocketW"),
    ("ws2_32.dll", "bind"),
    ("ws2_32.dll", "listen"),
    ("ws2_32.dll", "connect"),
    ("ws2_32.dll", "accept"),
    ("ws2_32.dll", "getsockname"),
    ("ws2_32.dll", "send"),
    ("ws2_32.dll", "recv"),
    ("ws2_32.dll", "sendto"),
    ("ws2_32.dll", "recvfrom"),
    ("ws2_32.dll", "ioctlsocket"),
    ("ws2_32.dll", "WSAGetLastError"),
    ("ws2_32.dll", "closesocket"),
    ("ws2_32.dll", "WSACleanup"),
];

const OVERLAPPED_IMPORTS: &[(&str, &str)] = &[
    ("kernel32.dll", "CreateThread"),
    ("kernel32.dll", "CreateIoCompletionPort"),
    ("kernel32.dll", "GetQueuedCompletionStatus"),
    ("kernel32.dll", "GetQueuedCompletionStatusEx"),
    ("kernel32.dll", "GetLastError"),
    ("kernel32.dll", "CreateEventW"),
    ("kernel32.dll", "WaitForSingleObject"),
    ("ws2_32.dll", "WSASocketW"),
    ("ws2_32.dll", "WSASend"),
    ("ws2_32.dll", "WSASendTo"),
    ("ws2_32.dll", "WSARecv"),
    ("ws2_32.dll", "WSARecvFrom"),
    ("ws2_32.dll", "WSAGetOverlappedResult"),
    ("ws2_32.dll", "WSAGetLastError"),
];

const EXTENSION_IMPORTS: &[(&str, &str)] = &[
    ("kernel32.dll", "CreateIoCompletionPort"),
    ("kernel32.dll", "GetQueuedCompletionStatus"),
    ("kernel32.dll", "CancelIoEx"),
    ("kernel32.dll", "CloseHandle"),
    ("ws2_32.dll", "WSAStartup"),
    ("ws2_32.dll", "WSASocketW"),
    ("ws2_32.dll", "bind"),
    ("ws2_32.dll", "listen"),
    ("ws2_32.dll", "getsockname"),
    ("ws2_32.dll", "WSAIoctl"),
    ("ws2_32.dll", "setsockopt"),
    ("ws2_32.dll", "send"),
    ("ws2_32.dll", "WSARecv"),
    ("ws2_32.dll", "WSAGetOverlappedResult"),
    ("kernel32.dll", "GetLastError"),
    ("ws2_32.dll", "WSAGetLastError"),
    ("ws2_32.dll", "closesocket"),
    ("ws2_32.dll", "WSACleanup"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Execution {
    Dbt,
    Interpreter,
    ParallelDbt,
}

fn run_guest(
    image: &str,
    quantum: usize,
    required_imports: impl IntoIterator<Item = (&'static str, &'static str)>,
) {
    run_guest_engine(image, quantum, required_imports, Execution::Dbt);
}

fn run_guest_parallel(
    image: &str,
    quantum: usize,
    required_imports: impl IntoIterator<Item = (&'static str, &'static str)>,
) {
    run_guest_engine(image, quantum, required_imports, Execution::ParallelDbt);
}

fn run_guest_engine(
    image: &str,
    quantum: usize,
    required_imports: impl IntoIterator<Item = (&'static str, &'static str)>,
    execution: Execution,
) {
    let out = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("{image}-q{quantum}-{}", std::process::id()));
    let builder = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/compat_fixtures/build-winsock-loopback.sh");
    let build = Command::new("sh")
        .arg(builder)
        .arg(&out)
        .output()
        .expect("build authored Winsock guests");
    assert!(
        build.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let bytes = std::fs::read(out.join(image)).expect("read authored PE32+ guest");
    let probe = probe_pe_bytes(&bytes, &ProbeConfig::default()).expect("inspect guest PE");
    assert_eq!(probe.import_error, None);
    for (dll, symbol) in required_imports {
        assert!(
            probe
                .imports
                .iter()
                .any(|import| { import.dll.eq_ignore_ascii_case(dll) && import.symbol == symbol }),
            "{image} must import {dll}!{symbol}"
        );
    }

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let layout = StartupLayout {
        image_base: 0x1_4000_0000,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    };
    let result = match execution {
        Execution::Interpreter => run_synthetic_startup_interpreted_scheduled(
            &bytes,
            layout,
            registry,
            Arc::clone(&state),
            1_000_000,
            quantum,
            |_| {},
        ),
        Execution::ParallelDbt => run_synthetic_startup_scheduled_parallel(
            &bytes,
            layout,
            registry,
            Arc::clone(&state),
            1_000_000,
            quantum,
            2,
            |_| {},
        ),
        Execution::Dbt => run_synthetic_startup_scheduled(
            &bytes,
            layout,
            registry,
            Arc::clone(&state),
            1_000_000,
            quantum,
            |_| {},
        ),
    }
    .unwrap_or_else(|error| panic!("{image} at quantum {quantum}: {error}"));
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "{image} at quantum {quantum}, after {} guest instructions",
        result.execution.instructions_executed
    );
    if execution == Execution::Dbt {
        assert!(result.dbt_metrics.native_bytes_emitted > 0);
    }
    assert_eq!(state.exit_status(), Some(0));
    assert!(state.standard_error().is_empty());
    assert_eq!(state.open_handle_count(), 0);
}

#[test]
fn tcp_and_udp_echo_quantum_1() {
    run_guest(
        "winsock-loopback.exe",
        1,
        LOOPBACK_IMPORTS
            .iter()
            .copied()
            .chain([("ws2_32.dll", "socket")]),
    );
}

#[test]
fn tcp_and_udp_echo_quantum_64() {
    run_guest(
        "winsock-loopback.exe",
        64,
        LOOPBACK_IMPORTS
            .iter()
            .copied()
            .chain([("ws2_32.dll", "socket")]),
    );
}

#[test]
fn socket_iocp_quantum_1() {
    run_guest(
        "winsock-overlapped-witness.exe",
        1,
        OVERLAPPED_IMPORTS.iter().copied(),
    );
}

#[test]
fn socket_iocp_quantum_64() {
    run_guest(
        "winsock-overlapped-witness.exe",
        64,
        OVERLAPPED_IMPORTS.iter().copied(),
    );
}

#[test]
fn socket_extensions_quantum_1() {
    run_guest(
        "winsock-extension-witness.exe",
        1,
        EXTENSION_IMPORTS.iter().copied(),
    );
}

#[test]
fn socket_extensions_quantum_64() {
    run_guest(
        "winsock-extension-witness.exe",
        64,
        EXTENSION_IMPORTS.iter().copied(),
    );
}

#[test]
fn socket_iocp_interpreter_quantum_1() {
    run_guest_engine(
        "winsock-overlapped-witness.exe",
        1,
        OVERLAPPED_IMPORTS.iter().copied(),
        Execution::Interpreter,
    );
}

#[test]
fn socket_iocp_interpreter_quantum_64() {
    run_guest_engine(
        "winsock-overlapped-witness.exe",
        64,
        OVERLAPPED_IMPORTS.iter().copied(),
        Execution::Interpreter,
    );
}

#[test]
fn socket_extensions_interpreter_quantum_1() {
    run_guest_engine(
        "winsock-extension-witness.exe",
        1,
        EXTENSION_IMPORTS.iter().copied(),
        Execution::Interpreter,
    );
}

#[test]
fn socket_extensions_interpreter_quantum_64() {
    run_guest_engine(
        "winsock-extension-witness.exe",
        64,
        EXTENSION_IMPORTS.iter().copied(),
        Execution::Interpreter,
    );
}

#[test]
fn socket_iocp_parallel_quantum_1() {
    run_guest_parallel(
        "winsock-overlapped-witness.exe",
        1,
        OVERLAPPED_IMPORTS.iter().copied(),
    );
}

#[test]
fn socket_iocp_parallel_quantum_64() {
    run_guest_parallel(
        "winsock-overlapped-witness.exe",
        64,
        OVERLAPPED_IMPORTS.iter().copied(),
    );
}

#[test]
fn socket_extensions_parallel_quantum_1() {
    run_guest_parallel(
        "winsock-extension-witness.exe",
        1,
        EXTENSION_IMPORTS.iter().copied(),
    );
}

#[test]
fn socket_extensions_parallel_quantum_64() {
    run_guest_parallel(
        "winsock-extension-witness.exe",
        64,
        EXTENSION_IMPORTS.iter().copied(),
    );
}

#[test]
fn wsasocket_udp_quantum_1() {
    run_guest(
        "winsock-wsasocket-udp-witness.exe",
        1,
        LOOPBACK_IMPORTS.iter().copied(),
    );
}

#[test]
fn wsasocket_udp_quantum_64() {
    run_guest(
        "winsock-wsasocket-udp-witness.exe",
        64,
        LOOPBACK_IMPORTS.iter().copied(),
    );
}
