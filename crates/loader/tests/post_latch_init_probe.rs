// SPDX-License-Identifier: GPL-3.0-or-later

//! Post-latch init sequence probe at the service layer.
//!
//! The guest init path that follows the latch (the callees reached from
//! `0x1459965b0` in the measured title) makes a fixed sequence of service
//! calls before any rendering: allocate a `0x130`-byte singleton through the
//! XMem allocation path, open a shader-cache file below
//! `platform:/shaders/v2/`, probe the private Gaming Runtime threading class
//! through `QueryApiImpl`, register an engine callback
//! (`IXAudio2::RegisterForCallbacks` shape), insert a node into a guest
//! linked list under a critical section, and signal an event to wake a
//! waiter. This test drives exactly that shape in-process — no guest
//! executable, no fixture PE on disk — through `ServicesState` and
//! `ImportRegistry` dispatch, following the direct-handler pattern of
//! `xaudio2_services.rs` (and `support::Guest` for the two shapes that need
//! real dispatch: the scheduler-parked wait and the opt-in XMem hook
//! callback dispatch). Expected values come from the public contracts of
//! each service (Win32 synch/file APIs, the XAudio2 engine interface, and
//! the documented private-runtime threading class), not from the handlers.
//!
//! A step that faults (`IllegalInstruction(0xFE)` limit traps included) or
//! answers a stub refusal fails this test by name. No guest execution of the
//! measured title and no Xbox hardware claim is made.

mod support;

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use support::Guest as PeGuest;
use xenora_loader::cpu::{CpuState, ExitReason, Register};

/// Serializes tests that register services while `XENORA_CLXIV_XMEM_HOOKS`
/// is set. Service registration reads that variable, so without the lock a
/// parallel test could observe another test's temporary value.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, ServiceStatus, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::module_store::ProvisionedModuleStore;
use xenora_loader::scheduler::Outcome;
use xenora_loader::services::gaming_runtime::private_api::register_private_runtime_exports;
use xenora_loader::services::gaming_runtime::{RuntimeBackend, select_runtime_backend};
use xenora_loader::services::xaudio2::MODULE as XAUDIO2_MODULE;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const KERNEL32: &str = "kernel32.dll";
const XMEM: &str = "xmem.dll";
const GAMING_RUNTIME: &str = "xgameruntime.dll";
const XAUDIO2_DLL: &str = "xaudio2_9.dll";

const SCRATCH: u64 = 0x5_0000;
const STACK: u64 = 0x8_0000;
const STACK_TOP: u64 = STACK + 0x800;
const TEB_A: u64 = 0x7_0000;
const TEB_B: u64 = 0x7_2000;

/// `XThreadingImpl` class id and `IXThreadingImpl` interface id (the same
/// 16 bytes; public GDK thunk-table facts, Windows GUID layout).
const THREADING_CLASS: [u8; 16] = [
    0xcb, 0x7d, 0x3b, 0x07, 0xcf, 0x1f, 0x30, 0x40, 0x94, 0xbe, 0xe3, 0xc9, 0xeb, 0x62, 0x34, 0x28,
];

const S_OK: u64 = 0;
const E_INVALIDARG: u64 = 0x8007_0057;
const WAIT_OBJECT_0: u64 = 0;
const WAIT_TIMEOUT: u64 = 258;
const ERROR_INVALID_HANDLE_VALUE: u64 = u64::MAX;
const INFINITE: u64 = 0xFFFF_FFFF;

/// Singleton cell, list head/nodes and per-step scratch inside `SCRATCH`.
const SINGLETON_CELL: u64 = SCRATCH + 0x800;
const LIST_HEAD: u64 = SCRATCH + 0x810;
const NODE_1: u64 = SCRATCH + 0x820;
const NODE_2: u64 = SCRATCH + 0x840;
const SECTION: u64 = SCRATCH + 0x900;
const ENGINE_OUT: u64 = SCRATCH + 0xA00;
const CALLBACK_OBJECT: u64 = SCRATCH + 0xA40;
const CALLBACK_VTABLE: u64 = SCRATCH + 0xA80;
const PSO_NAME: u64 = SCRATCH + 0xB00;
const PSO_BUFFER: u64 = SCRATCH + 0xC00;
const PSO_READ: u64 = SCRATCH + 0xD00;
const CLASS_ID: u64 = SCRATCH + 0xE00;
const IID_ID: u64 = SCRATCH + 0xE10;
const QUERY_OUT: u64 = SCRATCH + 0xE20;

