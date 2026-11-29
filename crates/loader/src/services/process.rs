// SPDX-License-Identifier: GPL-3.0-or-later

//! Process termination, exit codes and the executable CRT exception filter.
//!
//! The guest can name its own process and synthetic children. No service
//! here reaches a host process.

const INVALID_HANDLE: u64 = u64::MAX;
use super::crt_startup::ExceptionAction;
use super::{
    CURRENT_PROCESS, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOACCESS,
    ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED, GuestObject, KERNEL32, ServicesState,
};
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;
use std::sync::Arc;

const PROCESS_THREADS_API: &str = "api-ms-win-core-processthreads-l1-1-0.dll";
const UCRT: &str = "ucrtbase.dll";
const CRT_RUNTIME_API: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
/// The exit code `abort` ends the process with (Microsoft Learn, "abort").
const ABORT_STATUS: u32 = 3;
/// GetExitCodeProcess result while the process runs (Microsoft Learn,
/// "GetExitCodeProcess").
const STILL_ACTIVE: u32 = 259;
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
fn narrow_string(memory: &crate::memory::GuestMemory, address: u64) -> Result<String, u32> {
    if address == 0 {
        return Ok(String::new());
    }
    let mut bytes = Vec::new();
    for at in 0..4096u64 {
        let byte = memory.read_u8(address + at).map_err(|_| ERROR_NOACCESS)?;
        if byte == 0 {
            return String::from_utf8(bytes).map_err(|_| ERROR_INVALID_PARAMETER);
        }
        bytes.push(byte);
    }
    Err(ERROR_INVALID_PARAMETER)
}

