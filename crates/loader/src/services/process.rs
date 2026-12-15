// SPDX-License-Identifier: GPL-3.0-or-later

//! Process termination, exit codes and the executable CRT exception filter.
//!
//! The guest can name its own process and synthetic children. No service
//! here reaches a host process.

const INVALID_HANDLE: u64 = u64::MAX;
use super::crt_startup::ExceptionAction;
use super::modules::ModuleCatalog;
use super::{
    CURRENT_PROCESS, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOACCESS,
    ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED, GuestObject, KERNEL32, ServicesState,
};
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;
use crate::module_runtime::{RuntimeProcessExitTask, release_process_modules};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Next app-state registration token. Tokens are opaque to the guest (it
/// stores each one and hands it back to the matching unregister), so they
/// only have to differ per registration.
static NEXT_APP_STATE_REGISTRATION: AtomicU64 = AtomicU64::new(0x10);

const PROCESS_THREADS_API: &str = "api-ms-win-core-processthreads-l1-1-0.dll";
const UCRT: &str = "ucrtbase.dll";
const CRT_RUNTIME_API: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
/// The exit code `abort` ends the process with (Microsoft Learn, "abort").
pub(crate) const ABORT_STATUS: u32 = 3;
/// GetExitCodeProcess result while the process runs (Microsoft Learn,
/// "GetExitCodeProcess").
const STILL_ACTIVE: u32 = 259;
const MAX_LAUNCH_STRING_UNITS: u64 = 4096;
type LaunchStringReader = fn(&GuestMemory, u64) -> Result<String, u32>;
const EXCEPTION_CONTINUE_SEARCH: u64 = 0;
const EXCEPTION_CONTINUE_EXECUTION: u64 = u32::MAX as u64;

struct ResumeAfterSignal;

impl CallbackTask for ResumeAfterSignal {
    fn resume(&mut self, _: u64, _: u64, _: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        // The signal handler is void. The surrounding filter owns the
        // exception context and applies this disposition after we return.
        Ok(CallbackStep::Return(EXCEPTION_CONTINUE_EXECUTION))
    }
}

/// Parse a `CreateProcess` command line into argv by the rules the CRT
/// documents for every Windows process (Microsoft Learn, "Parsing C++
/// Command-Line Arguments"): whitespace delimits outside quotes, quotes
/// toggle quoting without surviving, backslashes are literal except before
/// a quote where pairs collapse to one literal backslash and a lone trailing
/// backslash escapes the quote.
pub(crate) fn parse_command_line(command_line: &str) -> Vec<String> {
    let chars: Vec<char> = command_line.chars().collect();
    let mut argv = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        while at < chars.len() && (chars[at] == ' ' || chars[at] == '\t') {
            at += 1;
        }
        if at >= chars.len() {
            break;
        }
        let mut argument = String::new();
        let mut quoted = false;
        while at < chars.len() {
            let ch = chars[at];
            if ch == '\\' {
                let mut backslashes = 0;
                while at < chars.len() && chars[at] == '\\' {
                    backslashes += 1;
                    at += 1;
                }
                if at < chars.len() && chars[at] == '"' {
                    // Before a quote the pairs collapse, and a leftover lone
                    // backslash escapes the quote itself.
                    for _ in 0..backslashes / 2 {
                        argument.push('\\');
                    }
                    if backslashes % 2 == 1 {
                        argument.push('"');
                    } else {
                        quoted = !quoted;
                    }
                    at += 1;
                } else {
                    for _ in 0..backslashes {
                        argument.push('\\');
                    }
                }
                continue;
            }
            if ch == '"' {
                // Inside quotes a doubled quote pair is one literal quote -
                // the undocumented-but-universal third rule the CRT and the
                // runtime both implement.
                if quoted && chars.get(at + 1) == Some(&'"') {
                    argument.push('"');
                    at += 2;
                    continue;
                }
                quoted = !quoted;
                at += 1;
                continue;
            }
            if !quoted && (ch == ' ' || ch == '\t') {
                break;
            }
            argument.push(ch);
            at += 1;
        }
        argv.push(argument);
    }
    argv
}

/// Read one NUL-terminated narrow string with a scan cap, empty for a null
/// pointer as the Win32 convention treats it.
fn narrow_string(memory: &GuestMemory, address: u64) -> Result<String, u32> {
    if address == 0 {
        return Ok(String::new());
    }
    let mut bytes = Vec::new();
    for offset in 0..MAX_LAUNCH_STRING_UNITS {
        let at = address.checked_add(offset).ok_or(ERROR_NOACCESS)?;
        let byte = memory.read_u8(at).map_err(|_| ERROR_NOACCESS)?;
        if byte == 0 {
            return String::from_utf8(bytes).map_err(|_| ERROR_INVALID_PARAMETER);
        }
        bytes.push(byte);
    }
    Err(ERROR_INVALID_PARAMETER)
}