/// Direct-dispatch harness: named services called through their registered
/// handlers with Win64 register/stack arguments, as in `xaudio2_services.rs`.
struct DirectGuest {
    registry: ImportRegistry,
    state: Arc<ServicesState>,
    memory: GuestMemory,
    cpu: CpuState,
    // Keeps the private-runtime bindings owned by this registry alive for
    // the test's lifetime (the handlers clone the inner state).
    _private: xenora_loader::services::gaming_runtime::private_api::PrivateRuntimeApi,
}

impl DirectGuest {
    fn new() -> Self {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        // Private `QueryApiImpl` surface first, synthetic backend second and
        // standard services last, so the threading slots can forward to the
        // named XAsync/XTaskQueue exports (the private-API unit-test order).
        let private = register_private_runtime_exports(&mut registry, &state)
            .expect("register the private runtime exports");
        select_runtime_backend(
            &mut registry,
            Arc::clone(&state),
            &ProvisionedModuleStore::new(),
            RuntimeBackend::Synthetic,
        )
        .expect("select the synthetic runtime backend");
        register_standard_services(&mut registry, Arc::clone(&state));
        private
            .bind_interface_slots(&mut registry)
            .expect("bind the threading interface slots");

        let mut memory = GuestMemory::new();
        for (address, size) in [
            (SCRATCH, 0x4000),
            (STACK, 0x1000),
            (TEB_A, 0x1000),
            (TEB_B, 0x1000),
        ] {
            memory
                .map_region(address, size, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        let mut cpu = CpuState::new(0, STACK_TOP);
        cpu.gs_base = TEB_A;
        Self {
            registry,
            state,
            memory,
            cpu,
            _private: private,
        }
    }

    /// Call a named service; any `ExitReason` (fault, trap, block) is a
    /// test failure naming the step, never a swallowed error.
    fn call(&mut self, module: &str, symbol: &str, args: &[u64]) -> u64 {
        match self.try_call(module, symbol, args) {
            Ok(value) => value,
            Err(reason) => panic!("{module}!{symbol} stopped the guest: {reason:?}"),
        }
    }

    fn try_call(&mut self, module: &str, symbol: &str, args: &[u64]) -> Result<u64, ExitReason> {
        for slot in 0..4u64 {
            self.memory.write_u64(STACK_TOP + 40 + slot * 8, 0).unwrap();
        }
        for (index, value) in args.iter().enumerate().skip(4) {
            self.memory
                .write_u64(STACK_TOP + 40 + (index as u64 - 4) * 8, *value)
                .unwrap();
        }
        let win64 = Win64Args {
            rcx: args.first().copied().unwrap_or(0),
            rdx: args.get(1).copied().unwrap_or(0),
            r8: args.get(2).copied().unwrap_or(0),
            r9: args.get(3).copied().unwrap_or(0),
            rsp: STACK_TOP,
        };
        let descriptor = self
            .registry
            .resolve(module, &ImportName::Name(symbol.to_owned()))
            .unwrap_or_else(|| panic!("the service {module}!{symbol} is not registered"));
        assert_ne!(
            descriptor.status,
            ServiceStatus::Stub,
            "{module}!{symbol} is still a stub"
        );
        (descriptor.handler)(&win64, &mut self.cpu, &mut self.memory)
    }

    fn on(&mut self, teb: u64) {
        self.cpu.gs_base = teb;
    }

    fn write_narrow(&mut self, address: u64, text: &str) {
        self.memory.write_bytes(address, text.as_bytes()).unwrap();
        self.memory
            .write_u8(address + text.len() as u64, 0)
            .unwrap();
    }
}

/// Steps 1-5 plus the event signal, in the measured order, at the service
/// layer. Step 6's parked form lives in
/// [`set_event_wakes_a_scheduler_parked_waiter`]: parking an infinite wait
/// needs the scheduler hooks a bare handler call does not attach, so here
/// the wake is proven with the documented zero-timeout poll shape.
#[test]
fn post_latch_init_sequence_succeeds_at_service_layer() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut guest = DirectGuest::new();

    // Step 1: allocate the 0x130-byte singleton through XMemAlloc (the entry
    // the `__XMemAllocationHooks__` dispatch wraps; that dispatch's fallback
    // allocator is exercised against guest dispatch in
    // `xmem_hook_dispatch_allocates_the_singleton_shape`).
    assert_eq!(guest.memory.read_u64(SINGLETON_CELL).unwrap(), 0);
    let singleton = guest.call(XMEM, "XMemAlloc", &[0x130, 0, 0, 0]);
    assert_ne!(singleton, 0, "XMemAlloc(0x130) must hand back a block");
    assert_eq!(singleton % 16, 0, "XMem blocks are 16-byte aligned");
    // The whole 0x130 bytes must be usable guest memory.
    guest.memory.write_u64(singleton, 0x5EED_0130).unwrap();
    guest
        .memory
        .write_u64(singleton + 0x128, 0x5EED_0130)
        .unwrap();
    assert_eq!(guest.memory.read_u64(singleton).unwrap(), 0x5EED_0130);
    assert_eq!(
        guest.memory.read_u64(singleton + 0x128).unwrap(),
        0x5EED_0130
    );
    guest.memory.write_u64(SINGLETON_CELL, singleton).unwrap();
    // Singleton reuse: a second lookup sees the stored pointer, not a
    // second allocation.
    assert_eq!(guest.memory.read_u64(SINGLETON_CELL).unwrap(), singleton);

    // Step 2: open `platform:/shaders/v2/x.pso` against a provisioned asset
    // stream and read it back through CreateFileA/ReadFile.
    let payload: &[u8] = b"XENORA-SYNTHETIC-PSO\0\x01\x02\x03";
    let host_path: PathBuf = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("post-latch-x-{}.pso", std::process::id()));
    std::fs::File::create(&host_path)
        .unwrap()
        .write_all(payload)
        .unwrap();
    let provisioned = guest.state.provision_asset_stream(
        "Shaders\\V2\\x.pso",
        std::fs::File::open(&host_path).unwrap(),
    );
    let _ = std::fs::remove_file(&host_path);
    provisioned.expect("provision the shader stream");

