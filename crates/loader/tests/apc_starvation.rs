// SPDX-License-Identifier: GPL-3.0-or-later

//! Reproduction of the APC starvation hole for a continuously running body.
//!
//! The scenario has all three ingredients the delivery design names:
//!
//! 1. a guest body that never blocks (an entry point and a worker body that
//!    spin forever without a wait),
//! 2. a user APC queued with `QueueUserAPC`, and
//! 3. an in-flight DLL thread notification: the APC is queued from the
//!    worker's own `DLL_THREAD_ATTACH` TLS callback, so the notification is
//!    provably running at the moment the APC enters the queue.
//!
//! `threads::safe_point` documents that a body polling at every translated
//! block boundary delivers the APC, and that a notification defers it until
//! the notification finishes. The scheduler never polls a safe point for a
//! body that keeps running, so after the notification returns the APC is
//! never delivered. The test asserts eventual delivery within a bounded
//! instruction budget; today it fails with the witnesses as evidence.
//!
//! The scenario runs under a wall-clock supervisor as well as the scheduler's
//! instruction budget, so a regression that hangs fails the test instead of
//! hanging the suite.
//!
//! Run with:
//! `cargo test -p xenora-loader --test apc_starvation -- --ignored --nocapture`

use std::sync::mpsc;
use std::time::Duration;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::memory::GuestMemory;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};

const IMAGE_BASE: u64 = 0x1_4000_0000;
const STACK_TOP: u64 = 0x5_0000_0000;
const TLS_BASE: u64 = 0x3_0000_0000;

/// Guest instructions the whole scheduled run may execute. The run is
/// deterministic and bounded by this budget, not by host time.
const INSTRUCTION_BOUND: usize = 200_000;
const QUANTUM: usize = 1024;
/// Wall-clock supervisor around the bounded run.
const SUPERVISOR: Duration = Duration::from_secs(120);

// Section RVAs.
const TEXT_RVA: u32 = 0x1000;
const RDATA_RVA: u32 = 0x2000;

// Code offsets inside .text.
const ENTRY_RVA: u32 = TEXT_RVA;
const TLS_CALLBACK_RVA: u32 = TEXT_RVA + 0x80;
const WORKER_BODY_RVA: u32 = TEXT_RVA + 0x100;
const APC_ROUTINE_RVA: u32 = TEXT_RVA + 0x140;

// .rdata layout: import descriptors, INT/IAT pairs, names, TLS, witnesses.
const IMPORT_DESC_RVA: u32 = RDATA_RVA;
const INT0_RVA: u32 = RDATA_RVA + 0x40;
const IAT0_RVA: u32 = RDATA_RVA + 0x50;
const INT1_RVA: u32 = RDATA_RVA + 0x60;
const IAT1_RVA: u32 = RDATA_RVA + 0x70;
const DLL_NAME_RVA: u32 = RDATA_RVA + 0x80;
const HINT_NAME0_RVA: u32 = RDATA_RVA + 0x90;
const HINT_NAME1_RVA: u32 = RDATA_RVA + 0xC0;
const TLS_DIR_RVA: u32 = RDATA_RVA + 0x100;
const TLS_CALLBACKS_RVA: u32 = RDATA_RVA + 0x140;
const TLS_RAW_START_RVA: u32 = RDATA_RVA + 0x160;
const TLS_RAW_END_RVA: u32 = RDATA_RVA + 0x170;
const TLS_INDEX_RVA: u32 = RDATA_RVA + 0x178;
const W_MAIN_ENTER_RVA: u32 = RDATA_RVA + 0x180;
const W_TLS_ATTACH_RVA: u32 = RDATA_RVA + 0x188;
const W_QUEUED_RVA: u32 = RDATA_RVA + 0x190;
const W_APC_RVA: u32 = RDATA_RVA + 0x198;
const W_WORKER_ENTER_RVA: u32 = RDATA_RVA + 0x1A0;

/// A tiny x86-64 emitter for the original guest routines. Absolute operands
/// and RIP-relative call targets are fixups applied once the image base is
/// known.
struct Code {
    rva: u32,
    bytes: Vec<u8>,
    abs64: Vec<(usize, u64)>,
    rel32: Vec<(usize, u32)>,
    rel8: Vec<(usize, usize)>,
}

