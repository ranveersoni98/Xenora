// SPDX-License-Identifier: GPL-3.0-or-later

// Simultaneous-execution tests for the shared (`GuestAccess::Shared`)
// slice path: two guest threads run translated code on two host threads
// against one `GuestMemory`, each observing the other's counter move
// while it is itself running. The same programs run sequentially as a
// negative control: then neither can ever observe a change, because the
// other thread is not executing while a slice runs.

const SHARED_CODE: u64 = 0x10_0000;
const SHARED_DATA: u64 = 0x20_0000;
const DATA_LEN: usize = 0x1_0000;
const SLICE_LIMIT: usize = 8_000_000;
const CONTROL_SLICE: usize = 50_000;
/// Sampling iterations each thread runs before giving up on observing the
/// other. Large enough that two concurrently scheduled threads always
/// overlap, small enough that one slice holds the whole loop.
const SAMPLE_ITERS: u32 = 200_000;

// Data words, one writer each (so plain movs are race-free):
//   +0x00 a_in       +0x04 b_in
//   +0x08 b_count    +0x0c a_count
//   +0x10 a_observed +0x14 b_observed

/// A tiny x86-64 emitter with forward labels (rel8 branches only), so the
/// overlap programs below read as their assembly.
struct Program {
    code: Vec<u8>,
    labels: Vec<(&'static str, usize)>,
    fixups: Vec<(usize, &'static str)>,
}

impl Program {
    fn new() -> Self {
        Self {
            code: Vec::new(),
            labels: Vec::new(),
            fixups: Vec::new(),
        }
    }

    fn emit(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    fn label(&mut self, name: &'static str) {
        self.labels.push((name, self.code.len()));
    }

    fn jcc(&mut self, opcode: u8, label: &'static str) {
        self.emit(&[opcode, 0]);
        self.fixups.push((self.code.len() - 1, label));
    }

    fn finish(mut self) -> Vec<u8> {
        for (at, name) in self.fixups {
            let target = self
                .labels
                .iter()
                .find(|(label, _)| *label == name)
                .map(|(_, offset)| *offset)
                .unwrap_or_else(|| panic!("undefined label {name}"));
            let displacement = target as isize - (at as isize + 1);
            assert!(
                (-128..=127).contains(&displacement),
                "rel8 out of range for {name}"
            );
            self.code[at] = displacement as u8;
        }
        self.code
    }
}

fn mov_rbx_imm64(program: &mut Program, value: u64) {
    program.emit(&[0x48, 0xBB]);
    program.emit(&value.to_le_bytes());
}

fn mov_mem_imm32(program: &mut Program, disp: u8, value: u32) {
    program.emit(&[0xC7, 0x43, disp]);
    program.emit(&value.to_le_bytes());
}

fn mov_mem_esi(program: &mut Program, disp: u8) {
    program.emit(&[0x89, 0x73, disp]);
}

fn mov_edx_mem(program: &mut Program, disp: u8) {
    program.emit(&[0x8B, 0x53, disp]);
}

fn mov_edi_mem(program: &mut Program, disp: u8) {
    program.emit(&[0x8B, 0x7B, disp]);
}

/// One participant: wait until the peer is inside, then repeatedly compare
/// two back-to-back reads of the peer's counter; a difference means the
/// peer wrote between them, i.e. while this thread was executing.
/// `own_in`/`peer_in`, `own_count`/`peer_count` and `observed` are
/// data-word offsets. The counter is a local register stored plainly (one
/// writer per word), and both reads of a pair are in one basic block, so a
/// stale register from an earlier slice can never fake the observation.
///
/// Each backedge is a bare `jmp` block: the DBT forces a polling loop's
/// memory reads through the shared semantics, which a shared slice cannot
/// run, and the polling heuristics classify a block whose *last*
/// instruction is the `jmp`/`jcc` backedge and which contains a memory
/// read. With the reads and the backedge in different blocks, no loop is
/// reclassified.
fn participant(own_in: u8, peer_in: u8, own_count: u8, peer_count: u8, observed: u8) -> Vec<u8> {
    let mut p = Program::new();
    mov_rbx_imm64(&mut p, SHARED_DATA);
    mov_mem_imm32(&mut p, own_in, 1);
    // Wait for the peer to enter its slice (may span slices).
    p.label("wait_peer");
    mov_edx_mem(&mut p, peer_in);
    p.emit(&[0x85, 0xD2]); // test edx, edx
    p.jcc(0x75, "ready"); // jnz ready
    p.jcc(0xEB, "wait_peer"); // jmp wait_peer
    p.label("ready");
    p.emit(&[0x31, 0xF6]); // xor esi, esi
    p.emit(&[0xB9]); // mov ecx, SAMPLE_ITERS
    p.emit(&SAMPLE_ITERS.to_le_bytes());
    p.label("sample");
    p.emit(&[0x8B, 0x43, peer_count]); // mov eax, [rbx+peer_count]
    mov_edi_mem(&mut p, peer_count);
    p.emit(&[0x39, 0xF8]); // cmp eax, edi
    p.jcc(0x74, "no_change"); // je no_change
    mov_mem_imm32(&mut p, observed, 1);
    p.label("no_change");
    mov_mem_esi(&mut p, own_count);
    p.emit(&[0xFF, 0xC6]); // inc esi
    p.emit(&[0xFF, 0xC9]); // dec ecx
    p.jcc(0x74, "done"); // jz done
    p.jcc(0xEB, "sample"); // jmp sample
    p.label("done");
    p.emit(&[0xF4]); // hlt
    p.finish()
}

fn setup() -> (GuestMemory, u64) {
    let first = participant(0x00, 0x04, 0x0c, 0x08, 0x10);
    let second = participant(0x04, 0x00, 0x08, 0x0c, 0x14);
    let second_entry = SHARED_CODE + first.len() as u64;
    let mut code = first;
    code.extend_from_slice(&second);
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(
            SHARED_CODE,
            code.len(),
            MemoryPermissions::READ_EXECUTE,
            &code,
        )
        .unwrap();
    memory
        .map_region(SHARED_DATA, DATA_LEN, MemoryPermissions::READ_WRITE)
        .unwrap();
    (memory, second_entry)
}

/// One guest thread: fresh engine and CPU, slices until it halts. Created
/// inside the host thread because a `DbtEngine` owns raw JIT pointers and
/// is not `Send`.
fn run_guest(memory: &GuestMemory, entry: u64, limit: usize) {
    let mut engine = DbtEngine::new(1 << 20).unwrap();
    let mut cpu = CpuState::new(entry, SHARED_DATA + DATA_LEN as u64 - 0x100);
    for _ in 0..64 {
        let result = engine.run_slice(&mut cpu, GuestAccess::shared(memory).expect("shared access"), limit);
        if result.exit_reason == ExitReason::Halt {
            return;
        }
        assert_eq!(
            result.exit_reason,
            ExitReason::StepLimitExceeded,
            "guest thread stopped unexpectedly"
        );
    }
    panic!("guest thread did not halt");
}

fn word(memory: &GuestMemory, offset: u64) -> u32 {
    memory.read_u32(SHARED_DATA + offset).unwrap()
}

/// `lock inc dword [rbx]` is one atomic step: a shared slice cannot make the
/// read and write atomic with per-access region locks, so the helper stops
/// the block and the dispatcher re-runs the instruction under an exclusive
/// window. Two guest threads incrementing the same word must therefore lose
/// no update (the quiescence gate serializes the windows).
#[test]
fn shared_slices_run_locked_rmw_atomically() {
    const INCREMENTS: u32 = 200;
    let mut p = Program::new();
    mov_rbx_imm64(&mut p, SHARED_DATA);
    p.emit(&[0xB9]); // mov ecx, INCREMENTS
    p.emit(&INCREMENTS.to_le_bytes());
    p.label("again");
    p.emit(&[0xF0, 0xFF, 0x03]); // lock inc dword [rbx]
    p.emit(&[0xFF, 0xC9]); // dec ecx
    p.jcc(0x75, "again"); // jnz again
    p.emit(&[0xF4]); // hlt
    let code = p.finish();

    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(
            SHARED_CODE,
            code.len(),
            MemoryPermissions::READ_EXECUTE,
            &code,
        )
        .unwrap();
    memory
        .map_region(SHARED_DATA, DATA_LEN, MemoryPermissions::READ_WRITE)
        .unwrap();
    std::thread::scope(|scope| {
        let memory = &memory;
        for _ in 0..2 {
            scope.spawn(move || {
                let mut engine = DbtEngine::new(1 << 20).unwrap();
                let mut cpu = CpuState::new(SHARED_CODE, SHARED_DATA + DATA_LEN as u64 - 0x100);
                for _ in 0..64 {
                    let result =
                        engine.run_slice(&mut cpu, GuestAccess::shared(memory).expect("shared access"), SLICE_LIMIT);
                    if result.exit_reason == ExitReason::Halt {
                        return;
                    }
                    assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
                }
                panic!("guest thread did not halt");
            });
        }
    });
    assert_eq!(
        word(&memory, 0),
        2 * INCREMENTS,
        "a shared locked RMW lost an update"
    );
}

/// A host service called from a shared slice runs inside an exclusive
/// window: it gets `&mut GuestMemory` and its writes are visible.
#[test]
fn shared_slice_dispatches_a_host_service() {
    const SERVICE: u64 = 0x30_0000;
    let mut p = Program::new();
    mov_rbx_imm64(&mut p, SHARED_DATA);
    p.emit(&[0x48, 0xB8]); // mov rax, SERVICE
    p.emit(&SERVICE.to_le_bytes());
    p.emit(&[0xFF, 0xD0]); // call rax
    p.emit(&[0xF4]); // hlt
    let code = p.finish();

    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(
            SHARED_CODE,
            code.len(),
            MemoryPermissions::READ_EXECUTE,
            &code,
        )
        .unwrap();
    memory
        .map_region(SHARED_DATA, DATA_LEN, MemoryPermissions::READ_WRITE)
        .unwrap();

    let mut engine = DbtEngine::new(1 << 20).unwrap();
    engine.register_service(SERVICE, |cpu, memory| {
        let rsp = cpu.get(Register::Rsp);
        cpu.rip = memory.read_u64(rsp).map_err(ExitReason::MemoryFault)?;
        cpu.set(Register::Rsp, rsp + 8);
        memory
            .write_u64(SHARED_DATA + 8, 0x1234)
            .map_err(ExitReason::MemoryFault)
    });
    let mut cpu = CpuState::new(SHARED_CODE, SHARED_DATA + DATA_LEN as u64 - 0x100);
    let result = engine.run_slice(&mut cpu, GuestAccess::shared(&memory).expect("shared access"), SLICE_LIMIT);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(memory.read_u64(SHARED_DATA + 8).unwrap(), 0x1234);
}

/// A memory-indirect dispatch (`jmp qword ptr [rip+2]`) in a shared slice is
/// retried exclusively at the block boundary because the shared semantics
/// cannot run it mid-block. The retry must keep the branch target the
/// instruction installed: the fall-through here is `int3` padding, so
/// overwriting RIP with the next instruction turns a valid tail call into a
/// breakpoint fault (the live title's threadpool abort shape).
#[test]
fn shared_slice_keeps_a_memory_indirect_dispatch_target() {
    let mut p = Program::new();
    p.emit(&[0xFF, 0x25, 0x02, 0x00, 0x00, 0x00]); // jmp qword ptr [rip+2]
    p.emit(&[0xCC, 0xCC]); // fall-through padding
    p.emit(&(SHARED_CODE + 0x10).to_le_bytes()); // target word at +8
    p.emit(&[0xF4]); // hlt at +0x10
    let code = p.finish();

    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(
            SHARED_CODE,
            code.len(),
            MemoryPermissions::READ_EXECUTE,
            &code,
        )
        .unwrap();
    memory
        .map_region(SHARED_DATA, DATA_LEN, MemoryPermissions::READ_WRITE)
        .unwrap();

    let mut engine = DbtEngine::new(1 << 20).unwrap();
    let mut cpu = CpuState::new(SHARED_CODE, SHARED_DATA + DATA_LEN as u64 - 0x100);
    let result = engine.run_slice(&mut cpu, GuestAccess::shared(&memory).expect("shared access"), SLICE_LIMIT);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    // Halt advances RIP past the `hlt` at +0x10; reaching it at all proves
    // the dispatch took the target word instead of falling into `int3`.
    assert_eq!(cpu.rip, SHARED_CODE + 0x11);
}

/// The overlap proof: each thread only records an observation after the
/// peer's counter changed *during its own slice*. Two threads on two host
/// threads both record it, so both were executing at the same time.
#[test]
fn two_guest_threads_execute_simultaneously_in_shared_slices() {
    let (memory, second_entry) = setup();
    std::thread::scope(|scope| {
        let memory = &memory;
        let first = scope.spawn(move || run_guest(memory, SHARED_CODE, SLICE_LIMIT));
        let second = scope.spawn(move || run_guest(memory, second_entry, SLICE_LIMIT));
        first.join().unwrap();
        second.join().unwrap();
    });
    assert_eq!(
        word(&memory, 0x10),
        1,
        "first thread never saw the second run"
    );
    assert_eq!(
        word(&memory, 0x14),
        1,
        "second thread never saw the first run"
    );
    assert!(
        word(&memory, 0x08) > 0 && word(&memory, 0x0c) > 0,
        "both counters advanced"
    );
}

/// Negative control for the proof above: with the same programs run one
/// slice after another on one host thread, neither can observe the peer's
/// counter change, so neither records an observation. A "passing" overlap
/// assertion that does not depend on real simultaneity would fail here.
/// The title's futex handoff word, run on two simultaneous shared slices:
/// the low dword carries a slot tag and the high dword a signed waiter
/// count (a waiter CASes it down by one before parking, the releaser CASes
/// it back up before posting the slot semaphore). Each thread runs
/// `ITERS` matched decrement/increment pairs through `lock cmpxchg` retry
/// loops; a lost or torn update would leave the word nonzero (or wedge a
/// retry loop, which `run_guest` reports as a non-halting slice). The
/// `-2` observation proves at least two waiters were queued at once, so
/// the run really exercised the handoff under overlap.
#[test]
fn shared_futex_word_handoffs_are_never_lost() {
    const ITERS: u32 = 100_000;
    let mut p = Program::new();
    mov_rbx_imm64(&mut p, SHARED_DATA);
    p.emit(&[0x48, 0xBE]); // mov rsi, 1<<32 (one waiter)
    p.emit(&(1u64 << 32).to_le_bytes());
    p.emit(&[0xB9]); // mov ecx, ITERS
    p.emit(&ITERS.to_le_bytes());
    p.label("again");
    p.emit(&[0x48, 0x8B, 0x03]); // mov rax, [rbx] (expected)
    p.emit(&[0x48, 0x89, 0xC2]); // mov rdx, rax
    p.emit(&[0x48, 0x29, 0xF2]); // sub rdx, rsi (waiter: high - 1)
    p.emit(&[0xF0, 0x48, 0x0F, 0xB1, 0x13]); // lock cmpxchg [rbx], rdx
    p.jcc(0x75, "again"); // jne again (CAS failed: reload)
    // Queue-depth witness: the high dword is at most -2 when two waiters
    // are queued at once. Plain store, same value from both threads.
    p.emit(&[0x8B, 0x43, 0x04]); // mov eax, [rbx+4]
    p.emit(&[0x83, 0xF8, 0xFE]); // cmp eax, -2
    p.jcc(0x7F, "nosignal"); // jg nosignal
    p.emit(&[0xC7, 0x43, 0x08, 0x01, 0x00, 0x00, 0x00]); // mov dword [rbx+8], 1
    p.label("nosignal");
    p.label("wake");
    p.emit(&[0x48, 0x8B, 0x03]); // mov rax, [rbx]
    p.emit(&[0x48, 0x89, 0xC2]); // mov rdx, rax
    p.emit(&[0x48, 0x01, 0xF2]); // add rdx, rsi (wake: high + 1)
    p.emit(&[0xF0, 0x48, 0x0F, 0xB1, 0x13]); // lock cmpxchg [rbx], rdx
    p.jcc(0x75, "wake"); // jne wake
    p.emit(&[0xFF, 0xC9]); // dec ecx
    p.jcc(0x75, "again"); // jne again
    p.emit(&[0xF4]); // hlt
    let code = p.finish();

    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(
            SHARED_CODE,
            code.len(),
            MemoryPermissions::READ_EXECUTE,
            &code,
        )
        .unwrap();
    memory
        .map_region(SHARED_DATA, DATA_LEN, MemoryPermissions::READ_WRITE)
        .unwrap();
    std::thread::scope(|scope| {
        let memory = &memory;
        for _ in 0..2 {
            scope.spawn(move || run_guest(memory, SHARED_CODE, SLICE_LIMIT));
        }
    });
    assert_eq!(
        (word(&memory, 0), word(&memory, 4)),
        (0, 0),
        "a futex handoff was lost: the packed word did not drain"
    );
    assert_eq!(
        word(&memory, 8),
        1,
        "the run never queued two waiters at once, so no handoff was exercised"
    );
}

#[test]
fn sequential_slices_never_observe_each_other() {
    let (memory, second_entry) = setup();
    let mut first_engine = DbtEngine::new(1 << 20).unwrap();
    let mut second_engine = DbtEngine::new(1 << 20).unwrap();
    let stack = SHARED_DATA + DATA_LEN as u64 - 0x100;
    let mut first_cpu = CpuState::new(SHARED_CODE, stack);
    let mut second_cpu = CpuState::new(second_entry, stack);
    for _ in 0..4 {
        let _ = first_engine.run_slice(&mut first_cpu, GuestAccess::shared(&memory).expect("shared access"), CONTROL_SLICE);
        let _ =
            second_engine.run_slice(&mut second_cpu, GuestAccess::shared(&memory).expect("shared access"), CONTROL_SLICE);
        if word(&memory, 0x10) != 0 || word(&memory, 0x14) != 0 {
            break;
        }
    }
    assert_eq!(
        word(&memory, 0x10),
        0,
        "sequential slices must never look simultaneous"
    );
    assert_eq!(
        word(&memory, 0x14),
        0,
        "sequential slices must never look simultaneous"
    );
}