    guest.write_narrow(PSO_NAME, "platform:/shaders/v2/x.pso");
    // GENERIC_READ, FILE_SHARE_READ|WRITE, OPEN_EXISTING.
    let handle = guest.call(
        KERNEL32,
        "CreateFileA",
        &[PSO_NAME, 0x8000_0000, 3, 0, 3, 0, 0],
    );
    assert_ne!(handle, ERROR_INVALID_HANDLE_VALUE, "CreateFileA must open");
    let read = guest.call(
        KERNEL32,
        "ReadFile",
        &[handle, PSO_BUFFER, payload.len() as u64, PSO_READ, 0],
    );
    assert_eq!(read, 1, "ReadFile success is TRUE");
    assert_eq!(
        guest.memory.read_u32(PSO_READ).unwrap() as usize,
        payload.len()
    );
    let mut read_back = vec![0u8; payload.len()];
    guest.memory.read_bytes(PSO_BUFFER, &mut read_back).unwrap();
    assert_eq!(read_back.as_slice(), payload);
    assert_eq!(guest.call(KERNEL32, "CloseHandle", &[handle]), 1);

    // Step 3: probe the private Gaming Runtime threading class.
    assert_eq!(
        guest.call(GAMING_RUNTIME, "InitializeApiImplEx2", &[10002, 7901, 2, 0],),
        S_OK
    );
    guest
        .memory
        .write_bytes(CLASS_ID, &THREADING_CLASS)
        .unwrap();
    guest.memory.write_bytes(IID_ID, &THREADING_CLASS).unwrap();
    guest.memory.write_u64(QUERY_OUT, u64::MAX).unwrap();
    assert_eq!(
        guest.call(
            GAMING_RUNTIME,
            "QueryApiImpl",
            &[CLASS_ID, IID_ID, QUERY_OUT, 0]
        ),
        S_OK,
        "the threading class probe must be served"
    );
    let threading = guest.memory.read_u64(QUERY_OUT).unwrap();
    assert_ne!(threading, 0);
    assert_ne!(threading, u64::MAX);
    let vtable = guest.memory.read_u64(threading).unwrap();
    assert_ne!(vtable, 0);
    // 31 slots: IUnknown (3) plus the 28 IXThreadingImpl methods.
    for slot in 0..31u64 {
        assert_ne!(
            guest.memory.read_u64(vtable + slot * 8).unwrap(),
            0,
            "threading vtable slot {slot}"
        );
    }
    assert_eq!(guest.memory.read_u32(threading + 8).unwrap(), 1);