fn wide_string(memory: &GuestMemory, address: u64) -> Result<String, u32> {
    if address == 0 {
        return Ok(String::new());
    }
    let mut units = Vec::new();
    for index in 0..MAX_LAUNCH_STRING_UNITS {
        let at = address.checked_add(index * 2).ok_or(ERROR_NOACCESS)?;
        let unit = memory.read_u16(at).map_err(|_| ERROR_NOACCESS)?;
        if unit == 0 {
            return String::from_utf16(&units).map_err(|_| ERROR_INVALID_PARAMETER);
        }
        units.push(unit);
    }
    Err(ERROR_INVALID_PARAMETER)
}

/// Reads `NAME=value` strings in the encoding selected by the creation
/// flags. An empty string ends the block. Xenora reads at most 32,768 bytes.
fn read_environment_block(
    memory: &GuestMemory,
    address: u64,
    wide: bool,
) -> Result<Vec<(String, String)>, u32> {
    const MAX_BLOCK_BYTES: usize = 32768;
    let unit = if wide { 2 } else { 1 };
    let mut entries = Vec::new();
    let mut at = address;
    let mut read = 0usize;
    loop {
        let mut bytes = Vec::new();
        loop {
            if read >= MAX_BLOCK_BYTES {
                return Err(ERROR_INVALID_PARAMETER);
            }
            let mut unit_bytes = [0u8; 2];
            memory
                .read_bytes(at, &mut unit_bytes[..unit])
                .map_err(|_| ERROR_NOACCESS)?;
            at = at.checked_add(unit as u64).ok_or(ERROR_NOACCESS)?;
            read += unit;
            if unit_bytes[..unit] == [0, 0][..unit] {
                break;
            }
            bytes.extend_from_slice(&unit_bytes[..unit]);
        }
        if bytes.is_empty() {
            return Ok(entries);
        }
        let text = if wide {
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .collect();
            String::from_utf16_lossy(&units)
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        };
        if let Some((name, value)) = text.split_once('=') {
            entries.push((name.to_owned(), value.to_owned()));
        }
    }
}

/// `CreateProcessA/W` (processthreadsapi.h): create the deferred child object
/// and its first thread handle, capture the execution spec, and answer the
/// process information. Nothing runs here - the machine executes the child
/// when the parent waits on it or reads a pipe it feeds. x64 offsets are
/// the documented layout: `dwFlags` at 60, the standard handles at 80, 88
/// and 96; `STARTF_USESTDHANDLES` is 0x100.
fn create_process(
    state: &Arc<ServicesState>,
    args: &crate::imports::Win64Args,
    teb: u64,
    memory: &mut GuestMemory,
    read_string: LaunchStringReader,
) -> Result<u64, ExitReason> {
    use super::PendingChild;
    const CREATE_UNICODE_ENVIRONMENT: u32 = 0x400;
    const STARTF_USESTDHANDLES: u32 = 0x100;
    let application = match read_string(memory, args.rcx) {
        Ok(text) => text,
        Err(error) => return state.fail(teb, error, 0),
    };
    let command_line = match read_string(memory, args.rdx) {
        Ok(text) => text,
        Err(error) => return state.fail(teb, error, 0),
    };
    // The image the child runs: the application name when given, the first
    // command-line token otherwise, as CreateProcess documents. Only the
    // program's own image can re-execute - the machine keeps no other
    // executable, exactly as the CRT spawn surface answers it.
    let argv = parse_command_line(if command_line.is_empty() {
        &application
    } else {
        &command_line
    });
    let image_name = if application.is_empty() {
        argv.first().cloned().unwrap_or_default()
    } else {
        application.clone()
    };
    let expected = state.spawn_image_name();
    let trailing = image_name
        .rsplit(|byte| ['\\', '/'].contains(&byte))
        .next()
        .unwrap_or(&image_name);
    if image_name.is_empty() || !trailing.eq_ignore_ascii_case(&expected) {
        return state.fail(teb, 2, 0); // ERROR_FILE_NOT_FOUND
    }
    if argv.is_empty() {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let startup = args.get(8, memory).map_err(ExitReason::MemoryFault)?;
    let info = args.get(9, memory).map_err(ExitReason::MemoryFault)?;
    if startup == 0 || info == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    if memory.check_write(info, 24).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }

    // Without STARTF_USESTDHANDLES, the child uses the parent's defaults.
    let Some(flags) = startup
        .checked_add(60)
        .and_then(|address| memory.read_u32(address).ok())
    else {
        return state.fail(teb, ERROR_NOACCESS, 0);
    };
    let mut std_handles = [0u64; 3];
    if flags & STARTF_USESTDHANDLES != 0 {
        for (slot, offset) in std_handles.iter_mut().zip([80, 88, 96]) {
            let Some(handle) = startup
                .checked_add(offset)
                .and_then(|address| memory.read_u64(address).ok())
            else {
                return state.fail(teb, ERROR_NOACCESS, 0);
            };
            *slot = handle;
        }
    }

    // An explicit environment block is the child's whole environment, as
    // CreateProcess documents it: `NAME=value` entries terminated by one
    // empty entry. The creation flags select the encoding independently of
    // the command-line encoding. A null pointer preserves inheritance.
    let environment_pointer = args.get(6, memory).map_err(ExitReason::MemoryFault)?;
    let mut environment = None;
    if environment_pointer != 0 {
        let flags = args.get(5, memory).map_err(ExitReason::MemoryFault)? as u32;
        let unicode = flags & CREATE_UNICODE_ENVIRONMENT != 0;
        match read_environment_block(memory, environment_pointer, unicode) {
            Ok(entries) => environment = Some(entries),
            Err(error) => return state.fail(teb, error, 0),
        }
    }

    // Reserve every required handle before publishing the unsignaled child.
    let mut objects = state.objects.lock().expect("guest object state");
    let inherited_pipes = std_handles.map(|handle| match objects.handles.get(&handle) {
        Some(GuestObject::Pipe { state, write }) => Some(GuestObject::Pipe {
            state: Arc::clone(state),
            write: *write,
        }),
        _ => None,
    });
    let handle_count = 2 + inherited_pipes.iter().flatten().count();
    if objects.handle_after(handle_count).is_none() {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    }
    let process_handle = objects.next_handle().expect("reserved process handle");
    let process = objects.insert_child_process(process_handle, STILL_ACTIVE, false);
    let process_id = process.id;
    let thread_handle = objects.next_handle().expect("reserved thread handle");
    objects.insert_handle(thread_handle, GuestObject::Thread(0));
    // The pending child owns a separate handle for each redirected pipe
    // descriptor. Closing the parent's handle leaves that endpoint alive.
    for (slot, pipe) in std_handles.iter_mut().zip(inherited_pipes) {
        if let Some(pipe) = pipe {
            let handle = objects.next_handle().expect("reserved pipe handle");
            objects.insert_handle(handle, pipe);
            objects.pipe_ref_add(handle);
            *slot = handle;
        }
    }
    drop(objects);
    let spec = PendingChild {
        argv,
        process,
        standard_handles: std_handles,
        environment,
    };
    state
        .pending_children
        .lock()
        .expect("pending children")
        .insert(process_id, spec);
    memory
        .write_u64(info, process_handle)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(info + 8, thread_handle)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(info + 16, process_id)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(info + 20, thread_handle as u32)
        .map_err(ExitReason::MemoryFault)?;
    Ok(1)
}