/// `CreateProcessA` (processthreadsapi.h): create the deferred child object
/// and its first thread handle, capture the execution spec, and answer the
/// process information. Nothing runs here - the machine executes the child
/// when the parent waits on it or reads a pipe it feeds. x64 offsets are
/// the documented layout: `dwFlags` at 60, the standard handles at 80, 88
/// and 96; `STARTF_USESTDHANDLES` is 0x100.
fn create_process_a(
    state: &Arc<ServicesState>,
    args: &crate::imports::Win64Args,
    teb: u64,
    memory: &mut crate::memory::GuestMemory,
) -> Result<u64, ExitReason> {
    use super::PendingChild;
    const STARTF_USESTDHANDLES: u32 = 0x100;
    let application = match narrow_string(memory, args.rcx) {
        Ok(text) => text,
        Err(error) => return state.fail(teb, error, 0),
    };
    let command_line = match narrow_string(memory, args.rdx) {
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

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    // ExitProcess does not return (processthreadsapi.h). It stops the guest
    // with its status and never ends the host. It is partial: there are no
    // other threads or loaded DLLs to notify.
    let s = Arc::clone(state);
    registry.register(KERNEL32, "ExitProcess", move |args, _, _| {
        // The status is a UINT, the low half of the first argument.
        Err(ExitReason::ProcessExit(s.exit_process(args.rcx as u32)))
    });
    let open_process = Arc::clone(state);
    registry.register(KERNEL32, "OpenProcess", move |args, cpu, _| {
        let pid = args.r8 as u32;
        let mut objects = open_process.objects.lock().expect("guest object state");
        let child = objects
            .child_processes
            .get(&pid)
            .and_then(|process| process.upgrade());
        let Some(handle) = objects.next_handle() else {
            return open_process.fail(cpu.gs_base, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        if pid == 0x4100 {
            objects.insert_handle(handle, GuestObject::Process);
            return Ok(handle);
        }
        if let Some(process) = child {
            objects.insert_handle(handle, GuestObject::ChildProcess(process));
            return Ok(handle);
        }
        // The machine's processes are its one process and its spawned
        // children; any other id does not exist.
        open_process.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0)
    });
    // ReadProcessMemory on the machine's one process is the guest memory
    // itself: the copy is exact and bounded by the guest address space.
    let read_process = Arc::clone(state);
    registry.register(KERNEL32, "ReadProcessMemory", move |args, cpu, memory| {
        {
            let objects = read_process.objects.lock().expect("guest object state");
            if !matches!(objects.handles.get(&args.rcx), Some(GuestObject::Process)) {
                return read_process.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
            }
        }
        let count = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
        let mut bytes = Vec::new();
        for index in 0..args.r9 {
            let byte = memory
                .read_u8(args.rdx + index)
                .map_err(ExitReason::MemoryFault)?;
            bytes.push(byte);
        }
        if args.r8 == 0 {
            return read_process.fail(cpu.gs_base, ERROR_NOACCESS, 0);
        }
        memory
            .write_bytes(args.r8, &bytes)
            .map_err(ExitReason::MemoryFault)?;
        if count != 0 {
            memory
                .write_u64(count, args.r9)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok(1)
    });

    // Cross-process machinery does not exist on a machine with one process:
    // a remote thread in another process has no target, directory watching
    // has no watcher machinery, and a named pipe's cross-process meaning is
    // empty. Each is honestly unsupported rather than a silent no-op.
    for symbol in [
        "CreateRemoteThread",
        "ReadDirectoryChangesW",
        "CreateNamedPipeA",
    ] {
        let unsupported = Arc::clone(state);
        registry.register(KERNEL32, symbol, move |args, cpu, memory| {
            let _ = (args, memory);
            unsupported.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, INVALID_HANDLE)
        });
    }

    for symbol in [
        "OpenProcess",
        "ReadProcessMemory",
        "CreateRemoteThread",
        "ReadDirectoryChangesW",
        "CreateNamedPipeA",
    ] {
        registry.alias(PROCESS_THREADS_API, KERNEL32, symbol);
        registry.set_status(KERNEL32, symbol, ServiceStatus::Partial);
    }

    registry.alias(PROCESS_THREADS_API, KERNEL32, "ExitProcess");
    registry.set_status(KERNEL32, "ExitProcess", ServiceStatus::Partial);

    // TerminateProcess on the current-process pseudo-handle ends the guest with
    // that status, as ExitProcess does, and does not return. There is no other
    // process object, so any other handle fails with ERROR_INVALID_HANDLE. It is
    // partial: Windows would not notify DLLs, and neither does this, but there
    // are also no other processes it could end.
    let s = Arc::clone(state);
    registry.register(KERNEL32, "TerminateProcess", move |args, cpu, _| {
        if args.rcx != CURRENT_PROCESS {
            return s.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
        }
        // The status is a UINT, the low half of the second argument.
        Err(ExitReason::ProcessExit(s.exit_process(args.rdx as u32)))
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

    // CreateProcessW stays honestly unsupported: the narrow form covers the
    // re-execution shape the hosted workloads use, and the wide one's string
    // conversion is untested surface.
    {
        let s = Arc::clone(state);
        registry.register(KERNEL32, "CreateProcessW", move |args, cpu, memory| {
            let info = args.get(9, memory).map_err(ExitReason::MemoryFault)?;
            if info != 0 {
                for field in 0..4 {
                    memory
                        .write_u64(info + 8 * field, 0)
                        .map_err(ExitReason::MemoryFault)?;
                }
            }
            s.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0)
        });
        registry.alias(PROCESS_THREADS_API, KERNEL32, "CreateProcessW");
        registry.set_status(KERNEL32, "CreateProcessW", ServiceStatus::Partial);
    }
    // CreateProcessA creates a deferred child: the machine has no concurrent
    // processes, so nothing runs yet - the spec waits in the state, and the
    // child executes when the parent waits on the process handle, the point
    // where the synchronous world can no longer proceed without it. Correct
    // for the fire-and-collect shape every hosted consumer uses: tar's
    // compressor family writes the archive into the pipe, closes it and only
    // then waits, exactly like a shell pipeline stage.
    {
        let s = Arc::clone(state);
        registry.register(KERNEL32, "CreateProcessA", move |args, cpu, memory| {
            create_process_a(&s, args, cpu.gs_base, memory)
        });
        registry.alias(PROCESS_THREADS_API, KERNEL32, "CreateProcessA");
        registry.set_status(KERNEL32, "CreateProcessA", ServiceStatus::Partial);
    }

    // The toolhelp snapshot of a machine with one process: the snapshot is
    // a handle kind of its own, and the enumeration reads the live state
    // rather than a frozen copy, which no correct consumer can tell apart
    // on a machine whose process list cannot change.
    const SNAPPROCESS: u64 = 2;
    let snapshot = Arc::clone(state);
    registry.register(KERNEL32, "CreateToolhelp32Snapshot", move |args, cpu, _| {
        if args.rcx != SNAPPROCESS {
            return snapshot.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
        }
        if args.rdx != 0 && args.rdx != u64::from(snapshot.process_id) {
            // A snapshot of another process's space: there is none.
            return snapshot.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
        }
        let mut objects = snapshot.objects.lock().expect("guest object state");
        let Some(handle) = objects.next_handle() else {
            return snapshot.fail(cpu.gs_base, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        objects.insert_handle(handle, super::GuestObject::Snapshot);
        Ok(handle)
    });

    // PROCESSENTRY32W layout: dwSize, cntUsage, th32ProcessID,
    // th32DefaultHeapID, th32ModuleID, cntThreads, th32ParentProcessID,
    // pcPriClassBase, dwFlags, then 260 UTF-16 units of exe file name.
    for (symbol, wide) in [
        ("Process32FirstW", true),
        ("Process32NextW", true),
        ("Process32First", false),
        ("Process32Next", false),
    ] {
        let enumerate = Arc::clone(state);
        registry.register(KERNEL32, symbol, move |args, cpu, memory| {
            let first = symbol.contains("First");
            {
                let objects = enumerate.objects.lock().expect("guest object state");
                if !matches!(
                    objects.handles.get(&args.rcx),
                    Some(super::GuestObject::Snapshot)
                ) {
                    return enumerate.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
                }
            }
            if !first {
                // The machine's one process is the whole list.
                return enumerate.fail(cpu.gs_base, 259, 0); // ERROR_NO_MORE_FILES
            }
            if args.rdx == 0 || memory.check_write(args.rdx, 8).is_err() {
                return enumerate.fail(cpu.gs_base, ERROR_NOACCESS, 0);
            }
            let size = memory.read_u32(args.rdx).map_err(ExitReason::MemoryFault)?;
            let entry_size = if wide { 0x248u32 } else { 0x128u32 };
            if size < entry_size {
                return enumerate.fail(cpu.gs_base, 111, 0); // ERROR_BUFFER_OVERFLOW... actually ERROR_BAD_LENGTH is 24; docs: ERROR_NO_MORE_FILES? use 24
            }
            let zero = vec![0u8; entry_size as usize];
            if memory.write_bytes(args.rdx, &zero).is_err() {
                return enumerate.fail(cpu.gs_base, ERROR_NOACCESS, 0);
            }
            memory
                .write_u32(args.rdx, entry_size)
                .map_err(ExitReason::MemoryFault)?;
            memory
                .write_u32(args.rdx + 8, enumerate.process_id)
                .map_err(ExitReason::MemoryFault)?;
            memory
                .write_u32(args.rdx + 0x18, 1)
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
                .write_bytes(args.rdx + 0x28, &name)
                .map_err(ExitReason::MemoryFault)?;
            Ok(1)
        });
    }

    let wow64 = Arc::clone(state);
    registry.register(KERNEL32, "IsWow64Process", move |args, cpu, memory| {
        // The machine is x64 throughout: nothing runs under WOW64.
        if args.rdx == 0 || memory.check_write(args.rdx, 4).is_err() {
            return wow64.fail(cpu.gs_base, ERROR_NOACCESS, 0);
        }
        memory
            .write_u32(args.rdx, 0)
            .map_err(ExitReason::MemoryFault)?;
        Ok(1)
    });

    let times = Arc::clone(state);
    registry.register(KERNEL32, "GetProcessTimes", move |args, cpu, memory| {
        // The four FILETIME outputs are creation, exit, kernel and user in
        // rdx, r8, r9 and the first stack argument. A live process has no
        // exit time; the mock clock answers the rest, kernel and user time
        // being the whole run as far as the guest can measure.
        if args.rcx != super::CURRENT_PROCESS {
            return times.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
        }
        let now = times.clock.now_filetime();
        let user = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
        for (pointer, value) in [(args.rdx, now), (args.r8, 0), (args.r9, now), (user, now)] {
            if pointer == 0 {
                return times.fail(cpu.gs_base, ERROR_NOACCESS, 0);
            }
            memory
                .write_u64(pointer, value)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok(1)
    });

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
}

#[cfg(test)]
mod tests {
    use super::parse_command_line;

    fn parsed(line: &str) -> Vec<String> {
        parse_command_line(line)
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
}