    // Step 4: register an engine callback on a live XAudio2 engine.
    guest.memory.write_u64(ENGINE_OUT, 0).unwrap();
    assert_eq!(
        guest.call(XAUDIO2_DLL, "XAudio2Create", &[ENGINE_OUT, 0, 1, 0]),
        S_OK
    );
    let engine = guest.memory.read_u64(ENGINE_OUT).unwrap();
    assert_ne!(engine, 0);
    // A well-formed callback object: vtable pointer plus filled slots.
    guest
        .memory
        .write_u64(CALLBACK_OBJECT, CALLBACK_VTABLE)
        .unwrap();
    for slot in 0..8u64 {
        guest
            .memory
            .write_u64(CALLBACK_VTABLE + slot * 8, SCRATCH + 0x380)
            .unwrap();
    }
    // The documented refusal shape first: a null callback is E_INVALIDARG.
    assert_eq!(
        guest.call(
            XAUDIO2_MODULE,
            "IXAudio2.RegisterForCallbacks",
            &[engine, 0]
        ),
        E_INVALIDARG
    );
    assert_eq!(
        guest.call(
            XAUDIO2_MODULE,
            "IXAudio2.RegisterForCallbacks",
            &[engine, CALLBACK_OBJECT],
        ),
        S_OK,
        "registration on a live engine must be accepted"
    );

    // Step 5: insert into a guest linked list under a critical section.
    // Layout follows winnt.h RTL_CRITICAL_SECTION: LockCount at +8 (-1 when
    // free), RecursionCount at +12, OwningThread at +16.
    assert_eq!(
        guest.call(KERNEL32, "InitializeCriticalSection", &[SECTION]),
        0
    );
    assert_eq!(guest.memory.read_u32(SECTION + 8).unwrap(), u32::MAX);
    let thread_id = guest.call(KERNEL32, "GetCurrentThreadId", &[]);
    assert_ne!(thread_id, 0);
    assert_eq!(guest.call(KERNEL32, "EnterCriticalSection", &[SECTION]), 0);
    assert_eq!(guest.memory.read_u32(SECTION + 12).unwrap(), 1);
    assert_eq!(guest.memory.read_u64(SECTION + 16).unwrap(), thread_id);
    // While this thread holds the section, another thread cannot enter.
    guest.on(TEB_B);
    assert_eq!(
        guest.call(KERNEL32, "TryEnterCriticalSection", &[SECTION]),
        0
    );
    guest.on(TEB_A);
    // Node layout: next pointer at +0, tag at +8. Insert NODE_1, then NODE_2
    // at the head, exactly as guest code under the section would.
    guest.memory.write_u64(LIST_HEAD, 0).unwrap();
    for (node, tag) in [(NODE_1, 0x1111u64), (NODE_2, 0x2222u64)] {
        let head = guest.memory.read_u64(LIST_HEAD).unwrap();
        guest.memory.write_u64(node, head).unwrap();
        guest.memory.write_u64(node + 8, tag).unwrap();
        guest.memory.write_u64(LIST_HEAD, node).unwrap();
    }
    assert_eq!(guest.call(KERNEL32, "LeaveCriticalSection", &[SECTION]), 0);
    assert_eq!(guest.memory.read_u32(SECTION + 8).unwrap(), u32::MAX);
    assert_eq!(guest.memory.read_u64(LIST_HEAD).unwrap(), NODE_2);
    assert_eq!(guest.memory.read_u64(NODE_2).unwrap(), NODE_1);
    assert_eq!(guest.memory.read_u64(NODE_1).unwrap(), 0);
    assert_eq!(guest.memory.read_u64(NODE_2 + 8).unwrap(), 0x2222);
    assert_eq!(guest.memory.read_u64(NODE_1 + 8).unwrap(), 0x1111);

    // Step 6 (poll shape): an unsignaled manual-reset event times out at
    // zero timeout, SetEvent signals it (TRUE), and the same wait then
    // reports WAIT_OBJECT_0 — repeatedly, because the reset is manual.
    let event = guest.call(KERNEL32, "CreateEventW", &[0, 1, 0, 0]);
    assert_ne!(event, 0);
    assert_ne!(event, ERROR_INVALID_HANDLE_VALUE);
    assert_eq!(
        guest.call(KERNEL32, "WaitForSingleObject", &[event, 0]),
        WAIT_TIMEOUT
    );
    assert_eq!(guest.call(KERNEL32, "SetEvent", &[event]), 1);
    assert_eq!(
        guest.call(KERNEL32, "WaitForSingleObject", &[event, 0]),
        WAIT_OBJECT_0
    );
    assert_eq!(
        guest.call(KERNEL32, "WaitForSingleObject", &[event, 0]),
        WAIT_OBJECT_0,
        "manual-reset events stay signaled"
    );
    assert_eq!(guest.call(KERNEL32, "CloseHandle", &[event]), 1);