impl Code {
    fn new(rva: u32) -> Self {
        Self {
            rva,
            bytes: Vec::new(),
            abs64: Vec::new(),
            rel32: Vec::new(),
            rel8: Vec::new(),
        }
    }

    fn raw(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    fn mov_reg_imm64(&mut self, prefix: [u8; 2], value: u64) {
        self.raw(&prefix);
        let at = self.bytes.len();
        self.bytes.extend_from_slice(&[0; 8]);
        self.abs64.push((at, value));
    }

    fn mov_rax(&mut self, value: u64) {
        self.mov_reg_imm64([0x48, 0xB8], value);
    }

    fn mov_rcx(&mut self, value: u64) {
        self.mov_reg_imm64([0x48, 0xB9], value);
    }

    fn mov_r8(&mut self, value: u64) {
        self.mov_reg_imm64([0x49, 0xB8], value);
    }

    fn inc_ptr_rax(&mut self) {
        self.raw(&[0x48, 0xFF, 0x00]);
    }

    fn call_iat(&mut self, iat_rva: u32) {
        self.raw(&[0xFF, 0x15]);
        let at = self.bytes.len();
        self.bytes.extend_from_slice(&[0; 4]);
        self.rel32.push((at, iat_rva));
    }

    /// `jne rel8` with a placeholder; the target byte offset is patched by
    /// [`Code::jne_to`].
    fn jne_placeholder(&mut self) -> usize {
        self.raw(&[0x75, 0x00]);
        self.bytes.len() - 1
    }

    fn jne_to(&mut self, operand: usize, target: usize) {
        self.rel8.push((operand, target));
    }

    fn finish(mut self) -> Vec<u8> {
        for (at, value) in self.abs64 {
            let value = IMAGE_BASE + value;
            self.bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        for (at, target_rva) in self.rel32 {
            let next = IMAGE_BASE as i64 + self.rva as i64 + at as i64 + 4;
            let target = IMAGE_BASE as i64 + i64::from(target_rva);
            let disp = (target - next) as i32;
            self.bytes[at..at + 4].copy_from_slice(&disp.to_le_bytes());
        }
        for (operand, target) in self.rel8 {
            let disp = target as i32 - (operand as i32 + 1);
            assert!((-128..=127).contains(&disp), "rel8 out of range");
            self.bytes[operand] = disp as u8;
        }
        self.bytes
    }
}

/// Entry point: create the worker, then spin forever without a wait.
fn entry_code() -> Vec<u8> {
    let mut code = Code::new(ENTRY_RVA);
    // Witness that the continuous body started.
    code.mov_rax(u64::from(W_MAIN_ENTER_RVA));
    code.inc_ptr_rax();
    // CreateThread(NULL, 0, worker_body, 0, 0, NULL).
    code.raw(&[0x31, 0xC9]); // xor ecx, ecx
    code.raw(&[0x31, 0xD2]); // xor edx, edx
    code.mov_r8(u64::from(WORKER_BODY_RVA));
    code.raw(&[0x45, 0x31, 0xC9]); // xor r9d, r9d
    code.raw(&[0x48, 0x83, 0xEC, 0x38]); // sub rsp, 0x38 (shadow + 2 args)
    code.raw(&[0x48, 0xC7, 0x44, 0x24, 0x20, 0, 0, 0, 0]); // [rsp+0x20] = 0
    code.raw(&[0x48, 0xC7, 0x44, 0x24, 0x28, 0, 0, 0, 0]); // [rsp+0x28] = 0
    code.call_iat(IAT0_RVA);
    code.raw(&[0x48, 0x83, 0xC4, 0x38]); // add rsp, 0x38
    // Continuous body: nop; jmp -3, forever.
    code.raw(&[0x90, 0xEB, 0xFD]);
    code.finish()
}

/// DLL thread-attach callback: queue one APC to the current thread while the
/// notification is in flight, then return so the notification can finish.
fn tls_callback_code() -> Vec<u8> {
    let mut code = Code::new(TLS_CALLBACK_RVA);
    code.raw(&[0x83, 0xFA, 0x02]); // cmp edx, DLL_THREAD_ATTACH
    let jne = code.jne_placeholder();
    code.mov_rax(u64::from(W_TLS_ATTACH_RVA));
    code.inc_ptr_rax();
    code.raw(&[0x48, 0x83, 0xEC, 0x28]); // sub rsp, 0x28 (shadow space)
    code.mov_rcx(u64::from(APC_ROUTINE_RVA));
    code.raw(&[0x48, 0xC7, 0xC2, 0xFE, 0xFF, 0xFF, 0xFF]); // mov rdx, -2 (current thread)
    code.raw(&[0x45, 0x31, 0xC0]); // xor r8d, r8d
    code.call_iat(IAT1_RVA);
    code.raw(&[0x48, 0x83, 0xC4, 0x28]); // add rsp, 0x28
    // Record the service return value: 1 means the APC was accepted.
    code.raw(&[0x48, 0x89, 0xC2]); // mov rdx, rax
    code.mov_rax(u64::from(W_QUEUED_RVA));
    code.raw(&[0x48, 0x89, 0x10]); // mov [rax], rdx
    let ret = code.bytes.len();
    code.raw(&[0xC3]);
    code.jne_to(jne, ret);
    code.finish()
}

/// Worker body: a continuous body that never blocks.
fn worker_body_code() -> Vec<u8> {
    let mut code = Code::new(WORKER_BODY_RVA);
    code.mov_rax(u64::from(W_WORKER_ENTER_RVA));
    code.inc_ptr_rax();
    code.raw(&[0x90, 0xEB, 0xFD]);
    code.finish()
}

/// APC routine: the witness that proves delivery.
fn apc_routine_code() -> Vec<u8> {
    let mut code = Code::new(APC_ROUTINE_RVA);
    code.mov_rax(u64::from(W_APC_RVA));
    code.inc_ptr_rax();
    code.raw(&[0xC3]);
    code.finish()
}

/// Original PE32+ image: two sections, two kernel32 imports, one TLS
/// callback. Loaded at its preferred base, so no relocations are needed.
fn build_image() -> Vec<u8> {
    let mut pe = vec![0u8; 0x600];
    pe[0..2].copy_from_slice(b"MZ");
    pe[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    pe[0x80..0x84].copy_from_slice(b"PE\0\0");
    let coff = 0x84;
    pe[coff..coff + 2].copy_from_slice(&0x8664u16.to_le_bytes()); // AMD64
    pe[coff + 2..coff + 4].copy_from_slice(&2u16.to_le_bytes()); // two sections
    pe[coff + 16..coff + 18].copy_from_slice(&240u16.to_le_bytes()); // optional header size
    let optional = coff + 20;
    pe[optional..optional + 2].copy_from_slice(&0x20Bu16.to_le_bytes()); // PE32+
    pe[optional + 4..optional + 8].copy_from_slice(&0x200u32.to_le_bytes()); // size of code
    pe[optional + 8..optional + 12].copy_from_slice(&0x200u32.to_le_bytes()); // init data
    pe[optional + 16..optional + 20].copy_from_slice(&ENTRY_RVA.to_le_bytes());
    pe[optional + 20..optional + 24].copy_from_slice(&TEXT_RVA.to_le_bytes());
    pe[optional + 24..optional + 32].copy_from_slice(&IMAGE_BASE.to_le_bytes());
    pe[optional + 32..optional + 36].copy_from_slice(&0x1000u32.to_le_bytes()); // section align
    pe[optional + 36..optional + 40].copy_from_slice(&0x200u32.to_le_bytes()); // file align
    pe[optional + 56..optional + 60].copy_from_slice(&0x3000u32.to_le_bytes()); // image size
    pe[optional + 60..optional + 64].copy_from_slice(&0x200u32.to_le_bytes()); // header size
    pe[optional + 68..optional + 70].copy_from_slice(&3u16.to_le_bytes()); // console subsystem
    pe[optional + 72..optional + 80].copy_from_slice(&0x10_0000u64.to_le_bytes()); // stack reserve
    pe[optional + 80..optional + 88].copy_from_slice(&0x1000u64.to_le_bytes()); // stack commit
    pe[optional + 108..optional + 112].copy_from_slice(&16u32.to_le_bytes()); // data dirs
    // Import directory (index 1) and TLS directory (index 9).
    pe[optional + 120..optional + 124].copy_from_slice(&IMPORT_DESC_RVA.to_le_bytes());
    pe[optional + 124..optional + 128].copy_from_slice(&60u32.to_le_bytes());
    pe[optional + 184..optional + 188].copy_from_slice(&TLS_DIR_RVA.to_le_bytes());
    pe[optional + 188..optional + 192].copy_from_slice(&40u32.to_le_bytes());

    let section = optional + 240;
    let mut header = |index: usize, name: &[u8], rva: u32, raw: u32, size: u32, flags: u32| {
        let at = section + 40 * index;
        pe[at..at + name.len()].copy_from_slice(name);
        pe[at + 8..at + 12].copy_from_slice(&size.to_le_bytes()); // virtual size
        pe[at + 12..at + 16].copy_from_slice(&rva.to_le_bytes());
        pe[at + 16..at + 20].copy_from_slice(&size.to_le_bytes()); // raw size
        pe[at + 20..at + 24].copy_from_slice(&raw.to_le_bytes());
        pe[at + 36..at + 40].copy_from_slice(&flags.to_le_bytes());
    };
    header(0, b".text", TEXT_RVA, 0x200, 0x200, 0x6000_0020);
    header(1, b".rdata", RDATA_RVA, 0x400, 0x200, 0xC000_0040);

    // Code.
    pe[0x200..0x200 + entry_code().len()].copy_from_slice(&entry_code());
    let at = 0x200 + (TLS_CALLBACK_RVA - TEXT_RVA) as usize;
    pe[at..at + tls_callback_code().len()].copy_from_slice(&tls_callback_code());
    let at = 0x200 + (WORKER_BODY_RVA - TEXT_RVA) as usize;
    pe[at..at + worker_body_code().len()].copy_from_slice(&worker_body_code());
    let at = 0x200 + (APC_ROUTINE_RVA - TEXT_RVA) as usize;
    pe[at..at + apc_routine_code().len()].copy_from_slice(&apc_routine_code());

    let rdata = |rva: u32| 0x400 + (rva - RDATA_RVA) as usize;
    // Import descriptors: INT, name, IAT for each, then a null terminator.
    for (index, (int, iat)) in [(INT0_RVA, IAT0_RVA), (INT1_RVA, IAT1_RVA)]
        .into_iter()
        .enumerate()
    {
        let descriptor = rdata(IMPORT_DESC_RVA) + 20 * index;
        pe[descriptor..descriptor + 4].copy_from_slice(&int.to_le_bytes());
        pe[descriptor + 12..descriptor + 16].copy_from_slice(&DLL_NAME_RVA.to_le_bytes());
        pe[descriptor + 16..descriptor + 20].copy_from_slice(&iat.to_le_bytes());
    }
    for (int, iat, hint) in [
        (INT0_RVA, IAT0_RVA, HINT_NAME0_RVA),
        (INT1_RVA, IAT1_RVA, HINT_NAME1_RVA),
    ] {
        pe[rdata(int)..rdata(int) + 8].copy_from_slice(&u64::from(hint).to_le_bytes());
        pe[rdata(iat)..rdata(iat) + 8].copy_from_slice(&u64::from(hint).to_le_bytes());
    }
    let name = b"kernel32.dll\0";
    pe[rdata(DLL_NAME_RVA)..rdata(DLL_NAME_RVA) + name.len()].copy_from_slice(name);
    let create = b"CreateThread\0";
    pe[rdata(HINT_NAME0_RVA) + 2..rdata(HINT_NAME0_RVA) + 2 + create.len()].copy_from_slice(create);
    let queue = b"QueueUserAPC\0";
    pe[rdata(HINT_NAME1_RVA) + 2..rdata(HINT_NAME1_RVA) + 2 + queue.len()].copy_from_slice(queue);

    // TLS directory and callback array. The image loads at its preferred base
    // so the absolute addresses need no relocation.
    let tls = rdata(TLS_DIR_RVA);
    pe[tls..tls + 8].copy_from_slice(&(IMAGE_BASE + u64::from(TLS_RAW_START_RVA)).to_le_bytes());
    pe[tls + 8..tls + 16].copy_from_slice(&(IMAGE_BASE + u64::from(TLS_RAW_END_RVA)).to_le_bytes());
    pe[tls + 16..tls + 24].copy_from_slice(&(IMAGE_BASE + u64::from(TLS_INDEX_RVA)).to_le_bytes());
    pe[tls + 24..tls + 32]
        .copy_from_slice(&(IMAGE_BASE + u64::from(TLS_CALLBACKS_RVA)).to_le_bytes());
    let callbacks = rdata(TLS_CALLBACKS_RVA);
    pe[callbacks..callbacks + 8]
        .copy_from_slice(&(IMAGE_BASE + u64::from(TLS_CALLBACK_RVA)).to_le_bytes());
    pe[callbacks + 8..callbacks + 16].copy_from_slice(&0u64.to_le_bytes());
    pe
}

fn witness(memory: &GuestMemory, rva: u32) -> u64 {
    memory.read_u64(IMAGE_BASE + u64::from(rva)).unwrap()
}

#[derive(Debug)]
struct Observation {
    main_enter: u64,
    tls_attach: u64,
    queued: u64,
    apc: u64,
    worker_enter: u64,
    exit: String,
}

/// Run the bounded scenario on its own thread and report the witnesses. The
/// supervisor in the test abandons it if it exceeds the wall-clock bound.
fn run_bounded_scenario() -> Observation {
    let image = build_image();
    let state = std::sync::Arc::new(ServicesState::new(std::sync::Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, std::sync::Arc::clone(&state));
    let layout = StartupLayout {
        image_base: IMAGE_BASE,
        stack_top: STACK_TOP,
        tls_base: TLS_BASE,
    };
    let result = run_synthetic_startup_scheduled(
        &image,
        layout,
        registry,
        state,
        INSTRUCTION_BOUND,
        QUANTUM,
        |_| {},
    )
    .expect("the bounded APC scenario started");
    Observation {
        main_enter: witness(&result.image.memory, W_MAIN_ENTER_RVA),
        tls_attach: witness(&result.image.memory, W_TLS_ATTACH_RVA),
        queued: witness(&result.image.memory, W_QUEUED_RVA),
        apc: witness(&result.image.memory, W_APC_RVA),
        worker_enter: witness(&result.image.memory, W_WORKER_ENTER_RVA),
        exit: format!("{:?}", result.execution.exit_reason),
    }
}

// Target: the scheduler calls no safe point for a body that keeps running, so
// an APC queued while a DLL notification is in flight is never delivered.
// Un-ignore once continuous bodies poll `threads::safe_point` at block
// boundaries. The bounded run reproduces the hole instead of hanging.
#[test]
#[ignore = "target: APC safe points at block boundaries for a continuously running guest body"]
fn apc_queued_during_dll_notification_is_delivered_to_a_continuous_body() {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        sender.send(run_bounded_scenario()).ok();
    });
    let observed = match receiver.recv_timeout(SUPERVISOR) {
        Ok(observed) => observed,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!(
            "the bounded APC scenario did not finish within {SUPERVISOR:?}; the supervisor abandoned it"
        ),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            panic!("the bounded APC scenario panicked before reporting witnesses")
        }
    };
    // The scenario must actually have happened before the starvation claim is
    // meaningful: the notification ran, the APC was accepted, and both bodies
    // kept running without blocking.
    assert_eq!(
        observed.tls_attach, 1,
        "the worker's DLL_THREAD_ATTACH notification did not run: {observed:?}"
    );
    assert_eq!(
        observed.queued, 1,
        "QueueUserAPC from inside the in-flight notification was not accepted: {observed:?}"
    );
    assert!(
        observed.worker_enter > 0,
        "the worker's continuous body never ran: {observed:?}"
    );
    assert!(
        observed.main_enter > 0,
        "the entry's continuous body never ran: {observed:?}"
    );
    assert!(
        observed.apc > 0,
        "the APC was not delivered within {INSTRUCTION_BOUND} instructions \
         (exit={}, main_enter={}, tls_attach={}, queued={}, worker_enter={}, apc={}). \
         The body never blocks, so no alertable wait polls a safe point, and the \
         scheduler does not poll one at block boundaries. The queued APC stays in \
         the thread table until detach.",
        observed.exit,
        observed.main_enter,
        observed.tls_attach,
        observed.queued,
        observed.worker_enter,
        observed.apc
    );
}