// ---- typed process-query services, one per catalog handler ----

/// TH32SNAPPROCESS: the process enumeration flag of the snapshot creation.
const SNAPPROCESS: u64 = 2;

/// CreateToolhelp32Snapshot opens the process enumeration exactly as
/// documented: the machine's processes are its one process, so a snapshot
/// of another process's space does not exist.
pub(super) fn create_toolhelp32_snapshot_typed(
    state: &ServicesState,
    teb: u64,
    flags: u64,
    pid: u64,
) -> Result<u64, ExitReason> {
    if flags != SNAPPROCESS {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if pid != 0 && pid != u64::from(state.process_id) {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let mut objects = state.objects.lock().expect("guest object state");
    let Some(handle) = objects.next_handle() else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    objects.insert_handle(handle, super::GuestObject::Snapshot);
    Ok(handle)
}

/// The Process32 enumeration answers the machine's one process exactly as
/// documented: the first call packs the entry, the next ends the list.
/// PROCESSENTRY32 layout: dwSize, cntUsage, th32ProcessID,
/// th32DefaultHeapID, th32ModuleID, cntThreads, th32ParentProcessID,
/// pcPriClassBase, dwFlags, then the exe file name.
pub(super) fn process32_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    handle: u64,
    entry: u64,
    first: bool,
    wide: bool,
) -> Result<u64, ExitReason> {
    {
        let objects = state.objects.lock().expect("guest object state");
        if !matches!(
            objects.handles.get(&handle),
            Some(super::GuestObject::Snapshot)
        ) {
            return state.fail(teb, ERROR_INVALID_HANDLE, 0);
        }
    }
    if !first {
        return state.fail(teb, 259, 0); // ERROR_NO_MORE_FILES
    }
    if entry == 0 || memory.check_write(entry, 8).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    let size = memory.read_u32(entry).map_err(ExitReason::MemoryFault)?;
    let entry_size = if wide { 0x248u32 } else { 0x128u32 };
    if size < entry_size {
        return state.fail(teb, 111, 0); // ERROR_BUFFER_OVERFLOW
    }
    let zero = vec![0u8; entry_size as usize];
    if memory.write_bytes(entry, &zero).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    memory
        .write_u32(entry, entry_size)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(entry + 8, state.process_id)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(entry + 0x18, 1)
        .map_err(ExitReason::MemoryFault)?; // cntThreads
    let name: Vec<u8> = if wide {
        "xenora-guest.exe"
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect()
    } else {
        b"xenora-guest.exe\0".to_vec()
    };
    memory
        .write_bytes(entry + 0x28, &name)
        .map_err(ExitReason::MemoryFault)?;
    Ok(1)
}

/// Cross-process machinery does not exist on a machine with one process: a
/// remote thread in another process has no target, directory watching has
/// no watcher machinery, and a named pipe's cross-process meaning is empty.
/// Each is honestly unsupported rather than a silent no-op.
pub(super) fn cross_process_unsupported_typed(
    state: &ServicesState,
    teb: u64,
) -> Result<u64, ExitReason> {
    state.fail(teb, ERROR_NOT_SUPPORTED, INVALID_HANDLE)
}

/// FlushProcessWriteBuffers records one synthetic barrier of hardware memory
/// ordering exactly as documented.
pub(super) fn flush_process_write_buffers_typed(state: &ServicesState) -> Result<u64, ExitReason> {
    state.flush_process_write_buffers();
    Ok(0)
}

/// OpenProcess opens the machine's processes exactly as documented: its one
/// process and its spawned children; any other id does not exist.
pub(super) fn open_process_typed(
    state: &ServicesState,
    teb: u64,
    pid: u64,
) -> Result<u64, ExitReason> {
    let pid = pid as u32;
    let mut objects = state.objects.lock().expect("guest object state");
    let child = objects
        .child_processes
        .get(&pid)
        .and_then(|process| process.upgrade());
    let Some(handle) = objects.next_handle() else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    if pid == 0x4100 {
        objects.insert_handle(handle, GuestObject::Process);
        return Ok(handle);
    }
    if let Some(process) = child {
        objects.insert_handle(handle, GuestObject::ChildProcess(process));
        return Ok(handle);
    }
    state.fail(teb, ERROR_INVALID_PARAMETER, 0)
}

/// ReadProcessMemory on the machine's one process is the guest memory
/// itself exactly as documented: the copy is exact and bounded by the guest
/// address space.
#[allow(clippy::too_many_arguments)]
pub(super) fn read_process_memory_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    handle: u64,
    source: u64,
    dest: u64,
    count: u64,
    read_out: u64,
) -> Result<u64, ExitReason> {
    {
        let objects = state.objects.lock().expect("guest object state");
        if !matches!(objects.handles.get(&handle), Some(GuestObject::Process)) {
            return state.fail(teb, ERROR_INVALID_HANDLE, 0);
        }
    }
    let mut bytes = Vec::new();
    for index in 0..count {
        let byte = memory
            .read_u8(source + index)
            .map_err(ExitReason::MemoryFault)?;
        bytes.push(byte);
    }
    if dest == 0 {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    memory
        .write_bytes(dest, &bytes)
        .map_err(ExitReason::MemoryFault)?;
    if read_out != 0 {
        memory
            .write_u64(read_out, count)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(1)
}

/// IsWow64Process answers zero exactly: the machine is x64 throughout and
/// nothing runs under WOW64.
pub(super) fn is_wow64_process_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    output: u64,
) -> Result<u64, ExitReason> {
    if output == 0 || memory.check_write(output, 4).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    memory
        .write_u32(output, 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(1)
}

/// GetProcessTimes answers the four FILETIME outputs exactly as documented:
/// creation, exit, kernel and user. A live process has no exit time; the
/// clock answers the rest, kernel and user time being the whole run as far
/// as the guest can measure.
#[allow(clippy::too_many_arguments)]
pub(super) fn get_process_times_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    handle: u64,
    creation_out: u64,
    exit_out: u64,
    kernel_out: u64,
    user_out: u64,
) -> Result<u64, ExitReason> {
    if handle != super::CURRENT_PROCESS {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    let now = state.clock.now_filetime();
    for (pointer, value) in [
        (creation_out, now),
        (exit_out, 0),
        (kernel_out, now),
        (user_out, now),
    ] {
        if pointer == 0 {
            return state.fail(teb, ERROR_NOACCESS, 0);
        }
        memory
            .write_u64(pointer, value)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(1)
}

fn finish_abrupt_shutdown(
    state: &ServicesState,
    catalog: &ModuleCatalog,
    status: u32,
    teb: u64,
    memory: &mut GuestMemory,
) -> ExitReason {
    let status = state.reserve_process_shutdown(status).0;
    state.stop_other_process_threads(teb, status, memory);
    release_process_modules(catalog, state, memory);
    state.signal_process_shutdown_caller(teb, status);
    ExitReason::ProcessExit(state.exit_process(status))
}

fn start_normal_shutdown(
    state: &Arc<ServicesState>,
    catalog: &ModuleCatalog,
    status: u32,
    teb: u64,
    memory: &mut GuestMemory,
) -> Result<CallbackStart, ExitReason> {
    let (status, first) = state.reserve_process_shutdown(status);
    if !first {
        // ExitProcess is non-returning, even when a detach callback calls it.
        // Complete ownership cleanup immediately without recursive detach.
        return Err(finish_abrupt_shutdown(state, catalog, status, teb, memory));
    }
    state.stop_other_process_threads(teb, status, memory);
    let mut task = RuntimeProcessExitTask::new(catalog.clone(), state.clone(), status);
    match task.resume(0, teb, memory)? {
        CallbackStep::Call { entry, args } => Ok(CallbackStart::Call {
            task: Box::new(task),
            entry,
            args,
        }),
        CallbackStep::Return(_) => unreachable!("process exit does not return"),
    }
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    // ExitProcess ends other threads, then runs initialized runtime DLLs'
    // termination detaches before closing handles and recording the status.
    let s = Arc::clone(state);
    let direct_state = Arc::clone(state);
    let catalog = registry.module_catalog.clone();
    let direct_catalog = catalog.clone();
    registry.register_callback_task_with_handler(
        KERNEL32,
        "ExitProcess",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            // Host calls directly to a registry handler have no guest callback
            // dispatcher. Preserve the immediate-exit contract when there are
            // no detach callbacks to execute.
            let has_callbacks = direct_catalog.get().is_some_and(|modules| {
                modules.process_detach_order().iter().any(|&base| {
                    modules
                        .detach_init(base)
                        .is_some_and(|init| init.dll_main != 0 || !init.tls_callbacks.is_empty())
                })
            });
            if has_callbacks && !direct_state.process_shutdown_started() {
                return Err(ExitReason::ServiceAbiViolation);
            }
            match start_normal_shutdown(
                &direct_state,
                &direct_catalog,
                args.rcx as u32,
                cpu.gs_base,
                memory,
            ) {
                Err(reason) => Err(reason),
                Ok(_) => unreachable!("direct process exit has no guest callbacks"),
            }
        },
        move |args, teb, memory, _| {
            start_normal_shutdown(&s, &catalog, args.rcx as u32, teb, memory)
        },
    );
    registry.alias(PROCESS_THREADS_API, KERNEL32, "ExitProcess");

    // Microsoft asks for the write queues of processors running the process
    // and guarantees visibility between them. The cooperative guest scheduler
    // has no simultaneous processors and the host has no processor queue to
    // flush, so Xenora orders host-visible guest memory accesses with a
    // sequential-consistency fence and records the request in a generation
    // counter. It is partial, not an interprocessor-interrupt model or a claim
    // of hardware memory ordering.

    // The current-process pseudo-handle ends the guest immediately. DLL
    // detach callbacks do not run on this abrupt termination path.
    let s = Arc::clone(state);
    let catalog = registry.module_catalog.clone();
    registry.register(KERNEL32, "TerminateProcess", move |args, cpu, memory| {
        if args.rcx != CURRENT_PROCESS {
            return s.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
        }
        Err(finish_abrupt_shutdown(
            &s,
            &catalog,
            args.rdx as u32,
            cpu.gs_base,
            memory,
        ))
    });

    // A running process has no exit code yet, so the guest, which only runs
    // while its process does, always reads STILL_ACTIVE for itself. A
    // spawned child already ended in the synchronous spawn world, so its
    // handles answer the final status instead.
    let s = Arc::clone(state);
    registry.register(KERNEL32, "GetExitCodeProcess", move |args, cpu, memory| {
        let status = if args.rcx == CURRENT_PROCESS {
            STILL_ACTIVE
        } else {
            let objects = s.objects.lock().expect("guest object state");
            match objects.handles.get(&args.rcx) {
                Some(GuestObject::ChildProcess(process)) => process.status(),
                Some(GuestObject::Process) => STILL_ACTIVE,
                _ => return s.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0),
            }
        };
        if memory.write_u32(args.rdx, status).is_err() {
            return s.fail(cpu.gs_base, ERROR_NOACCESS, 0);
        }
        Ok(1)
    });

    // Both forms queue the same synthetic launch after decoding their strings.
    for (name, read_string) in [
        ("CreateProcessW", wide_string as LaunchStringReader),
        ("CreateProcessA", narrow_string),
    ] {
        let s = Arc::clone(state);
        registry.register(KERNEL32, name, move |args, cpu, memory| {
            create_process(&s, args, cpu.gs_base, memory, read_string)
        });
        registry.alias(PROCESS_THREADS_API, KERNEL32, name);
        registry.set_status(KERNEL32, name, ServiceStatus::Partial);
    }

    for symbol in ["TerminateProcess", "GetExitCodeProcess"] {
        registry.alias(PROCESS_THREADS_API, KERNEL32, symbol);
        registry.set_status(KERNEL32, symbol, ServiceStatus::Partial);
    }

    let s = Arc::clone(state);
    registry.register_callback_task(
        UCRT,
        "_seh_filter_exe",
        ServiceStatus::Partial,
        move |args, _, _, _| {
            // Snapshot the disposition and release the CRT lock before a
            // guest handler runs. A handler may call signal() again.
            let action = s.crt_startup().exception_action(args.rcx as u32);
            match action {
                ExceptionAction::Search => Ok(CallbackStart::Return(EXCEPTION_CONTINUE_SEARCH)),
                ExceptionAction::Resume => Ok(CallbackStart::Return(EXCEPTION_CONTINUE_EXECUTION)),
                ExceptionAction::Call { handler, signal } => Ok(CallbackStart::Call {
                    task: Box::new(ResumeAfterSignal),
                    entry: handler,
                    args: [signal as u64, 0, 0, 0],
                }),
                ExceptionAction::Unsupported => Err(ExitReason::InvalidUnwind),
            }
        },
    );
    registry.alias(CRT_RUNTIME_API, UCRT, "_seh_filter_exe");

    // _exit ends the process without calling the functions registered with
    // atexit (Microsoft Learn, "exit, _Exit, _exit"). `exit`, which does call
    // them, is beside `_cexit` in crt_callbacks.rs.
    let s = Arc::clone(state);
    registry.register(UCRT, "_exit", move |args, _, _| {
        // The status is an int, the low half of the first argument.
        Err(ExitReason::ProcessExit(s.exit_process(args.rcx as u32)))
    });

    // terminate defaults to abort (Microsoft Learn, "terminate (CRT)").
    // This models the shared abrupt exit. Custom terminate handlers, SIGABRT
    // handlers and the Windows abort message are outside this subset.
    for symbol in ["abort", "terminate"] {
        let s = Arc::clone(state);
        registry.register(UCRT, symbol, move |_, _, _| {
            Err(ExitReason::ProcessExit(s.exit_process(ABORT_STATUS)))
        });
    }

    for symbol in ["_exit", "abort", "terminate"] {
        registry.alias(CRT_RUNTIME_API, UCRT, symbol);
        registry.set_status(UCRT, symbol, ServiceStatus::Partial);
    }
    // The legacy CRT, as the compatibility mapping in crt_callbacks.rs.
    registry.alias("msvcrt.dll", UCRT, "_exit");
    registry.alias("msvcrt.dll", UCRT, "abort");

    // Probe 220445 bounded app notification registration: no package lifecycle broker.
    // The guest registers two of these (constrained and state) and stores
    // each returned token separately (guest 0x141d10a34-0x141d10a68 writes
    // tokens to 0x1471b9060/0x1471b9068 and zeroes a slot when the HRESULT
    // is nonzero), so every registration gets its own token instead of one
    // shared constant. A null routine or tokens-out pointer is
    // ERROR_INVALID_PARAMETER (0x80070057) as the documented API returns.
    // No routine is stored and none is ever invoked here: there is no
    // suspend/resume broker in this loader, and the guest's routines are
    // suspend/resume handlers, not boot activation signals.
    for (module, symbol) in [
        (
            "api-ms-win-core-psm-appnotify-l1-1-0.dll",
            "RegisterAppStateChangeNotification",
        ),
        (
            "api-ms-win-core-psm-appnotify-l1-1-0.dll",
            "UnregisterAppStateChangeNotification",
        ),
        (
            "api-ms-win-core-psm-appnotify-l1-1-1.dll",
            "RegisterAppConstrainedChangeNotification",
        ),
        (
            "api-ms-win-core-psm-appnotify-l1-1-1.dll",
            "UnregisterAppConstrainedChangeNotification",
        ),
    ] {
        registry.register_with_status(
            module,
            symbol,
            ServiceStatus::Partial,
            move |args, _cpu, mem| {
                if symbol.starts_with("Unregister") {
                    return Ok(0);
                }
                // The routine is the first argument (rcx), the caller's
                // context the second (rdx, never written), and the
                // registration token an out-pointer in the third (r8).
                let registration_out = args.r8;
                if args.rcx == 0 || registration_out == 0 {
                    return Ok(0x8007_0057);
                }
                let token = NEXT_APP_STATE_REGISTRATION.fetch_add(8, Ordering::Relaxed);
                let _ = mem.write_u64(registration_out, token);
                Ok(0)
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{KERNEL32, parse_command_line, read_environment_block};
    use crate::cpu::CpuState;
    use crate::import_table::ImportName;
    use crate::imports::{ImportRegistry, Win64Args};
    use crate::memory::GuestMemory;
    use crate::services::register_standard_services;

    fn memory_with(block: &[u8]) -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 8192, crate::memory::MemoryPermissions::READ_WRITE)
            .expect("map the block region");
        memory.write_bytes(0x1000, block).expect("write the block");
        memory
    }

    #[test]
    fn the_environment_block_reader_parses_the_narrow_form() {
        let memory = memory_with(b"ONE=first\0TWO=second part\0\0");
        assert_eq!(
            read_environment_block(&memory, 0x1000, false).expect("parse"),
            vec![
                ("ONE".to_owned(), "first".to_owned()),
                ("TWO".to_owned(), "second part".to_owned()),
            ]
        );
        // An empty block carries no entries at all.
        let memory = memory_with(b"\0");
        assert!(
            read_environment_block(&memory, 0x1000, false)
                .expect("parse")
                .is_empty()
        );
        // A malformed entry without `=` is skipped, as the CRT's own scan
        // of the block treats it, and entries after it still parse.
        let memory = memory_with(b"NOEQUALS\0AFTER=yes\0\0");
        assert_eq!(
            read_environment_block(&memory, 0x1000, false).expect("parse"),
            vec![("AFTER".to_owned(), "yes".to_owned())]
        );
    }

    #[test]
    fn create_process_carries_an_explicit_environment_block_to_the_pending_child() {
        use crate::cpu::{CpuState, Register};
        use crate::import_table::ImportName;
        use crate::imports::Win64Args;
        use crate::memory::MemoryPermissions;
        use crate::services::{MockClock, ServicesState};
        use std::sync::Arc;

        let mut registry = crate::imports::ImportRegistry::new();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.set_spawn_image("guest.exe", b"not a real image");
        super::register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x4000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x1100, b"guest.exe\0").unwrap();
        memory.write_bytes(0x1200, b"guest.exe child\0").unwrap();
        memory.write_bytes(0x1300, b"AAA=one\0BBB=two\0\0").unwrap();
        let call = |memory: &mut GuestMemory, args: &[u64]| {
            let mut cpu = CpuState::default();
            for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
                .into_iter()
                .zip(args)
            {
                cpu.set(reg, value);
            }
            cpu.set(Register::Rsp, 0x2000);
            for (index, &value) in args.iter().enumerate().skip(4) {
                memory
                    .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                    .unwrap();
            }
            let descriptor = registry
                .resolve(
                    super::KERNEL32,
                    &ImportName::Name("CreateProcessA".to_owned()),
                )
                .unwrap();
            (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
        };
        // Explicit block: application, command line, null security
        // attributes, no inheritance flags, the block at index 6, null
        // directory, the startup information and the process information.
        assert_eq!(
            call(
                &mut memory,
                &[0x1100, 0x1200, 0, 0, 0, 0, 0x1300, 0, 0x3000, 0x3100]
            ),
            1
        );
        let pid = memory.read_u32(0x3100 + 16).unwrap();
        let children = state.pending_children.lock().expect("pending children");
        let spec = children.get(&pid).expect("the child is pending");
        assert_eq!(
            spec.environment.as_deref(),
            Some(
                [
                    ("AAA".to_owned(), "one".to_owned()),
                    ("BBB".to_owned(), "two".to_owned()),
                ]
                .as_slice()
            )
        );
        drop(children);
        // A null pointer inherits: no explicit environment on the child.
        assert_eq!(
            call(
                &mut memory,
                &[0x1100, 0x1200, 0, 0, 0, 0, 0, 0, 0x3000, 0x3200]
            ),
            1
        );
        let pid = memory.read_u32(0x3200 + 16).unwrap();
        let children = state.pending_children.lock().expect("pending children");
        assert!(
            children
                .get(&pid)
                .expect("the child is pending")
                .environment
                .is_none()
        );
    }

    #[test]
    fn the_environment_block_reader_parses_the_wide_form() {
        let mut block = Vec::new();
        for text in ["WIDE=yes", "EMPTY="] {
            for unit in text.encode_utf16() {
                block.extend_from_slice(&unit.to_le_bytes());
            }
            block.extend_from_slice(&0u16.to_le_bytes());
        }
        block.extend_from_slice(&0u16.to_le_bytes());
        let memory = memory_with(&block);
        assert_eq!(
            read_environment_block(&memory, 0x1000, true).expect("parse"),
            vec![
                ("WIDE".to_owned(), "yes".to_owned()),
                ("EMPTY".to_owned(), String::new()),
            ]
        );
    }
    use crate::services::{MockClock, ServicesState};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    fn parsed(line: &str) -> Vec<String> {
        parse_command_line(line)
    }

    #[test]
    fn flush_process_write_buffers_records_each_synthetic_barrier() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, state.clone());
        assert_eq!(state.process_barrier_epoch.load(Ordering::SeqCst), 0);

        for module in [KERNEL32, "api-ms-win-core-processthreads-l1-1-8.dll"] {
            let service = registry
                .resolve(
                    module,
                    &ImportName::Name("FlushProcessWriteBuffers".to_owned()),
                )
                .unwrap();
            let mut cpu = CpuState::default();
            let mut memory = GuestMemory::new();
            assert_eq!(
                (service.handler)(&Win64Args::new(&cpu), &mut cpu, &mut memory).unwrap(),
                0
            );
        }
        assert_eq!(state.process_barrier_epoch.load(Ordering::SeqCst), 2);
    }

    /// The examples of the documented rules (Microsoft Learn, "Parsing C++
    /// Command-Line Arguments") plus the compressor shape the implementation
    /// exists for: `gzip -cf -` must arrive as three separate arguments.
    /// Raw strings keep the backslash-heavy examples exact.
    #[test]
    fn command_line_parsing_follows_the_documented_rules() {
        assert_eq!(parsed("gzip -cf -"), vec!["gzip", "-cf", "-"]);
        assert_eq!(parsed(""), Vec::<String>::new());
        assert_eq!(parsed("   "), Vec::<String>::new());
        // The documented Microsoft examples, one by one.
        assert_eq!(parsed(r#""a b c" d e"#), vec!["a b c", "d", "e"]);
        assert_eq!(parsed(r#""ab\"c" "\\" d"#), vec!["ab\"c", "\\", "d"]);
        assert_eq!(parsed(r#"a\\\b d"e f"g h"#), vec![r#"a\\\b"#, "de fg", "h"]);
        assert_eq!(parsed(r#"a\\\"b c d"#), vec!["a\\\"b", "c", "d"]);
        assert_eq!(parsed(r#"a\\\\"b c" d e"#), vec![r#"a\\b c"#, "d", "e"]);
        // Whitespace inside quotes is literal, tabs delimit outside, and a
        // doubled quote inside quotes is one literal quote.
        assert_eq!(parsed(r#"x"y z""#), vec!["xy z"]);
        assert_eq!(parsed("a\tb"), vec!["a", "b"]);
        assert_eq!(parsed(r#""a""b""#), vec!["a\"b"]);
        // A trailing unterminated quote still ends the argument cleanly.
        assert_eq!(parsed(r#""abc"#), vec!["abc"]);
        // Empty quoted strings are real empty arguments.
        assert_eq!(parsed(r#""" x"#), vec!["", "x"]);
    }

    #[test]
    fn app_state_registration_validates_and_returns_unique_tokens() {
        use crate::cpu::Register;
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        super::register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x4000, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        // The second argument is the caller's context; it must survive.
        memory.write_u64(0x1200, 0xdead).unwrap();
        let call = |module: &str,
                    symbol: &str,
                    rcx: u64,
                    rdx: u64,
                    r8: u64,
                    memory: &mut GuestMemory|
         -> u64 {
            let mut cpu = CpuState::default();
            cpu.set(Register::Rcx, rcx);
            cpu.set(Register::Rdx, rdx);
            cpu.set(Register::R8, r8);
            cpu.set(Register::Rsp, 0x2000);
            let descriptor = registry
                .resolve(module, &ImportName::Name(symbol.to_owned()))
                .unwrap();
            (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
        };
        let state_module = "api-ms-win-core-psm-appnotify-l1-1-0.dll";
        let constrained_module = "api-ms-win-core-psm-appnotify-l1-1-1.dll";
        assert_eq!(
            call(
                state_module,
                "RegisterAppStateChangeNotification",
                0x5000,
                0x1200,
                0x1300,
                &mut memory
            ),
            0
        );
        let first = memory.read_u64(0x1300).unwrap();
        assert_ne!(first, 0);
        assert_eq!(memory.read_u64(0x1200).unwrap(), 0xdead);
        // A second registration (the constrained twin) gets its own token:
        // the guest stores both at once and unregisters them separately.
        assert_eq!(
            call(
                constrained_module,
                "RegisterAppConstrainedChangeNotification",
                0x5000,
                0x1200,
                0x1308,
                &mut memory
            ),
            0
        );
        let second = memory.read_u64(0x1308).unwrap();
        assert_ne!(second, first);
        // A null routine or a null tokens-out pointer is rejected with
        // ERROR_INVALID_PARAMETER and writes nothing.
        memory.write_u64(0x1310, 0xbeef).unwrap();
        assert_eq!(
            call(
                state_module,
                "RegisterAppStateChangeNotification",
                0,
                0x1200,
                0x1310,
                &mut memory
            ),
            0x8007_0057
        );
        assert_eq!(memory.read_u64(0x1310).unwrap(), 0xbeef);
        assert_eq!(
            call(
                state_module,
                "RegisterAppStateChangeNotification",
                0x5000,
                0x1200,
                0,
                &mut memory
            ),
            0x8007_0057
        );
        // Unregistering by token succeeds.
        assert_eq!(
            call(
                state_module,
                "UnregisterAppStateChangeNotification",
                first,
                0,
                0,
                &mut memory
            ),
            0
        );
    }
}