    // Tidy at the service layer: freeing the singleton is the documented
    // void success, and a repeat free is a tolerated no-op, not a trap.
    assert_eq!(guest.call(XMEM, "XMemFree", &[singleton, 0]), 0);
    assert_eq!(guest.call(XMEM, "XMemFree", &[singleton, 0]), 0);
}

/// Step 6 in its parked form: a thread blocked in `WaitForSingleObject`
/// under the scheduler (`Outcome::Deadlock` with the waiter listed) is
/// released by `SetEvent`, and the retried wait completes with
/// `WAIT_OBJECT_0` (RAX 0) at the HLT after the import stub.
#[test]
fn set_event_wakes_a_scheduler_parked_waiter() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut guest = PeGuest::new(
        &[
            (KERNEL32, "CreateEventW"),
            (KERNEL32, "SetEvent"),
            (KERNEL32, "WaitForSingleObject"),
            (KERNEL32, "CloseHandle"),
        ],
        &[],
    );
    let event = guest.call("CreateEventW", &[0, 1, 0, 0]);
    assert_ne!(event, 0);

    let parked = guest.scheduled("WaitForSingleObject", &[event, INFINITE], 64, 100_000);
    assert!(
        matches!(parked.outcome, Outcome::Deadlock { .. }),
        "the infinite wait must park, got {:?}",
        parked.outcome
    );

    assert_eq!(guest.call("SetEvent", &[event]), 1);

    let woken = guest.scheduled("WaitForSingleObject", &[event, INFINITE], 64, 100_000);
    assert_eq!(
        woken.outcome,
        Outcome::Halted,
        "the parked wait must complete after SetEvent"
    );
    assert_eq!(woken.main.get(Register::Rax), WAIT_OBJECT_0);
    assert_eq!(guest.call("CloseHandle", &[event]), 1);
}

/// Step 1 through real dispatch: with the opt-in
/// `XENORA_CLXIV_XMEM_HOOKS=1` gate set before registration, `XMemAlloc`
/// runs through the `__XMemAllocationHooks__` callback dispatch. The
/// synthetic support image exports no hook table, so the dispatch falls
/// back to Xenora's default allocator — the documented answer for a
/// missing/malformed table — and the `0x130` block is guest-writable and
/// freeable through the same dispatch. (A guest-supplied hook routine is
/// not exercised here; see the module docs.)
#[test]
fn xmem_hook_dispatch_allocates_the_singleton_shape() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    // Registration reads this gate, so hold ENV_LOCK and restore the
    // previous value even if an assertion below fails.
    struct HooksGuard(Option<std::ffi::OsString>);
    impl Drop for HooksGuard {
        fn drop(&mut self) {
            // SAFETY: ENV_LOCK is held for this guard's lifetime.
            unsafe {
                match self.0.take() {
                    Some(value) => std::env::set_var("XENORA_CLXIV_XMEM_HOOKS", value),
                    None => std::env::remove_var("XENORA_CLXIV_XMEM_HOOKS"),
                }
            }
        }
    }
    let _hooks = HooksGuard(std::env::var_os("XENORA_CLXIV_XMEM_HOOKS"));
    unsafe { std::env::set_var("XENORA_CLXIV_XMEM_HOOKS", "1") };
    let mut guest = PeGuest::new(&[(XMEM, "XMemAlloc"), (XMEM, "XMemFree")], &[]);
    let singleton = guest.call("XMemAlloc", &[0x130, 0]);
    assert_ne!(singleton, 0, "hook-dispatch fallback must allocate");
    assert_eq!(singleton % 16, 0);
    guest.memory.write_u64(singleton, 0x5EED_0130).unwrap();
    guest
        .memory
        .write_u64(singleton + 0x128, 0x5EED_0130)
        .unwrap();
    assert_eq!(guest.u64_at(singleton), 0x5EED_0130);
    assert_eq!(guest.u64_at(singleton + 0x128), 0x5EED_0130);
    assert_eq!(guest.call("XMemFree", &[singleton, 0]), 0);
}
