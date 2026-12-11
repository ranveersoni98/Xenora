// SPDX-License-Identifier: GPL-3.0-or-later

//! Registry-level dispatch tests for the Toolhelp32 snapshot engine and the
//! `psapi.dll` surface. Every call goes through the generated import
//! trampoline into the standard service registry, so the typed ABI and the
//! handler are exercised together. Expectations follow the public
//! `tlhelp32.h` and `psapi.h` contracts; the one-process machine and the
//! synthetic counters are Xenora facts, not Windows behavior.

mod support;

use support::{BASE, Guest, SCRATCH};

const KERNEL32: &str = "kernel32.dll";
const PSAPI: &str = "psapi.dll";

const ERROR_INVALID_HANDLE: u64 = 6;
const ERROR_NO_MORE_FILES: u64 = 18;
const ERROR_BAD_LENGTH: u64 = 24;
const ERROR_INVALID_PARAMETER: u64 = 87;
const ERROR_INSUFFICIENT_BUFFER: u64 = 122;
const ERROR_PARTIAL_COPY: u64 = 299;
const ERROR_FILE_INVALID: u64 = 1006;

const TH32CS_SNAPHEAPLIST: u64 = 0x1;
const TH32CS_SNAPPROCESS: u64 = 0x2;
const TH32CS_SNAPTHREAD: u64 = 0x4;
const TH32CS_SNAPMODULE: u64 = 0x8;
const TH32CS_SNAPMODULE32: u64 = 0x10;
const TH32CS_SNAPALL: u64 = 0xF;
const TH32CS_INHERIT: u64 = 0x8000_0000;

const PROCESS_ENTRY_A_SIZE: u32 = 0x130;
const PROCESS_ENTRY_W_SIZE: u32 = 0x238;
const THREAD_ENTRY_SIZE: u32 = 28;
const MODULE_ENTRY_A_SIZE: u32 = 0x238;
const MODULE_ENTRY_W_SIZE: u32 = 0x438;
const HEAP_LIST_SIZE: u32 = 32;
const HEAP_ENTRY_SIZE: u32 = 56;

const ENTRY: u64 = SCRATCH;
const THREAD_ENTRY: u64 = SCRATCH + 0x100;
const MODULE_ENTRY: u64 = SCRATCH + 0x200;
const HEAP_LIST: u64 = SCRATCH + 0x300;
const HEAP_ENTRY: u64 = SCRATCH + 0x400;
const NEEDED: u64 = SCRATCH + 0x800;

const API_PSAPI: &str = "api-ms-win-core-psapi-l1-1-0.dll";

const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "GetLastError"),
    (KERNEL32, "CloseHandle"),
    (KERNEL32, "GetCurrentProcessId"),
    (KERNEL32, "OpenProcess"),
    (KERNEL32, "CreateThread"),
    (KERNEL32, "GetProcessHeap"),
    (KERNEL32, "HeapCreate"),
    (KERNEL32, "HeapAlloc"),
    (KERNEL32, "CreateToolhelp32Snapshot"),
    (KERNEL32, "Process32FirstW"),
    (KERNEL32, "Process32NextW"),
    (KERNEL32, "Process32First"),
    (KERNEL32, "Process32Next"),
    (KERNEL32, "Thread32First"),
    (KERNEL32, "Thread32Next"),
    (KERNEL32, "Module32FirstW"),
    (KERNEL32, "Module32NextW"),
    (KERNEL32, "Module32First"),
    (KERNEL32, "Module32Next"),
    (KERNEL32, "Heap32ListFirst"),
    (KERNEL32, "Heap32ListNext"),
    (KERNEL32, "Heap32First"),
    (KERNEL32, "Heap32Next"),
    (KERNEL32, "Toolhelp32ReadProcessMemory"),
    (KERNEL32, "K32EnumProcessModules"),
    (KERNEL32, "K32GetProcessMemoryInfo"),
    (PSAPI, "EnumProcesses"),
    (PSAPI, "EnumProcessModules"),
    (PSAPI, "EnumProcessModulesEx"),
    (PSAPI, "GetModuleInformation"),
    (PSAPI, "GetModuleBaseNameA"),
    (PSAPI, "GetModuleBaseNameW"),
    (PSAPI, "GetModuleFileNameExA"),
    (PSAPI, "GetModuleFileNameExW"),
    (PSAPI, "GetProcessImageFileNameA"),
    (PSAPI, "GetProcessImageFileNameW"),
    (PSAPI, "GetMappedFileNameA"),
    (PSAPI, "GetMappedFileNameW"),
    (PSAPI, "GetProcessMemoryInfo"),
    (PSAPI, "GetPerformanceInfo"),
    (PSAPI, "QueryWorkingSet"),
    (PSAPI, "QueryWorkingSetEx"),
    (PSAPI, "EmptyWorkingSet"),
    (PSAPI, "InitializeProcessForWsWatch"),
    (PSAPI, "GetWsChanges"),
    (PSAPI, "GetWsChangesEx"),
    (PSAPI, "EnumDeviceDrivers"),
    (PSAPI, "GetDeviceDriverBaseNameA"),
    (PSAPI, "GetDeviceDriverBaseNameW"),
    (PSAPI, "GetDeviceDriverFileNameA"),
    (PSAPI, "GetDeviceDriverFileNameW"),
    (PSAPI, "EnumPageFilesA"),
    (PSAPI, "EnumPageFilesW"),
    (KERNEL32, "K32GetWsChangesEx"),
    (API_PSAPI, "K32GetProcessImageFileNameW"),
];

