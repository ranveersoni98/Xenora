// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded guest-only session and process information contracts.
use super::{CURRENT_PROCESS, GuestObject, ServicesState};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;
use std::sync::Arc;

const PRIVATE: &str = "api-ms-win-crt-private-l1-1-0.dll";
const PROCESS_API: &str = "api-ms-win-core-processthreads-l1-1-0.dll";
// A single synthetic session, not a host session identifier.
const SESSION: u32 = 0;
fn valid_process_handle(s: &ServicesState, h: u64) -> bool {
    if h == CURRENT_PROCESS {
        return true;
    }
    matches!(
        s.objects
            .lock()
            .expect("guest object state")
            .handles
            .get(&h),
        Some(GuestObject::Process | GuestObject::ChildProcess(_))
    )
}
fn pid_exists(s: &ServicesState, pid: u32) -> bool {
    pid == s.process_id
        || s.objects
            .lock()
            .expect("guest object state")
            .child_processes
            .get(&pid)
            .and_then(|p| p.upgrade())
            .is_some()
}
fn nt_query(
    s: &ServicesState,
    m: &mut GuestMemory,
    h: u64,
    class: u32,
    out: u64,
    len: u32,
    returned: u64,
) -> Result<u64, ExitReason> {
    if !valid_process_handle(s, h) {
        return Ok(0xc0000008);
    }
    // ProcessSessionInformation and ProcessWow64Information. No debugger,
    // security token, protected-process or PEB information is synthesized.
    let bytes = match class {
        24 => SESSION.to_le_bytes().to_vec(),
        26 => 0u64.to_le_bytes().to_vec(), // guest architecture is x64, not WOW64
        _ => return Ok(0xc0000003),        // STATUS_INVALID_INFO_CLASS
    };
    if returned != 0 && m.validate_access(returned, 4, "write").is_err() {
        return Ok(0xc0000005);
    }
    if len != bytes.len() as u32 {
        if returned != 0 {
            m.write_u32(returned, bytes.len() as u32)
                .map_err(ExitReason::MemoryFault)?;
        }
        return Ok(0xc0000004);
    }
    if out == 0 || m.validate_access(out, bytes.len(), "write").is_err() {
        return Ok(0xc0000005);
    }
    m.write_bytes(out, &bytes)
        .map_err(ExitReason::MemoryFault)?;
    if returned != 0 {
        m.write_u32(returned, bytes.len() as u32)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(0)
}
pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    // The DLL filter only delegates the MSVC C++ exception code. This
    // bounded CRT has no matching C signal disposition for that code, so
    // neither ordinary hardware faults nor C++ throws are swallowed.
    // Evidence: public UCRT exception_filter implementation and the
    // existing CrtStartup exception-action table.
    registry.register_with_status(
        PRIVATE,
        "_o__seh_filter_dll",
        ServiceStatus::Partial,
        |_, _, _| Ok(0),
    );
    let s = Arc::clone(state);
    registry.register_with_status(
        PRIVATE,
        "_o___std_type_info_destroy_list",
        ServiceStatus::Partial,
        move |a, _, m| super::synch::phoenix_destroy_private_type_names(&s, m, a.rcx),
    );
    let s = Arc::clone(state);
    registry.register_with_status(
        PROCESS_API,
        "ProcessIdToSessionId",
        ServiceStatus::Partial,
        move |a, c, m| {
            if !pid_exists(&s, a.rcx as u32) {
                return s.fail(c.gs_base, 87, 0);
            }
            if a.rdx == 0 || m.validate_access(a.rdx, 4, "write").is_err() {
                return s.fail(c.gs_base, 998, 0);
            }
            m.write_u32(a.rdx, SESSION)
                .map_err(ExitReason::MemoryFault)?;
            Ok(1)
        },
    );
    let s = Arc::clone(state);
    registry.register_with_status(
        "ntdll.dll",
        "NtQueryInformationProcess",
        ServiceStatus::Partial,
        move |a, _, m| {
            let returned = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            nt_query(&s, m, a.rcx, a.rdx as u32, a.r8, a.r9 as u32, returned)
        },
    );
}