fn wide_string(guest: &Guest, address: u64, capacity: usize) -> String {
    let mut units = Vec::new();
    for index in 0..capacity {
        let unit = guest.u16_at(address + index as u64 * 2);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16(&units).expect("valid UTF-16")
}

fn narrow_string(guest: &Guest, address: u64, capacity: usize) -> String {
    let mut bytes = Vec::new();
    for index in 0..capacity {
        let byte = guest.memory.read_u8(address + index as u64).unwrap();
        if byte == 0 {
            break;
        }
        bytes.push(byte);
    }
    String::from_utf8(bytes).expect("valid UTF-8")
}

/// A `SNAPALL` snapshot sees the real process, the live thread, the loaded
/// image and both public heaps, and freeing it invalidates the enumerations.
#[test]
fn snapshot_engine_serves_process_thread_module_and_heap_lists() {
    let mut guest = Guest::new(IMPORTS, &[]);
    // The registry harness runs the DBT directly, so no scheduler attached a
    // thread and the live thread table is empty. A scheduler-attached run is
    // covered by the compiled guest fixture, which asserts the real thread
    // count and ids from inside the guest.
    guest.memory.set_main_image(BASE, 0x2_0000, BASE + 0x1000);
    let pid = guest.call("GetCurrentProcessId", &[]) as u32;
    let process_heap = guest.call("GetProcessHeap", &[]);
    let private_heap = guest.call("HeapCreate", &[0, 0, 0]);
    assert_ne!(private_heap, 0);
    let block = guest.call("HeapAlloc", &[private_heap, 0, 4096]);
    assert_ne!(block, 0);

    let snapshot = guest.call("CreateToolhelp32Snapshot", &[TH32CS_SNAPALL, 0]);
    assert_ne!(snapshot, u64::MAX);

    guest.memory.write_u32(ENTRY, PROCESS_ENTRY_W_SIZE).unwrap();
    assert_eq!(guest.call("Process32FirstW", &[snapshot, ENTRY]), 1);
    assert_eq!(guest.u32_at(ENTRY + 8), pid);
    assert_eq!(
        guest.u32_at(ENTRY + 0x1C),
        0,
        "no scheduler-attached thread in this harness"
    );
    assert_eq!(guest.u32_at(ENTRY + 0x20), 0, "no parent process");
    assert_eq!(guest.u32_at(ENTRY + 0x24), 8, "normal class base priority");
    assert_eq!(wide_string(&guest, ENTRY + 0x2C, 260), "xenora-guest.exe");
    assert_eq!(guest.call("Process32NextW", &[snapshot, ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_NO_MORE_FILES);

    // The same source of truth: with no live thread, the captured thread list
    // is empty rather than fabricated.
    guest
        .memory
        .write_u32(THREAD_ENTRY, THREAD_ENTRY_SIZE)
        .unwrap();
    assert_eq!(guest.call("Thread32First", &[snapshot, THREAD_ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_NO_MORE_FILES);
    assert_eq!(guest.call("Thread32Next", &[snapshot, THREAD_ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_NO_MORE_FILES);

    guest
        .memory
        .write_u32(MODULE_ENTRY, MODULE_ENTRY_W_SIZE)
        .unwrap();
    assert_eq!(guest.call("Module32FirstW", &[snapshot, MODULE_ENTRY]), 1);
    assert_eq!(guest.u64_at(MODULE_ENTRY + 24), BASE);
    assert_eq!(guest.u32_at(MODULE_ENTRY + 32), 0x2_0000);
    assert_eq!(guest.u64_at(MODULE_ENTRY + 40), BASE);
    assert_eq!(
        wide_string(&guest, MODULE_ENTRY + 48, 256),
        "xenora-guest.exe"
    );
    assert_eq!(
        wide_string(&guest, MODULE_ENTRY + 560, 260),
        "C:\\xenora-guest.exe"
    );
    assert_eq!(guest.call("Module32NextW", &[snapshot, MODULE_ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_NO_MORE_FILES);

    // The narrow form packs the same list into the ANSI structure.
    guest
        .memory
        .write_u32(MODULE_ENTRY, MODULE_ENTRY_A_SIZE)
        .unwrap();
    assert_eq!(guest.call("Module32First", &[snapshot, MODULE_ENTRY]), 1);
    assert_eq!(guest.u64_at(MODULE_ENTRY + 24), BASE);
    assert_eq!(
        narrow_string(&guest, MODULE_ENTRY + 48, 256),
        "xenora-guest.exe"
    );
    assert_eq!(
        narrow_string(&guest, MODULE_ENTRY + 304, 260),
        "C:\\xenora-guest.exe"
    );
    assert_eq!(guest.call("Module32Next", &[snapshot, MODULE_ENTRY]), 0);

    guest.memory.write_u32(HEAP_LIST, HEAP_LIST_SIZE).unwrap();
    assert_eq!(guest.call("Heap32ListFirst", &[snapshot, HEAP_LIST]), 1);
    assert_eq!(guest.u32_at(HEAP_LIST + 8), pid);
    assert_eq!(guest.u64_at(HEAP_LIST + 16), process_heap);
    assert_eq!(guest.u32_at(HEAP_LIST + 24), 1, "HF32_DEFAULT");
    assert_eq!(guest.call("Heap32ListNext", &[snapshot, HEAP_LIST]), 1);
    assert_eq!(guest.u64_at(HEAP_LIST + 16), private_heap);
    assert_eq!(guest.u32_at(HEAP_LIST + 24), 0);
    assert_eq!(guest.call("Heap32ListNext", &[snapshot, HEAP_LIST]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_NO_MORE_FILES);

    guest.memory.write_u32(HEAP_ENTRY, HEAP_ENTRY_SIZE).unwrap();
    assert_eq!(guest.call("Heap32First", &[HEAP_ENTRY, 0, private_heap]), 1);
    assert_eq!(guest.u64_at(HEAP_ENTRY + 16), block);
    assert_eq!(guest.u64_at(HEAP_ENTRY + 24), 4096);
    assert_eq!(guest.u32_at(HEAP_ENTRY + 32), 1, "LF32_FIXED");
    assert_eq!(guest.u32_at(HEAP_ENTRY + 44), pid);
    assert_eq!(guest.u64_at(HEAP_ENTRY + 48), private_heap);
    assert_eq!(guest.call("Heap32Next", &[HEAP_ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_NO_MORE_FILES);

    // Closing the snapshot ends the enumerations through the same handle.
    assert_eq!(guest.call("CloseHandle", &[snapshot]), 1);
    assert_eq!(guest.call("Process32FirstW", &[snapshot, ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INVALID_HANDLE);
}

/// Sizes are exact, unknown flags are refused, `th32ProcessID` scopes only
/// heap and module lists, and a list that a snapshot did not request is empty.
#[test]
fn snapshot_iterators_validate_sizes_and_ends() {
    let mut guest = Guest::new(IMPORTS, &[]);
    // The module-list expectations below premise a harness with no mapped
    // image; the shared constructor declares one by default, so it is
    // cleared explicitly, the same repair the modules witness carries.
    guest.memory.clear_main_image();
    assert_eq!(guest.call("CreateToolhelp32Snapshot", &[0, 0]), u64::MAX);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INVALID_PARAMETER);
    // The process id is ignored for a process list: all processes are
    // included, which here means the calling process and its children.
    guest.memory.write_u32(ENTRY, PROCESS_ENTRY_W_SIZE).unwrap();
    let all = guest.call("CreateToolhelp32Snapshot", &[TH32CS_SNAPPROCESS, 0x9999]);
    assert_ne!(all, u64::MAX);
    assert_eq!(guest.call("Process32FirstW", &[all, ENTRY]), 1);
    assert_eq!(guest.call("Process32NextW", &[all, ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_NO_MORE_FILES);
    assert_eq!(guest.call("CloseHandle", &[all]), 1);
    // A module list is scoped by the process id, and the synthetic machine
    // cannot describe another process.
    assert_eq!(
        guest.call("CreateToolhelp32Snapshot", &[TH32CS_SNAPMODULE, 0x9999]),
        u64::MAX
    );
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INVALID_PARAMETER);
    assert_eq!(
        guest.call("CreateToolhelp32Snapshot", &[0x40, 0]),
        u64::MAX,
        "an undefined flag is refused"
    );
    // INHERIT alone requests no list.
    assert_eq!(
        guest.call("CreateToolhelp32Snapshot", &[TH32CS_INHERIT, 0]),
        u64::MAX
    );
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INVALID_PARAMETER);
    let snapshot = guest.call(
        "CreateToolhelp32Snapshot",
        &[TH32CS_SNAPPROCESS | TH32CS_INHERIT, 0],
    );
    assert_ne!(snapshot, u64::MAX);

    guest
        .memory
        .write_u32(ENTRY, PROCESS_ENTRY_W_SIZE - 1)
        .unwrap();
    assert_eq!(guest.call("Process32FirstW", &[snapshot, ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_BAD_LENGTH);
    guest
        .memory
        .write_u32(ENTRY, PROCESS_ENTRY_A_SIZE - 1)
        .unwrap();
    assert_eq!(guest.call("Process32First", &[snapshot, ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_BAD_LENGTH);

    guest.memory.write_u32(ENTRY, PROCESS_ENTRY_W_SIZE).unwrap();
    assert_eq!(guest.call("Process32FirstW", &[snapshot, ENTRY]), 1);
    assert_eq!(guest.call("Process32NextW", &[snapshot, ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_NO_MORE_FILES);
    // The narrow form walks the same frozen list.
    guest.memory.write_u32(ENTRY, PROCESS_ENTRY_A_SIZE).unwrap();
    assert_eq!(guest.call("Process32First", &[snapshot, ENTRY]), 1);
    assert_eq!(guest.call("Process32Next", &[snapshot, ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_NO_MORE_FILES);

    // A process-only snapshot captured no threads.
    guest
        .memory
        .write_u32(THREAD_ENTRY, THREAD_ENTRY_SIZE)
        .unwrap();
    assert_eq!(guest.call("Thread32First", &[snapshot, THREAD_ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_NO_MORE_FILES);

    let threads = guest.call("CreateToolhelp32Snapshot", &[TH32CS_SNAPTHREAD, 0]);
    assert_ne!(threads, u64::MAX);
    guest.memory.write_u32(THREAD_ENTRY, 32).unwrap();
    assert_eq!(guest.call("Thread32First", &[threads, THREAD_ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_BAD_LENGTH);
    assert_eq!(guest.call("CloseHandle", &[threads]), 1);

    // SNAPMODULE32 alone names the 32-bit module list; the x64 machine has
    // none, so the captured list is honestly empty.
    let modules32 = guest.call("CreateToolhelp32Snapshot", &[TH32CS_SNAPMODULE32, 0]);
    assert_ne!(modules32, u64::MAX);
    guest
        .memory
        .write_u32(MODULE_ENTRY, MODULE_ENTRY_W_SIZE)
        .unwrap();
    assert_eq!(guest.call("Module32FirstW", &[modules32, MODULE_ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_NO_MORE_FILES);
    assert_eq!(guest.call("CloseHandle", &[modules32]), 1);

    // A heap-list-only snapshot captures the heaps but no process list.
    guest.memory.write_u32(ENTRY, PROCESS_ENTRY_W_SIZE).unwrap();
    let only_heaps = guest.call("CreateToolhelp32Snapshot", &[TH32CS_SNAPHEAPLIST, 0]);
    assert_ne!(only_heaps, u64::MAX);
    assert_eq!(guest.call("Process32FirstW", &[only_heaps, ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_NO_MORE_FILES);
    assert_eq!(guest.call("Process32FirstW", &[snapshot, ENTRY]), 1);
    guest.memory.write_u32(HEAP_LIST, HEAP_LIST_SIZE).unwrap();
    assert_eq!(guest.call("Heap32ListFirst", &[only_heaps, HEAP_LIST]), 1);
    assert_eq!(
        guest.u64_at(HEAP_LIST + 16),
        guest.call("GetProcessHeap", &[])
    );
    assert_eq!(guest.call("CloseHandle", &[only_heaps]), 1);
    // SNAPMODULE alone is a valid request; this harness mapped no image, so
    // its captured module list is empty.
    let modules = guest.call("CreateToolhelp32Snapshot", &[TH32CS_SNAPMODULE, 0]);
    assert_ne!(modules, u64::MAX);
    guest
        .memory
        .write_u32(MODULE_ENTRY, MODULE_ENTRY_W_SIZE)
        .unwrap();
    assert_eq!(guest.call("Module32FirstW", &[modules, MODULE_ENTRY]), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_NO_MORE_FILES);
    assert_eq!(guest.call("CloseHandle", &[modules]), 1);
    assert_eq!(guest.call("CloseHandle", &[snapshot]), 1);
}

/// `EnumProcesses` and the module enumerations agree with the loaded image,
/// including the `K32` mirror and the documented short-buffer contract.
#[test]
fn psapi_module_queries_agree_with_the_snapshot() {
    let mut guest = Guest::new(IMPORTS, &[]);
    guest.memory.set_main_image(BASE, 0x2_0000, BASE + 0x1000);
    let pid = guest.call("GetCurrentProcessId", &[]) as u32;
    const LIST: u64 = SCRATCH + 0x100;
    const MODULES: u64 = SCRATCH + 0x180;

    assert_eq!(guest.call("EnumProcesses", &[LIST, 64, NEEDED]), 1);
    assert_eq!(guest.u32_at(NEEDED), 4);
    assert_eq!(guest.u32_at(LIST), pid);

    assert_eq!(
        guest.call("EnumProcessModules", &[u64::MAX, 0, 0, NEEDED]),
        1
    );
    assert_eq!(guest.u32_at(NEEDED), 8);
    assert_eq!(
        guest.call("EnumProcessModules", &[u64::MAX, MODULES, 8, NEEDED]),
        1
    );
    assert_eq!(guest.u32_at(NEEDED), 8);
    assert_eq!(guest.u64_at(MODULES), BASE);

    // The 32-bit filter asks for modules the x64 machine does not have.
    assert_eq!(
        guest.call("EnumProcessModulesEx", &[u64::MAX, MODULES, 8, NEEDED, 0x1]),
        1
    );
    assert_eq!(guest.u32_at(NEEDED), 0);
    assert_eq!(
        guest.call("EnumProcessModulesEx", &[u64::MAX, MODULES, 8, NEEDED, 0x2]),
        1
    );
    assert_eq!(guest.u64_at(MODULES), BASE);
    // `LIST_MODULES_ALL` merges the 32-bit and 64-bit views; every synthetic
    // image is 64-bit, so the answer matches the 64-bit filter.
    assert_eq!(
        guest.call("EnumProcessModulesEx", &[u64::MAX, MODULES, 8, NEEDED, 0x3]),
        1
    );
    assert_eq!(guest.u32_at(NEEDED), 8);
    assert_eq!(guest.u64_at(MODULES), BASE);
    // An unknown filter value is refused.
    assert_eq!(
        guest.call("EnumProcessModulesEx", &[u64::MAX, MODULES, 8, NEEDED, 0x4]),
        0
    );
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INVALID_PARAMETER);

    // A short buffer still succeeds and reports the whole list's byte count,
    // the documented way a caller learns to retry with a larger array. Four
    // bytes cannot hold one pointer, so nothing is written.
    guest.memory.write_u64(MODULES, 0xDEAD_BEEF).unwrap();
    assert_eq!(
        guest.call("EnumProcessModules", &[u64::MAX, MODULES, 4, NEEDED]),
        1
    );
    assert_eq!(guest.u32_at(NEEDED), 8);
    assert_eq!(guest.u64_at(MODULES), 0xDEAD_BEEF);

    // `EnumProcesses` reports the bytes returned, not the list's size: with
    // no room at all the documented answer is an empty successful call.
    assert_eq!(guest.call("EnumProcesses", &[0, 0, NEEDED]), 1);
    assert_eq!(guest.u32_at(NEEDED), 0);

    // The K32 mirror is the same handler behind the kernel32 export.
    assert_eq!(
        guest.call("K32EnumProcessModules", &[u64::MAX, MODULES, 8, NEEDED]),
        1
    );
    assert_eq!(guest.u64_at(MODULES), BASE);

    // A closed or foreign process handle is refused.
    assert_eq!(
        guest.call("EnumProcessModules", &[0xDEAD, MODULES, 8, NEEDED]),
        0
    );
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INVALID_HANDLE);

    assert_eq!(
        guest.call("GetModuleBaseNameW", &[u64::MAX, BASE, SCRATCH + 0x400, 64]),
        16
    );
    assert_eq!(wide_string(&guest, SCRATCH + 0x400, 64), "xenora-guest.exe");
    assert_eq!(
        guest.call(
            "GetModuleFileNameExA",
            &[u64::MAX, BASE, SCRATCH + 0x500, 64]
        ),
        19
    );
    assert_eq!(
        narrow_string(&guest, SCRATCH + 0x500, 64),
        "C:\\xenora-guest.exe"
    );
    // A null module handle names the image that created the process.
    assert_eq!(
        guest.call("GetModuleBaseNameW", &[u64::MAX, 0, SCRATCH + 0x700, 64]),
        16
    );
    assert_eq!(wide_string(&guest, SCRATCH + 0x700, 64), "xenora-guest.exe");
    assert_eq!(
        guest.call(
            "GetModuleFileNameExW",
            &[u64::MAX, BASE, SCRATCH + 0x600, 64]
        ),
        19
    );
    assert_eq!(
        wide_string(&guest, SCRATCH + 0x600, 64),
        "C:\\xenora-guest.exe"
    );

    // MODULEINFO agrees with the snapshot: base, image size and entry point.
    assert_eq!(
        guest.call(
            "GetModuleInformation",
            &[u64::MAX, BASE, SCRATCH + 0x700, 24]
        ),
        1
    );
    // An OpenProcess handle of the calling process is accepted, like every
    // other handler that takes an hProcess.
    let process = guest.call("OpenProcess", &[0x1000, 0, u64::from(pid)]);
    assert_ne!(process, 0);
    assert_eq!(
        guest.call(
            "GetModuleInformation",
            &[process, BASE, SCRATCH + 0x700, 24]
        ),
        1
    );
    assert_eq!(guest.call("CloseHandle", &[process]), 1);
    assert_eq!(guest.u64_at(SCRATCH + 0x700), BASE);
    assert_eq!(guest.u32_at(SCRATCH + 0x708), 0x2_0000);
    assert_eq!(guest.u64_at(SCRATCH + 0x710), BASE + 0x1000);
}

/// The memory counters read the synthetic address space, and the working-set
/// queries report real committed pages.
#[test]
fn psapi_memory_and_working_set_queries() {
    let mut guest = Guest::new(IMPORTS, &[]);
    guest.memory.set_main_image(BASE, 0x2_0000, BASE + 0x1000);
    const COUNTERS: u64 = SCRATCH + 0x100;
    // A private heap makes the private counters non-zero and gives the
    // working-set walk real heap pages to report.
    let heap = guest.call("HeapCreate", &[0, 0, 0]);
    assert_ne!(heap, 0);
    assert_ne!(guest.call("HeapAlloc", &[heap, 0, 256]), 0);
    // A large private block must raise the private counters: the heap is not
    // the process heap, and the accounting cannot only track VirtualAlloc.
    let big = guest.call("HeapAlloc", &[heap, 0, 0x4_0000]);
    assert_ne!(big, 0);
    guest
        .memory
        .write_bytes(big, &[0x5a; 64])
        .expect("write the private block");

    assert_eq!(
        guest.call("GetProcessMemoryInfo", &[u64::MAX, COUNTERS, 72]),
        1
    );
    assert_eq!(guest.u32_at(COUNTERS), 72);
    let working_set = guest.u64_at(COUNTERS + 16);
    assert!(working_set > 0, "the loaded image is committed memory");
    assert!(guest.u64_at(COUNTERS + 8) >= working_set);

    assert_eq!(
        guest.call("GetProcessMemoryInfo", &[u64::MAX, COUNTERS, 80]),
        1
    );
    assert_eq!(guest.u32_at(COUNTERS), 80);
    let private = guest.u64_at(COUNTERS + 72);
    assert!(private > 0, "heaps and virtual allocations are private");
    assert!(
        private >= 0x4_0000 + 256,
        "a private HeapCreate heap is private memory: {private}"
    );

    // The `_EX2` extension splits the working set into private bytes and
    // shared commit.
    assert_eq!(
        guest.call("GetProcessMemoryInfo", &[u64::MAX, COUNTERS, 96]),
        1
    );
    assert_eq!(guest.u32_at(COUNTERS), 96);
    assert_eq!(guest.u64_at(COUNTERS + 16), working_set);
    assert_eq!(guest.u64_at(COUNTERS + 72), private);
    assert_eq!(
        guest.u64_at(COUNTERS + 80),
        private,
        "PrivateWorkingSetSize"
    );
    assert_eq!(
        guest.u64_at(COUNTERS + 88),
        working_set - private,
        "SharedCommitUsage"
    );
    assert!(working_set > private, "mapped images are shared commit");

    // A cb that is not one of the three documented sizes is refused.
    assert_eq!(
        guest.call("GetProcessMemoryInfo", &[u64::MAX, COUNTERS, 71]),
        0
    );
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INSUFFICIENT_BUFFER);

    // The K32 mirror reports the same counters.
    assert_eq!(
        guest.call("K32GetProcessMemoryInfo", &[u64::MAX, COUNTERS, 96]),
        1
    );
    assert_eq!(guest.u32_at(COUNTERS), 96);
    assert_eq!(guest.u64_at(COUNTERS + 16), working_set);

    assert_eq!(guest.call("GetPerformanceInfo", &[SCRATCH + 0x300, 104]), 1);
    assert_eq!(guest.u64_at(SCRATCH + 0x300 + 80), 4096, "PageSize");
    assert_eq!(
        guest.u64_at(SCRATCH + 0x300 + 8),
        working_set / 4096,
        "CommitTotal counts every committed page"
    );
    assert!(
        guest.u64_at(SCRATCH + 0x300 + 24) >= working_set / 4096,
        "CommitPeak"
    );
    assert_eq!(guest.u32_at(SCRATCH + 0x300 + 92), 1, "ProcessCount");
    // Same source of truth as Process32: no scheduler-attached thread here.
    assert_eq!(guest.u32_at(SCRATCH + 0x300 + 96), 0, "ThreadCount");

    // The documented short-buffer contract stores the entry count first.
    assert_eq!(
        guest.call("QueryWorkingSet", &[u64::MAX, SCRATCH + 0x400, 8]),
        0
    );
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_BAD_LENGTH);
    let entries = guest.u64_at(SCRATCH + 0x400);
    assert!(
        entries >= working_set.div_ceil(4096),
        "the working set holds one record per committed page: {entries}"
    );
    let required = 8 + 8 * entries;
    assert!(required <= 0x800, "entries {entries} fit the scratch page");
    assert_eq!(
        guest.call("QueryWorkingSet", &[u64::MAX, SCRATCH + 0x400, required]),
        1
    );
    assert_eq!(guest.u64_at(SCRATCH + 0x400), entries);
    // CommitTotal is the same page count, and the shared bit tells image pages
    // from private heap pages.
    assert_eq!(
        guest.u64_at(SCRATCH + 0x300 + 8),
        entries,
        "CommitTotal is the QueryWorkingSet count"
    );
    let mut image_shared = None;
    let mut heap_shared = None;
    for index in 0..entries {
        let block = guest.u64_at(SCRATCH + 0x408 + index * 8);
        let address = block & !0xFFF;
        if address == BASE + 0x1000 {
            image_shared = Some(block & (1 << 8) != 0);
        }
        if address == big & !0xFFF {
            heap_shared = Some(block & (1 << 8) != 0);
        }
    }
    assert_eq!(image_shared, Some(true), "an image page is shared");
    assert_eq!(heap_shared, Some(false), "a private heap page is not");

    // Two committed pages, one unbacked address and one image page.
    guest.memory.write_u64(SCRATCH + 0x600, SCRATCH).unwrap();
    guest.memory.write_u64(SCRATCH + 0x608, 0).unwrap();
    guest
        .memory
        .write_u64(SCRATCH + 0x610, 0xDEAD_0000)
        .unwrap();
    guest.memory.write_u64(SCRATCH + 0x618, 0).unwrap();
    guest
        .memory
        .write_u64(SCRATCH + 0x620, BASE + 0x1000)
        .unwrap();
    guest.memory.write_u64(SCRATCH + 0x628, 0).unwrap();
    assert_eq!(
        guest.call("QueryWorkingSetEx", &[u64::MAX, SCRATCH + 0x600, 48]),
        1
    );
    let valid = guest.u64_at(SCRATCH + 0x608);
    assert_eq!(valid & 1, 1, "Valid");
    assert_eq!((valid >> 4) & 0x7FF, 4, "PAGE_READWRITE");
    assert_eq!((valid >> 15) & 1, 0, "a heap page is private");
    let invalid = guest.u64_at(SCRATCH + 0x618);
    assert_eq!(invalid & 1, 0, "not in the working set");
    assert_eq!((invalid >> 31) & 1, 1, "Bad");
    let image = guest.u64_at(SCRATCH + 0x628);
    assert_eq!(image & 1, 1, "image page is committed");
    assert_eq!((image >> 15) & 1, 1, "image page is shared");

    assert_eq!(guest.call("EmptyWorkingSet", &[u64::MAX]), 1);
    assert_eq!(guest.call("InitializeProcessForWsWatch", &[u64::MAX]), 1);
    assert_eq!(
        guest.call("GetWsChanges", &[u64::MAX, SCRATCH + 0x700, 16]),
        1
    );
    assert_eq!(guest.u64_at(SCRATCH + 0x700), 0, "empty watch record");
    // The extended watch record carries its size through the in/out cb.
    for word in [SCRATCH + 0x730, SCRATCH + 0x738] {
        guest.memory.write_u32(word, 24).unwrap();
    }
    assert_eq!(
        guest.call(
            "GetWsChangesEx",
            &[u64::MAX, SCRATCH + 0x740, SCRATCH + 0x730]
        ),
        1
    );
    assert_eq!(guest.u32_at(SCRATCH + 0x730), 24);
    assert_eq!(guest.u64_at(SCRATCH + 0x740), 0);
    assert_eq!(
        guest.call(
            "K32GetWsChangesEx",
            &[u64::MAX, SCRATCH + 0x740, SCRATCH + 0x738]
        ),
        1
    );
    assert_eq!(guest.u32_at(SCRATCH + 0x738), 24);

    // The machine has no kernel-mode drivers and no page file object.
    assert_eq!(guest.call("EnumDeviceDrivers", &[0, 0, SCRATCH + 0x710]), 1);
    assert_eq!(guest.u32_at(SCRATCH + 0x710), 0);
    assert_eq!(
        guest.call("GetDeviceDriverBaseNameA", &[0x1234, SCRATCH + 0x720, 0]),
        0
    );
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INSUFFICIENT_BUFFER);
    // The empty driver list never yields a base, so a sized buffer fails with
    // the invalid-parameter error in both widths.
    for symbol in [
        "GetDeviceDriverBaseNameA",
        "GetDeviceDriverBaseNameW",
        "GetDeviceDriverFileNameA",
        "GetDeviceDriverFileNameW",
    ] {
        assert_eq!(guest.call(symbol, &[0x1234, SCRATCH + 0x720, 64]), 0);
        assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INVALID_PARAMETER);
    }
    assert_eq!(
        guest.call("GetDeviceDriverBaseNameW", &[0x1234, SCRATCH + 0x720, 0]),
        0
    );
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INSUFFICIENT_BUFFER);
    assert_eq!(guest.call("EnumPageFilesA", &[0, 0]), 1);
    assert_eq!(guest.call("EnumPageFilesW", &[0, 0]), 1);
}

/// `GetMappedFileName` answers the device path of an image or a live view and
/// refuses every other address.
#[test]
fn psapi_name_queries_and_mapped_files() {
    let mut guest = Guest::new(IMPORTS, &[]);
    guest.memory.set_main_image(BASE, 0x2_0000, BASE + 0x1000);
    const PATH: u64 = SCRATCH + 0x100;
    // A code page of the loaded image is backed by the executable file.
    assert_eq!(
        guest.call("GetMappedFileNameW", &[u64::MAX, BASE + 0x1000, PATH, 260]),
        40
    );
    assert_eq!(
        wide_string(&guest, PATH, 260),
        "\\Device\\HarddiskVolume1\\xenora-guest.exe"
    );
    assert_eq!(
        guest.call("GetMappedFileNameA", &[u64::MAX, BASE + 0x1000, PATH, 260]),
        40
    );
    assert_eq!(
        narrow_string(&guest, PATH, 260),
        "\\Device\\HarddiskVolume1\\xenora-guest.exe"
    );
    // The process image path is the same device path.
    assert_eq!(
        guest.call("GetProcessImageFileNameW", &[u64::MAX, PATH, 260]),
        40
    );
    assert_eq!(
        wide_string(&guest, PATH, 260),
        "\\Device\\HarddiskVolume1\\xenora-guest.exe"
    );
    assert_eq!(
        guest.call("GetProcessImageFileNameA", &[u64::MAX, PATH, 260]),
        40
    );
    assert_eq!(
        narrow_string(&guest, PATH, 260),
        "\\Device\\HarddiskVolume1\\xenora-guest.exe"
    );
    // The K32 name resolves through the psapi API set, not only kernel32.
    assert_eq!(
        guest.call("K32GetProcessImageFileNameW", &[u64::MAX, PATH, 260]),
        40
    );
    // Unlike GetMappedFileName, a short process-image buffer fails instead of
    // truncating; the exact fit needs room for the terminator.
    for symbol in ["GetProcessImageFileNameA", "GetProcessImageFileNameW"] {
        assert_eq!(guest.call(symbol, &[u64::MAX, PATH, 40]), 0);
        assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INSUFFICIENT_BUFFER);
        assert_eq!(guest.call(symbol, &[u64::MAX, PATH, 8]), 0);
        assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INSUFFICIENT_BUFFER);
        assert_eq!(guest.call(symbol, &[u64::MAX, PATH, 41]), 40);
    }
    // Private memory and an unbacked address are not mapped files.
    assert_eq!(
        guest.call("GetMappedFileNameW", &[u64::MAX, SCRATCH, PATH, 260]),
        0
    );
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_FILE_INVALID);
    assert_eq!(
        guest.call("GetMappedFileNameW", &[u64::MAX, 0xDEAD_0000, PATH, 260]),
        0
    );
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_FILE_INVALID);
    // A zero buffer size cannot terminate the name.
    assert_eq!(
        guest.call("GetModuleBaseNameA", &[u64::MAX, BASE, PATH, 0]),
        0
    );
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INSUFFICIENT_BUFFER);
    // A mapped name that does not fit is truncated to nSize characters
    // including its terminator, the call answers nSize, and the last error
    // reports the short buffer.
    assert_eq!(
        guest.call("GetMappedFileNameW", &[u64::MAX, BASE + 0x1000, PATH, 8]),
        8
    );
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INSUFFICIENT_BUFFER);
    assert_eq!(wide_string(&guest, PATH, 8), "\\Device");
    // An unknown module handle is not an image.
    assert_eq!(
        guest.call("GetModuleBaseNameA", &[u64::MAX, 0x1234, PATH, 64]),
        0
    );
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INVALID_HANDLE);
}

/// `Toolhelp32ReadProcessMemory` copies the readable prefix and reports a
/// partial copy, and it refuses a foreign process id.
#[test]
fn toolhelp_memory_read_is_bounded() {
    let mut guest = Guest::new(IMPORTS, &[]);
    const SOURCE: u64 = SCRATCH + 0x100;
    const TARGET: u64 = SCRATCH + 0x200;
    const COUNT: u64 = SCRATCH + 0x800;
    guest.memory.write_bytes(SOURCE, b"toolhelp-read").unwrap();
    assert_eq!(
        guest.call(
            "Toolhelp32ReadProcessMemory",
            &[0, SOURCE, TARGET, 13, COUNT]
        ),
        1
    );
    assert_eq!(guest.u64_at(COUNT), 13);
    let mut copied = Vec::new();
    for index in 0..13u64 {
        copied.push(guest.memory.read_u8(TARGET + index).unwrap());
    }
    assert_eq!(copied, b"toolhelp-read");

    // An unbacked source copies nothing and reports the partial copy.
    assert_eq!(
        guest.call(
            "Toolhelp32ReadProcessMemory",
            &[0, 0xDEAD_0000, TARGET, 16, COUNT]
        ),
        0
    );
    assert_eq!(guest.u64_at(COUNT), 0);
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_PARTIAL_COPY);

    // A process id the machine does not have is invalid.
    assert_eq!(
        guest.call(
            "Toolhelp32ReadProcessMemory",
            &[0x9999, SOURCE, TARGET, 4, COUNT]
        ),
        0
    );
    assert_eq!(guest.error() & 0xFFFF_FFFF, ERROR_INVALID_PARAMETER);
}
