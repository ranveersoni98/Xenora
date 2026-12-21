// SPDX-License-Identifier: GPL-3.0-or-later

//! Minimal x86-64 guest CPU register state and bounded instruction interpreter.
//!
//! Executes real x86-64 opcodes in software against isolated `GuestMemory`.
//! Never executes guest x86-64 code natively on host ARM64.

use crate::memory::{GuestMemory, MemoryError};
use crate::x86_decode::{DecodeError, decode};
use crate::x86_exec;
use std::fmt;

pub mod capabilities;
pub mod x87_arithmetic;
pub mod x87_conversion;
pub mod x87_stack;
pub mod xstate;

/// 64-bit General Purpose Register identifiers in x86-64.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Register {
    Rax = 0,
    Rcx = 1,
    Rdx = 2,
    Rbx = 3,
    Rsp = 4,
    Rbp = 5,
    Rsi = 6,
    Rdi = 7,
    R8 = 8,
    R9 = 9,
    R10 = 10,
    R11 = 11,
    R12 = 12,
    R13 = 13,
    R14 = 14,
    R15 = 15,
}

impl Register {
    pub fn from_index(index: u8) -> Self {
        match index & 0xF {
            0 => Self::Rax,
            1 => Self::Rcx,
            2 => Self::Rdx,
            3 => Self::Rbx,
            4 => Self::Rsp,
            5 => Self::Rbp,
            6 => Self::Rsi,
            7 => Self::Rdi,
            8 => Self::R8,
            9 => Self::R9,
            10 => Self::R10,
            11 => Self::R11,
            12 => Self::R12,
            13 => Self::R13,
            14 => Self::R14,
            15 => Self::R15,
            _ => unreachable!(),
        }
    }
}

/// RFLAGS status bits tracked during guest execution.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RFlags {
    pub cf: bool, // Carry flag
    pub zf: bool, // Zero flag
    pub sf: bool, // Sign flag
    pub of: bool, // Overflow flag
    pub pf: bool, // Parity flag
    pub af: bool, // Auxiliary carry flag
}

/// SSE control and status register. Reset state masks every exception and
/// rounds to nearest (Intel SDM Vol. 1, 10.2.3).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mxcsr(pub u32);

impl Mxcsr {
    pub const RESET: u32 = 0x1F80;
    /// Bits that exist; loading any other bit raises #GP.
    pub const WRITABLE: u32 = 0xFFFF;
}

impl Default for Mxcsr {
    fn default() -> Self {
        Self(Self::RESET)
    }
}

/// x87 FPU control, status and tag words.
///
/// The guest state is independent of the host floating-point environment.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct X87State {
    pub control: u16,
    pub status: u16,
    pub tag: u16,
}

impl X87State {
    /// What FINIT and FNINIT set (Intel SDM Vol. 2A, "FINIT/FNINIT"; Vol. 1,
    /// 8.1.3 to 8.1.7): every exception masked, 64-bit precision, round to
    /// nearest; no flag, top of stack 0; every register tagged empty.
    pub const INIT: Self = Self {
        control: 0x037F,
        status: 0,
        tag: 0xFFFF,
    };
}

impl Default for X87State {
    fn default() -> Self {
        Self::INIT
    }
}

/// AMD `MONITORX`/`MWAITX` monitor: the address armed by `MONITORX` and the
/// 32-bit word read there at arm time. This is a hint, not architectural
/// state: it never touches guest memory and changes no guest-visible register
/// or flag, so a slice boundary, a migration or an unavailable monitor may
/// drop it and `MWAITX` still behaves as the architecture allows (it may
/// return immediately). Kept in [`CpuState`] because that state moves with
/// the guest thread, exactly like `repeat_flags`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MonitorState {
    address: u64,
    value: u32,
    armed: bool,
}

/// x86-64 CPU state. Native DBT accesses the general registers and RIP by offset.
#[repr(C)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuState {
    pub gpr: [u64; 16],
    pub rip: u64,
    pub flags: RFlags,
    pub gs_base: u64,
    pub fs_base: u64,
    /// XMM0-XMM15, lane 0 in the low bits.
    pub xmm: [u128; 16],
    pub mxcsr: Mxcsr,
    /// Direction flag: string instructions step RSI and RDI down when set.
    pub df: bool,
    /// Starts as FNINIT leaves it. The value an operating system gives a new
    /// thread is not modelled.
    pub x87: X87State,
    /// Bits 255:128 of YMM0-YMM15. Legacy SSE instructions never change them.
    pub ymm_high: [u128; 16],
    /// While a repeated CMPS or SCAS is part-way through, its address and the
    /// status flags it began with. A fault on a later element restores those
    /// flags (Intel SDM Vol. 2B, REP/REPE/REPZ/REPNE/REPNZ). Each element is a
    /// step of its own, so this is not architectural state. It is kept here so
    /// that where a step budget splits a repeat cannot change its result.
    pub repeat_flags: Option<(u64, RFlags)>,
    /// Physical x87/MMX register order R0–R7, as little-endian binary80.
    pub x87_st: [[u8; 10]; 8],
    pub x87_fip: u64,
    pub x87_fdp: u64,
    pub x87_fop: u16,
    pub x87_fcs: u16,
    pub x87_fds: u16,
    /// AMD MONITORX/MWAITX monitor; see [`MonitorState`]. Not architectural.
    pub(crate) monitor: MonitorState,
    /// EFLAGS bits Xenora keeps but gives no execution behavior to: IF, TF,
    /// IOPL, NT, RF, VM, AC, VIF, VIP and ID. They are carried through a
    /// `CONTEXT` (and a later capture) unchanged so a handler's edit is not
    /// silently lost on resume. The arithmetic flags live in `flags`, DF in
    /// `df`; no instruction reads this word, because Xenora models neither
    /// interrupts nor debug traps.
    pub rflags_system: u32,
}

impl CpuState {
    pub fn new(entry_point: u64, stack_pointer: u64) -> Self {
        let mut gpr = [0u64; 16];
        gpr[Register::Rsp as usize] = stack_pointer;
        Self {
            gpr,
            rip: entry_point,
            flags: RFlags::default(),
            gs_base: 0,
            fs_base: 0,
            xmm: [0; 16],
            mxcsr: Mxcsr::default(),
            df: false,
            x87: X87State::INIT,
            ymm_high: [0; 16],
            repeat_flags: None,
            x87_st: [[0; 10]; 8],
            x87_fip: 0,
            x87_fdp: 0,
            x87_fop: 0,
            x87_fcs: 0,
            x87_fds: 0,
            monitor: MonitorState::default(),
            rflags_system: 0,
        }
    }

    /// Arm the `MONITORX` monitor for this guest thread. The word is read once
    /// at arm time; `MWAITX` compares it with the word it is about to park on.
    pub(crate) fn arm_monitor(&mut self, address: u64, value: u32) {
        self.monitor = MonitorState {
            address,
            value,
            armed: true,
        };
    }

    /// Consume the monitor, if armed: `MONITORX`/`MWAITX` are one-shot, and a
    /// second `MWAITX` without a new `MONITORX` must not wait on the old word.
    pub(crate) fn take_monitor(&mut self) -> Option<(u64, u32)> {
        let armed = self.monitor.armed;
        self.monitor.armed = false;
        armed.then_some((self.monitor.address, self.monitor.value))
    }

    /// Scratch image for the checked extended-state model. CpuState remains
    /// the authoritative live register bank for both execution engines.
    pub(crate) fn extended_state(&self) -> xstate::ExtendedState {
        xstate::ExtendedState {
            x87: self.x87,
            st: self.x87_st,
            fip: self.x87_fip,
            fdp: self.x87_fdp,
            fop: self.x87_fop,
            fcs: self.x87_fcs,
            fds: self.x87_fds,
            xmm: self.xmm,
            ymm_high: self.ymm_high,
            mxcsr: self.mxcsr,
        }
    }

    /// Commit a fully validated scratch image without touching integer state.
    pub(crate) fn restore_extended_state(&mut self, state: xstate::ExtendedState) {
        self.x87 = state.x87;
        self.x87_st = state.st;
        self.x87_fip = state.fip;
        self.x87_fdp = state.fdp;
        self.x87_fop = state.fop;
        self.x87_fcs = state.fcs;
        self.x87_fds = state.fds;
        self.xmm = state.xmm;
        self.ymm_high = state.ymm_high;
        self.mxcsr = state.mxcsr;
    }

    pub fn get(&self, reg: Register) -> u64 {
        self.gpr[reg as usize]
    }

    pub fn set(&mut self, reg: Register, val: u64) {
        self.gpr[reg as usize] = val;
    }
}

/// CPUID leaf 1, EDX: the time-stamp counter and RDTSC.
pub const CPUID_TSC: u32 = 1 << 4;
/// CPUID leaf 1, EDX: CMPXCHG8B.
pub const CPUID_CX8: u32 = 1 << 8;
/// CPUID leaf 1, EDX: CMOVcc.
pub const CPUID_CMOV: u32 = 1 << 15;
/// CPUID leaf 1, ECX: CMPXCHG16B.
pub const CPUID_CMPXCHG16B: u32 = 1 << 13;
/// CPUID leaf 1, ECX: MOVBE big-endian memory loads and stores.
pub const CPUID_MOVBE: u32 = 1 << 22;
/// CPUID leaf 1, ECX: POPCNT.
pub const CPUID_POPCNT: u32 = 1 << 23;
/// CPUID leaf 7, EBX: BMI1.
pub const CPUID_BMI1: u32 = 1 << 3;
/// CPUID leaf 7, EBX: BMI2.
pub const CPUID_BMI2: u32 = 1 << 8;
/// CPUID leaf 0x8000_0001, ECX: LAHF and SAHF in 64-bit mode.
pub const CPUID_LAHF_SAHF: u32 = 1;
/// CPUID leaf 0x8000_0001, ECX: LZCNT.
pub const CPUID_LZCNT: u32 = 1 << 5;
/// CPUID leaf 0x8000_0001, EDX: RDTSCP and its IA32_TSC_AUX result.
pub const CPUID_RDTSCP: u32 = 1 << 27;
/// CPUID leaf 0x8000_0001, EDX: 64-bit mode.
pub const CPUID_LONG_MODE: u32 = 1 << 29;

/// What the guest's CPUID returns in EAX, EBX, ECX and EDX.
///
/// The fixed guest profile is independent of host CPU features. Instruction
/// execution uses the baseline profile; optional profiles are not selected here.
pub fn cpuid(leaf: u32, subleaf: u32) -> [u32; 4] {
    capabilities::GuestCapabilities::baseline().cpuid(leaf, subleaf)
}

/// Termination reason for guest execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitReason {
    Halt,
    Syscall(u64),
    StepLimitExceeded,
    JitCacheExhausted,
    /// A persistent DBT cache entry failed identity, integrity, source or
    /// portability validation. It is never retried as a cold translation.
    PersistentCacheRejected,
    MemoryFault(MemoryError),
    IllegalInstruction(u8),
    StackUnderflow,
    /// Division by zero or a quotient too large for its destination (#DE).
    DivideError,
    /// A non-canonical data address, misaligned 16-byte operand or reserved MXCSR bit (#GP).
    GeneralProtection,
    /// An unmasked SSE floating-point exception (#XM); MXCSR holds its flags.
    SimdException,
    /// A host service changed a register the Win64 ABI requires it to preserve.
    ServiceAbiViolation,
    /// The guest ended its own process with this exit status. Only the guest
    /// stops; the host keeps running.
    ProcessExit(u32),
    /// A service has to wait; the same call runs again later.
    GuestBlocked,
    /// A service completed and asked the scheduler for a turn.
    GuestYield,
    /// The running guest thread ended itself.
    GuestThreadExited,
    /// Guest code returned to the sentinel the host placed under a TLS
    /// callback or a thread's start routine. RIP is left on the sentinel.
    CallbackReturned,
    /// Exception dispatch or unwinding stopped: malformed or unknown unwind
    /// data, an invalid handler disposition, a target frame that is not on
    /// the stack, or a request the dispatcher does not model.
    InvalidUnwind,
}

impl fmt::Display for ExitReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Halt => write!(f, "guest executed HLT"),
            Self::Syscall(nr) => write!(f, "guest executed SYSCALL ({nr})"),
            Self::StepLimitExceeded => write!(f, "execution step budget exhausted"),
            Self::JitCacheExhausted => write!(f, "native JIT code cache exhausted"),
            Self::PersistentCacheRejected => write!(f, "persistent DBT cache entry rejected"),
            Self::MemoryFault(e) => write!(f, "memory fault: {e}"),
            Self::IllegalInstruction(op) => write!(f, "illegal or unsupported opcode: 0x{op:02x}"),
            Self::StackUnderflow => write!(f, "stack underflow"),
            Self::DivideError => write!(f, "guest divide error"),
            Self::GeneralProtection => write!(f, "guest general-protection fault"),
            Self::SimdException => write!(f, "guest SIMD floating-point exception"),
            Self::ProcessExit(status) => write!(f, "guest process exited with status {status}"),
            Self::CallbackReturned => write!(f, "guest callback returned to the host"),
            Self::InvalidUnwind => write!(f, "guest exception dispatch or unwind failed"),
            Self::ServiceAbiViolation => {
                write!(f, "host service changed a nonvolatile guest register")
            }
            Self::GuestBlocked => write!(f, "guest thread is waiting"),
            Self::GuestYield => write!(f, "guest thread gave up its turn"),
            Self::GuestThreadExited => write!(f, "guest thread exited"),
        }
    }
}

impl std::error::Error for ExitReason {}

#[cfg(test)]
mod layout_tests {
    use super::{CpuState, RFlags, Register, X87State};

    /// Intel SDM Vol. 2A, "FINIT/FNINIT", Operation.
    #[test]
    fn a_new_guest_starts_with_the_x87_words_fninit_sets() {
        let init = X87State {
            control: 0x037F,
            status: 0,
            tag: 0xFFFF,
        };
        assert_eq!(X87State::INIT, init);
        assert_eq!(X87State::default(), init);
        assert_eq!(CpuState::default().x87, init);
        assert_eq!(CpuState::new(0x1000, 0x2000).x87, init);
    }

    /// The native translator addresses guest registers and RIP by raw byte
    /// offset. Keep these assertions next to the struct so a layout change
    /// cannot silently corrupt translated blocks.
    #[test]
    fn native_translator_offsets_match_repr_c_layout() {
        assert_eq!(std::mem::offset_of!(CpuState, gpr), 0);
        assert_eq!(std::mem::offset_of!(CpuState, rip), 16 * 8);
        assert_eq!(std::mem::offset_of!(CpuState, flags), 16 * 8 + 8);
        assert_eq!(std::mem::offset_of!(CpuState, gs_base), 16 * 8 + 8 + 8);
        assert_eq!(std::mem::offset_of!(CpuState, fs_base), 16 * 8 + 8 + 8 + 8);
        assert_eq!(std::mem::size_of::<RFlags>(), 6);
        assert_eq!(std::mem::offset_of!(RFlags, cf), 0);
        assert_eq!(std::mem::offset_of!(RFlags, zf), 1);
        assert_eq!(std::mem::offset_of!(RFlags, sf), 2);
        assert_eq!(std::mem::offset_of!(RFlags, of), 3);
        assert_eq!(std::mem::offset_of!(RFlags, pf), 4);
        assert_eq!(std::mem::offset_of!(RFlags, af), 5);
        assert_eq!(std::mem::offset_of!(CpuState, xmm), 160);
        assert_eq!(std::mem::offset_of!(CpuState, mxcsr), 160 + 16 * 16);

        let cpu = CpuState::default();
        let base = std::ptr::addr_of!(cpu) as usize;
        for reg in [Register::Rax, Register::Rsp, Register::R15] {
            assert_eq!(
                base + (reg as usize) * 8,
                std::ptr::addr_of!(cpu.gpr[reg as usize]) as usize
            );
        }
        assert_eq!(base + 16 * 8, std::ptr::addr_of!(cpu.rip) as usize);
        assert_eq!(base + 16 * 8 + 8, std::ptr::addr_of!(cpu.flags) as usize);
    }
}

#[cfg(test)]
mod prefix_tests {
    use super::{CpuState, ExitReason, Interpreter, Register};
    use crate::memory::{GuestMemory, MemoryPermissions};

    const CODE_BASE: u64 = 0x1000;
    const CODE_SIZE: usize = 0x1000;
    const STACK_BASE: u64 = 0x8000_0000;
    const STACK_SIZE: usize = 0x10000;
    const FS_BASE: u64 = 0x9000;
    const GS_BASE: u64 = 0xA000;

    /// A guest memory image with executable code, a stack and distinct FS and
    /// GS bases.
    fn memory_with_code(code: &[u8]) -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                CODE_BASE,
                CODE_SIZE,
                MemoryPermissions::READ_WRITE_EXECUTE,
                code,
            )
            .expect("code region");
        memory
            .map_region(STACK_BASE, STACK_SIZE, MemoryPermissions::READ_WRITE)
            .expect("stack region");
        // The segment bases are distinct so a swapped prefix is visible.
        memory
            .map_region(FS_BASE, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("fs region");
        memory
            .map_region(GS_BASE, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("gs region");
        memory
    }

    /// Run `code` on the interpreter and return the final state and exit reason.
    fn run(code: &[u8]) -> (CpuState, ExitReason) {
        let mut memory = memory_with_code(code);
        let cpu = CpuState::new(CODE_BASE, STACK_BASE + 0x8000);
        let mut interp = Interpreter::new(cpu, &mut memory, 64);
        let result = interp.run();
        (result.final_state, result.exit_reason)
    }

    /// `mov r8, imm64`: 49 B8 <imm64>.
    fn mov_r8_imm64(value: u64) -> Vec<u8> {
        let mut code = vec![0x49, 0xB8];
        code.extend_from_slice(&value.to_le_bytes());
        code
    }

    /// `mov rbx, imm64`: 48 BB <imm64>.
    fn mov_rbx_imm64(value: u64) -> Vec<u8> {
        let mut code = vec![0x48, 0xBB];
        code.extend_from_slice(&value.to_le_bytes());
        code
    }

    /// `mov rax, imm64`: 48 B8 <imm64>.
    fn mov_rax_imm64(value: u64) -> Vec<u8> {
        let mut code = vec![0x48, 0xB8];
        code.extend_from_slice(&value.to_le_bytes());
        code
    }

    /// REX.B extends the ModRM `rm` field, so `rm=0` selects r8.
    ///
    /// Encoding 49 89 D8 is `mov r8, rbx`.
    #[test]
    fn rex_b_extends_the_rm_field_to_r8() {
        let mut code = mov_rbx_imm64(0x1122_3344_5566_7788);
        code.extend_from_slice(&[0x49, 0x89, 0xD8]); // mov r8, rbx
        code.push(0xF4); // hlt

        let (state, reason) = run(&code);
        assert_eq!(reason, ExitReason::Halt);
        assert_eq!(state.get(Register::Rbx), 0x1122_3344_5566_7788);
        assert_eq!(state.get(Register::R8), 0x1122_3344_5566_7788);
        // No prefix in this encoding selects r9.
        assert_eq!(state.get(Register::R9), 0);
    }

    /// REX.R extends the ModRM `reg` field, so `reg=0` selects r8.
    ///
    /// Encoding 4C 89 C3 is `mov rbx, r8`.
    #[test]
    fn rex_r_extends_the_reg_field_to_r8() {
        let mut code = mov_r8_imm64(0x1122_3344_5566_7788);
        code.extend_from_slice(&[0x4C, 0x89, 0xC3]); // mov rbx, r8
        code.push(0xF4); // hlt

        let (state, reason) = run(&code);
        assert_eq!(reason, ExitReason::Halt);
        assert_eq!(state.get(Register::R8), 0x1122_3344_5566_7788);
        assert_eq!(state.get(Register::Rbx), 0x1122_3344_5566_7788);
        // No prefix in this encoding selects r9.
        assert_eq!(state.get(Register::R9), 0);
    }

    /// REX.R and REX.B extend independent fields, so the destination r9 and
    /// the source r12 are chosen by different prefix bits.
    ///
    /// Encoding 4D 89 E1 is `mov r9, r12`.
    #[test]
    fn rex_r_and_rex_b_extend_independent_fields() {
        let mut code = mov_r8_imm64(0x1122_3344_5566_7788);
        code.extend_from_slice(&[0x4D, 0x89, 0xE1]); // mov r9, r12
        code.push(0xF4); // hlt

        let (state, reason) = run(&code);
        assert_eq!(reason, ExitReason::Halt);
        // r9 receives r12, which is zero here, and not the value in r8.
        assert_eq!(state.get(Register::R9), 0);
        assert_eq!(state.get(Register::R12), 0);
        assert_eq!(state.get(Register::R8), 0x1122_3344_5566_7788);
    }

    /// Without REX.W the move is 32-bit wide, so the destination keeps only the
    /// low half of the source and its upper half is cleared.
    ///
    /// Encoding 89 D8 is `mov eax, ebx`.
    #[test]
    fn a_move_without_rex_w_is_32_bit_wide() {
        let mut code = mov_rbx_imm64(0x1122_3344_5566_7788);
        code.extend_from_slice(&[0x89, 0xD8]); // mov eax, ebx
        code.push(0xF4); // hlt

        let (state, reason) = run(&code);
        assert_eq!(reason, ExitReason::Halt);
        // Only the low 32 bits of ebx survive, and rax's upper half is cleared.
        assert_eq!(state.get(Register::Rax), 0x5566_7788);
        assert_eq!(state.get(Register::Rbx), 0x1122_3344_5566_7788);
    }

    /// The FS segment override adds the FS base to the effective address.
    ///
    /// Encoding 64 48 89 04 25 08 00 00 00 is `mov fs:[0x8], rax`.
    #[test]
    fn the_fs_prefix_adds_the_fs_base() {
        let mut code = mov_rax_imm64(0x1122_3344_5566_7788);
        code.extend_from_slice(&[0x64, 0x48, 0x89, 0x04, 0x25, 0x08, 0x00, 0x00, 0x00]);
        code.push(0xF4); // hlt

        let mut memory = memory_with_code(&code);
        let mut cpu = CpuState::new(CODE_BASE, STACK_BASE + 0x8000);
        cpu.fs_base = FS_BASE;
        cpu.gs_base = GS_BASE;
        let mut interp = Interpreter::new(cpu, &mut memory, 64);
        let result = interp.run();
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(
            memory.read_u64(FS_BASE + 0x8).expect("fs read"),
            0x1122_3344_5566_7788
        );
        // The GS base is untouched: the GS-prefixed store did not happen.
        assert_eq!(memory.read_u64(GS_BASE + 0x8).expect("gs read"), 0);
    }
}

#[cfg(test)]
mod guest_int3_tests {
    use super::{
        CpuState, ExitReason, GuestInt3Observation, Interpreter, guest_int3_log_line,
        guest_int3_sightings_for_test, observe_guest_int3,
    };
    use crate::memory::{GuestMemory, MemoryPermissions};

    // Distinct code bases and TEBs from every other test module: the
    // sighting registry is process-global and keyed by (RIP, TEB), so
    // unique keys keep these assertions independent of parallel tests.
    const CODE_BASE: u64 = 0x1_0000;
    const PAD_BASE: u64 = 0x2_0000;
    const TEB_A: u64 = 0x7E57_1001;
    const TEB_B: u64 = 0x7E57_1002;
    const TEB_PAD: u64 = 0x7E57_2001;
    const TEB_PAD_RET: u64 = 0x7E57_2002;

    fn memory_with(base: u64, writes: &[(u64, &[u8])]) -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(base, 0x2000, MemoryPermissions::READ_WRITE_EXECUTE)
            .expect("code region");
        for &(address, bytes) in writes {
            memory.write_bytes(address, bytes).expect("code bytes");
        }
        memory
    }

    fn cpu_at(rip: u64, teb: u64) -> CpuState {
        let mut cpu = CpuState::new(rip, 0x8000_0000);
        cpu.gs_base = teb;
        cpu
    }

    #[test]
    fn non_padding_int3_logs_once_per_rip_and_thread() {
        // A lone 0xCC between NOPs, not in a run ending on a 16-byte
        // boundary: the deliberate-tripwire shape.
        let rip = CODE_BASE + 0x101;
        let memory = memory_with(
            CODE_BASE,
            &[(rip - 1, &[0x90]), (rip, &[0xCC]), (rip + 1, &[0x90])],
        );
        let cpu = cpu_at(rip, TEB_A);

        let line = guest_int3_log_line(&cpu, &memory);
        assert!(line.contains("[guest-int3]"), "{line}");
        assert!(line.contains("rip=0x10101"), "{line}");
        assert!(line.contains("thread=0x7e571001"), "{line}");
        assert!(line.contains("teb=0x7e571001"), "{line}");

        assert_eq!(
            observe_guest_int3(&cpu, &memory),
            GuestInt3Observation::Logged
        );
        assert_eq!(guest_int3_sightings_for_test(rip, TEB_A), Some(1));

        // Repeat hits on the same RIP/thread are counted, not re-logged.
        assert_eq!(
            observe_guest_int3(&cpu, &memory),
            GuestInt3Observation::SuppressedDuplicate
        );
        assert_eq!(guest_int3_sightings_for_test(rip, TEB_A), Some(2));

        // The same RIP on another guest thread logs separately.
        let other = cpu_at(rip, TEB_B);
        assert_eq!(
            observe_guest_int3(&other, &memory),
            GuestInt3Observation::Logged
        );
        assert_eq!(guest_int3_sightings_for_test(rip, TEB_B), Some(1));

        // A non-int3 RIP records nothing.
        let nop = cpu_at(rip - 1, TEB_A);
        assert_eq!(
            observe_guest_int3(&nop, &memory),
            GuestInt3Observation::NotInt3
        );
        assert_eq!(guest_int3_sightings_for_test(rip - 1, TEB_A), None);
    }

    #[test]
    fn alignment_padding_int3_runs_are_not_logged() {
        // Three 0xCC bytes ending exactly at the next 16-byte boundary.
        let rip = PAD_BASE + 0xFFD;
        let memory = memory_with(
            PAD_BASE,
            &[
                (rip, &[0xCC, 0xCC, 0xCC]),
                // One 0xCC completing a boundary directly after a ret.
                (PAD_BASE + 0xF0E, &[0xC3]),
                (PAD_BASE + 0xF0F, &[0xCC]),
            ],
        );
        let cpu = cpu_at(rip, TEB_PAD);
        assert_eq!(
            observe_guest_int3(&cpu, &memory),
            GuestInt3Observation::SuppressedPadding
        );
        assert_eq!(
            observe_guest_int3(&cpu, &memory),
            GuestInt3Observation::SuppressedPadding
        );
        assert_eq!(guest_int3_sightings_for_test(rip, TEB_PAD), None);

        let after_ret = cpu_at(PAD_BASE + 0xF0F, TEB_PAD_RET);
        assert_eq!(
            observe_guest_int3(&after_ret, &memory),
            GuestInt3Observation::SuppressedPadding
        );
        assert_eq!(
            guest_int3_sightings_for_test(PAD_BASE + 0xF0F, TEB_PAD_RET),
            None
        );
    }

    #[test]
    fn xmem_hook_pool_exhaustion_shape_is_named_in_the_int3_line() {
        // VIctory-xmem #66 register shape at its allocator int3: end in
        // rax, base in rdx, 15 MiB request in rdi, attrs in rsi.
        let rip = CODE_BASE + 0x301;
        let memory = memory_with(CODE_BASE, &[(rip, &[0xCC])]);
        let mut cpu = cpu_at(rip, TEB_A);
        cpu.set(super::Register::Rax, 0x126a_10000);
        cpu.set(super::Register::Rdx, 0x1266_d0000);
        cpu.set(super::Register::Rdi, 0xf00000);
        cpu.set(super::Register::Rsi, 0x3080_8000);
        let line = guest_int3_log_line(&cpu, &memory);
        assert!(line.contains("xmem_hint=pool-exhausted"), "{line}");
        assert!(line.contains("remaining=0x340000"), "{line}");
        assert!(line.contains("requested=0xf00000"), "{line}");
        assert!(line.contains("attrs=0x30808000"), "{line}");
        assert!(
            line.contains("action=fault-at-int3-not-stepped-over"),
            "{line}"
        );

        // A request that fits the remaining pool is not named.
        cpu.set(super::Register::Rdi, 0x1000);
        let line = guest_int3_log_line(&cpu, &memory);
        assert!(!line.contains("xmem_hint"), "{line}");
    }

    #[test]
    fn interpreter_faults_at_int3_without_stepping_past_it() {
        // `int3; hlt`: the interpreter must stop on the int3 (so exception
        // dispatch / the scheduler sees the tripwire), with the sampled
        // sighting recorded exactly once and RIP unmoved.
        let rip = CODE_BASE + 0x201;
        let teb = 0x7E57_1003;
        let mut memory = memory_with(CODE_BASE, &[(rip, &[0xCC, 0xF4])]);
        let mut interp = Interpreter::new(cpu_at(rip, teb), &mut memory, 8);
        let result = interp.run();
        assert_eq!(result.exit_reason, ExitReason::IllegalInstruction(0xCC));
        assert_eq!(result.instructions_executed, 0);
        assert_eq!(result.final_state.rip, rip);
        assert_eq!(guest_int3_sightings_for_test(rip, teb), Some(1));
    }
}

#[cfg(test)]
mod guest_null_dispatch_tests {
    use super::{
        CpuState, ExitReason, GuestNullDispatchObservation, Interpreter, Register,
        guest_null_dispatch_sightings_for_test, observe_guest_null_dispatch,
    };
    use crate::memory::{GuestMemory, MemoryError, MemoryPermissions};

    // Distinct code base / TEBs from every other test module: the sighting
    // registry is process-global and keyed by (dispatch RIP, TEB, op).
    const CODE_BASE: u64 = 0x5_0000;
    const STACK_BASE: u64 = 0x8000_0000;
    const STACK_TOP: u64 = STACK_BASE + 0x8000;
    const TEB: u64 = 0x7E57_3001;
    const TEB_MAPPED: u64 = 0x7E57_3002;

    fn memory_with(base: u64, writes: &[(u64, &[u8])]) -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(base, 0x2000, MemoryPermissions::READ_WRITE_EXECUTE)
            .expect("code region");
        memory
            .map_region(STACK_BASE, 0x10000, MemoryPermissions::READ_WRITE)
            .expect("stack region");
        for &(address, bytes) in writes {
            memory.write_bytes(address, bytes).expect("code bytes");
        }
        memory
    }

    fn cpu_at(rip: u64, teb: u64) -> CpuState {
        let mut cpu = CpuState::new(rip, STACK_TOP);
        cpu.gs_base = teb;
        cpu
    }

    #[test]
    fn call_and_jmp_through_a_zero_target_are_refused_at_the_call_site() {
        // `call rax` (FF D0) with rax == 0: the #120 zeroed-vtable shape.
        let call_rip = CODE_BASE + 0x301;
        let mut memory = memory_with(CODE_BASE, &[(call_rip, &[0xFF, 0xD0, 0xF4])]);
        let mut interp = Interpreter::new(cpu_at(call_rip, TEB), &mut memory, 8);
        let result = interp.run();
        assert_eq!(
            result.exit_reason,
            ExitReason::MemoryFault(MemoryError::UnmappedAddress(0))
        );
        assert_eq!(result.final_state.rip, 0);
        assert_eq!(result.instructions_executed, 0);
        // The pushed return address is intact for exception dispatch, as
        // it would be after the fetch fault at 0 on the next step.
        assert_eq!(result.final_state.get(Register::Rsp), STACK_TOP - 8);
        assert_eq!(
            memory
                .read_u64(STACK_TOP - 8)
                .expect("pushed return address"),
            call_rip + 2
        );
        assert_eq!(
            guest_null_dispatch_sightings_for_test(call_rip, TEB, 0),
            Some(1)
        );

        // Repeat hits are still refused, counted but not re-logged.
        let mut interp = Interpreter::new(cpu_at(call_rip, TEB), &mut memory, 8);
        assert!(matches!(
            interp.run().exit_reason,
            ExitReason::MemoryFault(MemoryError::UnmappedAddress(0))
        ));
        assert_eq!(
            guest_null_dispatch_sightings_for_test(call_rip, TEB, 0),
            Some(2)
        );

        // `jmp rax` (FF E0) through 0 is refused the same way, logged
        // under its own op tag at its own call site.
        let jmp_rip = CODE_BASE + 0x501;
        memory
            .write_bytes(jmp_rip, &[0xFF, 0xE0, 0xF4])
            .expect("jmp bytes");
        let mut interp = Interpreter::new(cpu_at(jmp_rip, TEB), &mut memory, 8);
        let result = interp.run();
        assert_eq!(
            result.exit_reason,
            ExitReason::MemoryFault(MemoryError::UnmappedAddress(0))
        );
        assert_eq!(result.final_state.rip, 0);
        assert_eq!(result.final_state.get(Register::Rsp), STACK_TOP);
        assert_eq!(
            guest_null_dispatch_sightings_for_test(jmp_rip, TEB, 1),
            Some(1)
        );
    }

    #[test]
    fn non_null_and_mapped_zero_targets_are_not_refused() {
        let memory = memory_with(CODE_BASE, &[]);
        // A committed target other than 0 records nothing.
        let cpu = cpu_at(CODE_BASE + 0x401, TEB);
        assert_eq!(
            observe_guest_null_dispatch(&cpu, &memory, CODE_BASE + 0x3FF, 0, "call"),
            GuestNullDispatchObservation::NotNullDispatch
        );
        assert_eq!(
            guest_null_dispatch_sightings_for_test(CODE_BASE + 0x3FF, TEB, 0),
            None
        );

        // A deliberately mapped, fetchable page 0 is a legal target:
        // dispatch to 0 there must not be refused or recorded.
        let mut mapped_zero = GuestMemory::new();
        mapped_zero
            .map_region_with_data(0, 0x1000, MemoryPermissions::READ_WRITE_EXECUTE, &[0xF4])
            .expect("page zero");
        let cpu = cpu_at(0, TEB_MAPPED);
        assert_eq!(
            observe_guest_null_dispatch(&cpu, &mapped_zero, CODE_BASE + 0x401, 0, "call"),
            GuestNullDispatchObservation::NotNullDispatch
        );
        assert_eq!(
            guest_null_dispatch_sightings_for_test(CODE_BASE + 0x401, TEB_MAPPED, 0),
            None
        );
    }
}

/// Result returned after running guest execution.
#[derive(Debug)]
pub struct ExecutionResult {
    pub instructions_executed: usize,
    pub final_state: CpuState,
    pub exit_reason: ExitReason,
}

/// `tex_bink_writeback_frame_planes` intercept (feasibility slice).
///
/// Mechanism chosen: an **entry-armed, return-address watch in the
/// interpreter step** (`Interpreter::step`), not a detour. When RIP reaches
/// the guest function and the 7 trap bytes at its entry match, the watch
/// records the return address from `[rsp]` and the first argument (`rcx`,
/// the player pointer, per the Win64 ABI assumption below). When RIP later
/// reaches that return address with the stack restored to entry `rsp + 8`
/// — i.e. the original guest function has already returned, mirroring the
/// larp detour's "original first" ordering — the watch snapshots the
/// player's present planes from guest memory and queues their spans.
///
/// The same watch now also runs at DBT dispatcher block entries
/// (`DbtEngine::execute` calls [`bink_writeback_before_block`], and
/// [`bink_writeback_single_step`] forces one-instruction blocks at the
/// entry and armed-return RIPs, mirroring the predicate witness in
/// `dbt_parts/diagnostics.rs`). Only full blocks carry link stubs, so a
/// one-instruction block at the entry can never become a link target a
/// predecessor jumps into unobserved, and `ret` has no static successor
/// link, so the return lands back at the dispatcher loop top. Residual
/// limit, on the DBT path only: observation is at block entries, so an
/// entry reached by straight-line fall-through from the middle of a
/// longer block (never a call target, which starts a block) is not
/// armed. The interpreter observes every instruction, so its return
/// watch remains exact.
///
/// Layout/gates, from the larp evidence supplied with the task (every check
/// fails closed to "no spans" on an unreadable field): the only remaining
/// snapshot gate is `no_textures` (byte at +408, must be 0). The `state`
/// byte at +452 (9 = playing; bytes +453..455 are not part of the field)
/// and the current `set` u32 at +108 are diagnostics only (surfaced by
/// `bink_writeback_gate_trace`, never gatekeepers): the old `state == 9`
/// gate dropped early feeds queued before the player reached the playing
/// state, and snapshotting only the current set left the first frame of
/// each set rotation stale until the post-slice drain. Every writeback
/// return therefore now snapshots all plane sets < 3; feeding a plane is
/// idempotent, so planes from non-current sets are safe to feed/bump
/// early. Plane descriptors live in sets based at player +112, stride 80
/// per set and 16 per plane (hence 5 slots per set; slots beyond the real
/// plane count are filtered by the same nonzero predicate). A plane is
/// present iff `buffer` (u64 at descriptor +0) and `alloc` (u32 at
/// descriptor +8; the u32 pitch at +12 is not part of the presence
/// predicate) are both nonzero and the buffer is readable.
pub(crate) const BINK_WRITEBACK_RVA: u64 = 0x0532_F140;
/// Preferred image base of the observed build (VA 0x14532F140 at RVA above).
const BINK_WRITEBACK_PREFERRED_VA: u64 = 0x1453_2F140;
/// Entry bytes of the observed build: `push rsi; push rdi; push rbx; sub rsp, 0x20`.
const BINK_WRITEBACK_TRAP: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20];
const BINK_PLAYER_SET_OFFSET: u64 = 108;
const BINK_PLAYER_SETS_OFFSET: u64 = 112;
const BINK_PLAYER_NO_TEXTURES_OFFSET: u64 = 408;
const BINK_PLAYER_STATE_OFFSET: u64 = 452;
const BINK_SET_STRIDE: u64 = 80;
const BINK_PLANE_STRIDE: u64 = 16;
const BINK_PLANES_PER_SET: u64 = BINK_SET_STRIDE / BINK_PLANE_STRIDE;
/// Bounded pending-return stack per host thread (recursion/nesting guard).
const BINK_MAX_PENDING: usize = 16;
/// Bounded queued-span backlog; oldest span is dropped past this (the
/// sampled-content hash remains the freshness fallback for dropped spans).
const BINK_MAX_QUEUED_SPANS: usize = 1024;

/// One present Bink frame plane found by [`snapshot_bink_writeback_planes`].
/// `len` is a 1-byte probe span: the 16-byte plane descriptor carries only
/// the buffer/allocation pointers, not the plane extent, so the true byte
/// length is unknown. A 1-byte span at the buffer start is sufficient for
/// [`crate::graphics::GraphicsContext::note_guest_write`] epoch-bump
/// overlap when a resource's guest backing is the plane buffer itself
/// (the known Bink shape), and no larger extent is claimed.
///
/// `pitch` (descriptor +12) and `plane` (slot index within the set: the
/// fixture's assumed Y, cR, cB, A, unknown order) ride along purely as
/// diagnostics for the drain's `feed_bink_plane` entry trace: pitch is
/// the first-run discriminator between a full-width plane (luma or an
/// RGBA row), a half-width chroma plane, and an unfilled descriptor
/// (pitch 0). Neither feeds any admission gate — presence stays
/// buffer+alloc nonzero, exactly as before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BinkPlaneSpan {
    pub address: u64,
    pub len: u64,
    pub pitch: u32,
    pub plane: u64,
}

/// An armed entry awaiting its return.
struct BinkPending {
    teb: u64,
    player: u64,
    return_address: u64,
    entry_rsp: u64,
}

std::thread_local! {
    /// Armed entries on this host thread. Thread-local (rather than an
    /// `Interpreter` field) because the scheduler builds a fresh
    /// `Interpreter` per slice; keyed by guest TEB + return address +
    /// restored stack pointer so a watch survives slice boundaries on the
    /// same host thread and cannot fire for another guest thread.
    static BINK_WRITEBACK_PENDING: std::cell::RefCell<Vec<BinkPending>> =
        std::cell::RefCell::new(Vec::new());
    /// Mirror of `!BINK_WRITEBACK_PENDING.is_empty()`, maintained on
    /// every push/remove below, so the per-instruction return watch
    /// can skip the thread-local borrow and pending scan entirely
    /// while no call is in flight (the common case when the watch
    /// is enabled). Exact: it is set from the vec length at both
    /// mutation sites and read only on this thread.
    static BINK_WRITEBACK_PENDING_NONEMPTY: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// Present-plane spans awaiting a graphics drain (see
    /// [`apply_bink_writeback_spans`]); filled only at the return watch.
    static BINK_WRITEBACK_SPANS: std::cell::RefCell<std::collections::VecDeque<BinkPlaneSpan>> =
        std::cell::RefCell::new(std::collections::VecDeque::new());
}

static BINK_WATCH_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static BINK_WATCH_PROBED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Env semantics for the watch gate: on by default, opt out only with
/// `XENORA_BINK_WRITEBACK_WATCH=0`. Any other value (including empty) and
/// an unset variable keep the watch on.
fn bink_writeback_watch_enabled_value(value: Option<&std::ffi::OsStr>) -> bool {
    value != Some(std::ffi::OsStr::new("0"))
}

/// The intercept is on by default; `XENORA_BINK_WRITEBACK_WATCH=0` is the
/// documented opt-out (see [`bink_writeback_watch_enabled_value`]). The
/// steady-state per-instruction check is one atomic load once the probe
/// has latched enabled; the opt-out state re-reads the latched probe.
pub(crate) fn bink_writeback_watch_enabled() -> bool {
    if BINK_WATCH_ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    // Opted-out steady state: one atomic load plus the latched probe
    // (the previous form re-loaded the atomic a second time here).
    let probed = *BINK_WATCH_PROBED.get_or_init(|| {
        bink_writeback_watch_enabled_value(
            std::env::var_os("XENORA_BINK_WRITEBACK_WATCH").as_deref(),
        )
    });
    if probed {
        BINK_WATCH_ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    probed
}

#[cfg(test)]
pub(crate) fn force_bink_writeback_watch_enabled_for_test() {
    BINK_WATCH_ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Research override: `XENORA_FORCE_INTRO_SPLASH=1` clears this title
/// build's "skip introductory splash" byte immediately before the
/// guest's own splash driver runs.
///
/// Static trace of the title: the driver at RVA `0x81b270` calls the
/// predicate at RVA `0x1c1ace0`, which is a bare load of the byte at
/// RVA `0x684841e`; a nonzero answer jumps past the splash create call
/// (`0x2258cc0`) and the surrounding setup. The byte is initialized to
/// `1` in the image and is recomputed to `1` by the boot updater at
/// RVA `0x2236c90` from a service-registry query that answers "absent"
/// on this load, so the guest never runs its splash path. Writing `0`
/// at the driver's block entry makes the driver's own predicate read
/// `0` and take the create branch; no code is patched and nothing else
/// is forced. Off by default; the environment read is latched once
/// (`intro_splash_force_armed`) and the disabled cost per block entry
/// is one `OnceLock` read.
/// `XENORA_FORCE_INTRO_SPLASH=1` gate, latched once. The DBT block-entry
/// hook checks this before calling [`force_intro_splash_before_block`],
/// so splash forcing no longer depends on the splash driver RIP also
/// being present in the diagnostic `XENORA_WATCH_RIPS` list (when the
/// list was emptied for the fast cycle, forcing silently stopped and
/// the guest took its skip branch: black window, no splash draws).
pub(crate) fn intro_splash_force_armed() -> bool {
    static ARMED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ARMED.get_or_init(|| {
        matches!(
            std::env::var_os("XENORA_FORCE_INTRO_SPLASH")
                .as_deref()
                .and_then(|value| value.to_str()),
            Some("1") | Some("true")
        )
    })
}

pub(crate) fn force_intro_splash_before_block(memory: &mut GuestMemory, rip: u64) {
    if !intro_splash_force_armed() {
        return;
    }
    let Some(image) = memory.main_image else {
        return;
    };
    if rip != image.base.saturating_add(INTRO_SPLASH_DRIVER_RVA) {
        return;
    }
    let skip = image.base.saturating_add(INTRO_SPLASH_SKIP_RVA);
    if memory.read_u8(skip).ok() != Some(1) {
        return;
    }
    if memory.write_bytes(skip, &[0]).is_ok() {
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            eprintln!(
                "[phoenix-cix] intro splash forced: cleared skip byte at {skip:#x} before the splash driver at {rip:#x} (XENORA_FORCE_INTRO_SPLASH=1)"
            );
        }
    }
}

/// Runtime VA (image-relative) of the splash driver, and image-relative
/// address of the byte its predicate reads (see
/// [`force_intro_splash_before_block`]).
const INTRO_SPLASH_DRIVER_RVA: u64 = 0x81b270;
const INTRO_SPLASH_SKIP_RVA: u64 = 0x684841e;

/// Opt-in A/B diagnostic: `XENORA_FORCE_FREE_LOCK=<hex image RVA>` writes the
/// free word (`0xffffffff00000000`) once to the 64-bit lock at
/// `main_image.base + RVA` when it first observes that lock held.
///
/// The address used in the 2026-12-19 investigation is RVA `0x78f5e00`, the
/// base of the guest's global mapping lock. That word packs the owner thread
/// id in the high dword and a recursive hold count in the low dword (the
/// acquire at RVA `0x4b40`, the unlock at RVA `0x4d9dab0`). The experiment
/// exists only to answer whether that lock is what wedges the boot: freeing it
/// abandons the owner's critical section, so concurrent access to what it
/// protects is possible and a later guest fault is an expected outcome of the
/// experiment, never of a normal run. It is never a fix and stays off by
/// default; the disabled cost per block entry is one latched bool.
pub(crate) fn force_free_lock_armed() -> bool {
    static ARMED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ARMED.get_or_init(|| std::env::var_os("XENORA_FORCE_FREE_LOCK").is_some())
}

pub(crate) fn force_free_lock_before_block(memory: &mut GuestMemory) {
    if !force_free_lock_armed() {
        return;
    }
    static RVA: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    let rva = *RVA.get_or_init(|| {
        std::env::var("XENORA_FORCE_FREE_LOCK")
            .ok()
            .and_then(|value| u64::from_str_radix(value.trim().trim_start_matches("0x"), 16).ok())
    });
    let Some(rva) = rva else {
        return;
    };
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if DONE.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let Some(image) = memory.main_image else {
        return;
    };
    if image.size != 0 && rva >= u64::from(image.size) {
        return;
    }
    let Some(addr) = image.base.checked_add(rva) else {
        return;
    };
    let Ok(word) = memory.read_u64(addr) else {
        return;
    };
    // Free is owner -1 with a zero hold count; anything else is held (or
    // mid-handoff), which is the state worth breaking.
    if word == 0 || word == 0xffff_ffff_0000_0000 {
        return;
    }
    if memory.write_u64(addr, 0xffff_ffff_0000_0000).is_ok() {
        DONE.store(true, std::sync::atomic::Ordering::Relaxed);
        eprintln!(
            "[phoenix-cix] forced global lock free at {addr:#x}: word {word:#x} -> 0xffffffff00000000 (XENORA_FORCE_FREE_LOCK)"
        );
    }
}

/// Guest VA of the writeback function: main-image base + RVA when the image
/// is known (and the RVA lies inside it), else the preferred VA.
fn bink_writeback_func_va(memory: &GuestMemory) -> Option<u64> {
    if let Some(image) = memory.main_image {
        if image.size != 0 && BINK_WRITEBACK_RVA >= u64::from(image.size) {
            return None;
        }
        image.base.checked_add(BINK_WRITEBACK_RVA)
    } else {
        Some(BINK_WRITEBACK_PREFERRED_VA)
    }
}

/// Build-hash gate: the 7 entry bytes must match the observed build.
fn bink_writeback_traps_match(memory: &GuestMemory, func_va: u64) -> bool {
    let mut bytes = [0u8; BINK_WRITEBACK_TRAP.len()];
    memory.read_bytes(func_va, &mut bytes).is_ok() && bytes == BINK_WRITEBACK_TRAP
}

fn bink_read_u32(memory: &GuestMemory, player: u64, offset: u64) -> Option<u32> {
    player
        .checked_add(offset)
        .and_then(|at| memory.read_u32(at).ok())
}

fn bink_read_u8(memory: &GuestMemory, base: u64, offset: u64) -> Option<u8> {
    base.checked_add(offset).and_then(|at| {
        let mut byte = [0u8; 1];
        memory.read_bytes(at, &mut byte).ok().map(|()| byte[0])
    })
}

/// Snapshot the player's present planes across all plane sets < 3.
///
/// The only remaining gate is the `no_textures` sanity byte at +408 (must
/// be 0; an unreadable byte fails closed to no spans). The former
/// `state == 9` (playing) gate and the current-set gate are gone: the
/// state gate dropped early feeds queued before the player reached the
/// playing state, and reading only the `set` field at +108 left the
/// first frame of each set rotation stale. Feeding a plane is
/// idempotent (`feed_bink_plane` is a no-op for an already-backing plane,
/// and an epoch bump only invalidates cached samples), so queuing every
/// present plane of every set < 3 on each writeback return is safe.
///
/// Each plane descriptor (sets at +112, set stride 80, plane stride 16)
/// is read with `read_bytes`; a plane is present iff buffer (u64 at +0)
/// and alloc (u32 at +8; pitch u32 at +12 ignored) are nonzero and one
/// byte at the buffer is readable. Any unreadable plane fails closed to
/// no span for that plane only. Spans are returned set-major (set 0, 1,
/// 2), then by plane slot within the set. Read-only: guest memory and
/// register state are never modified.
pub(crate) fn snapshot_bink_writeback_planes(
    memory: &GuestMemory,
    player: u64,
) -> Vec<BinkPlaneSpan> {
    if player == 0 {
        return Vec::new();
    }
    if bink_read_u8(memory, player, BINK_PLAYER_NO_TEXTURES_OFFSET) != Some(0) {
        return Vec::new();
    }
    let Some(sets_base) = player.checked_add(BINK_PLAYER_SETS_OFFSET) else {
        return Vec::new();
    };
    let mut spans = Vec::new();
    for set in 0..3u64 {
        let Some(set_base) = sets_base.checked_add(set * BINK_SET_STRIDE) else {
            continue;
        };
        for plane in 0..BINK_PLANES_PER_SET {
            let Some(desc) = set_base.checked_add(plane * BINK_PLANE_STRIDE) else {
                continue;
            };
            let mut bytes = [0u8; 16];
            if memory.read_bytes(desc, &mut bytes).is_err() {
                continue;
            }
            let buffer = u64::from_le_bytes(bytes[0..8].try_into().expect("8 buffer bytes"));
            // Alloc is a u32 at +8; the u32 at +12 is pitch, not presence.
            let alloc = u32::from_le_bytes(bytes[8..12].try_into().expect("4 alloc bytes"));
            let pitch = u32::from_le_bytes(bytes[12..16].try_into().expect("4 pitch bytes"));
            if buffer == 0 || alloc == 0 {
                continue;
            }
            let mut probe = [0u8; 1];
            if memory.read_bytes(buffer, &mut probe).is_err() {
                continue;
            }
            spans.push(BinkPlaneSpan {
                address: buffer,
                len: 1,
                pitch,
                plane,
            });
        }
    }
    spans
}

/// Drain spans queued by the interpreter return watch. The scheduler
/// turn drain ([`drain_bink_writeback_spans`]) is the production caller;
/// tests may also take spans directly.
pub(crate) fn take_bink_writeback_spans() -> Vec<BinkPlaneSpan> {
    BINK_WRITEBACK_SPANS.with(|queue| queue.borrow_mut().drain(..).collect())
}

/// Drain every queued writeback span into `graphics`: first feed each
/// plane address to
/// [`crate::graphics::GraphicsContext::feed_bink_plane`] (which may bind
/// a tiled-size GPU-mapped texture to the plane buffer in `memory`), then
/// bump the guest-write epoch of each overlapping guest-backed resource
/// via [`apply_bink_writeback_spans`]. Returns the bumped handles. An empty
/// queue returns immediately without locking the graphics context, so
/// the per-slice call site pays one thread-local peek in the common
/// case where no watch return fired.
///
/// Off-lock analogue of the reference model's fence-offlock read
/// (the native reference port beta #1075: poll/wait/signal inspect an `Arc` snapshot
/// without holding the title lock, and fall back when summary state is
/// changing or obligations block it): this drain never blocks the
/// scheduler turn on the graphics lock. It `try_lock`s first; on
/// contention it returns empty with the spans still queued, so the
/// next slice's drain retries. The caller discards the return value
/// and already retries every slice, and the queue is bounded with the
/// sampled-content hash as the documented fallback for spans dropped
/// past the bound, so a deferred drain loses no freshness that the
/// counted-store scope or content hash would not still cover. A
/// poisoned lock proceeds via `into_inner`, as before.
///
/// Wired at the scheduler slice boundary (after
/// `with_guest_write_epochs` has published that slice's counted
/// stores): spans queued by the interpreter return watch during the
/// slice now take effect instead of expiring in the queue, which
/// covers plane writes the counted-store scope snapshot at slice
/// entry could not see (a backing bound mid-slice, or decode stores
/// landing through a window alias whose address lies outside the
/// effective-backing range the scope keyed on).
///
/// DBT-executed writeback calls queue spans too: the DBT dispatcher runs
/// the same watch at block entries ([`bink_writeback_before_block`]),
/// with one-instruction blocks forced at the entry/armed-return RIPs so
/// block linking cannot skip them (see the module note above). DBT
/// stores additionally route through the counted `GuestMemory` write
/// entries (store helpers call `guest_write_*`, which count via
/// `note_cpu_store`), so the counted-store scope and this span drain
/// are complementary freshness channels, with the sampled-content hash
/// covering anything neither can key.
pub(crate) fn bink_writeback_pending() -> bool {
    BINK_WRITEBACK_SPANS.with(|queue| !queue.borrow().is_empty())
}

pub(crate) fn drain_bink_writeback_spans(
    graphics: &std::sync::Mutex<crate::graphics::GraphicsContext>,
    memory: &GuestMemory,
) -> Vec<crate::graphics::GraphicsHandle> {
    if !bink_writeback_pending() {
        return Vec::new();
    }
    // Take the lock before draining the queue (the previous order):
    // on contention the spans stay queued for the next slice instead
    // of the scheduler turn blocking here behind a lock holder.
    let mut graphics = match graphics.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::WouldBlock) => return Vec::new(),
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
    };
    let spans = take_bink_writeback_spans();
    apply_bink_writeback_spans(&mut graphics, memory, &spans)
}

/// Drain every queued writeback span into an already-locked graphics
/// context (the PresentX/service-entry form of
/// [`drain_bink_writeback_spans`]): takes the queued spans and applies
/// them via [`apply_bink_writeback_spans`] (feed first, then epoch bump).
/// Returns the bumped handles; an empty queue returns empty without
/// touching `graphics`.
///
/// This exists because the slice-boundary drains in the scheduler only
/// run pre-slice and post-slice: spans queued by a writeback return
/// *during* a slice would otherwise leave the first present of that
/// slice stale. The PresentX service entry already holds the graphics
/// lock when it snapshots planes, so the `try_lock`-based
/// [`drain_bink_writeback_spans`] cannot be used there (it would defer
/// on its own lock). Intended call site (outside this file, not yet
/// wired): in `present_x` in
/// `crates/loader/src/services/d3d12_device/present.rs`, immediately
/// after `let Ok(mut graphics) = state.graphics.lock()` succeeds and
/// before `graphics.pump_present_fences(memory, &cells)`:
///
/// ```text
/// let _ = crate::cpu::drain_bink_writeback_spans_locked(&mut graphics, memory);
/// ```
///
/// (`memory` there is `&mut GuestMemory` and reborrows as `&GuestMemory`.)
/// Draining at that point feeds/bumps every plane queued by writeback
/// returns earlier in the same slice before the fence pump and the
/// `present_display_planes_with_memory` snapshot sample them.
// Dead until the PresentX call site above is wired (outside this file).
#[allow(dead_code)]
pub(crate) fn drain_bink_writeback_spans_locked(
    graphics: &mut crate::graphics::GraphicsContext,
    memory: &GuestMemory,
) -> Vec<crate::graphics::GraphicsHandle> {
    if !bink_writeback_pending() {
        return Vec::new();
    }
    let spans = take_bink_writeback_spans();
    apply_bink_writeback_spans(graphics, memory, &spans)
}

/// Apply queued/fresh Bink plane spans to a graphics context: each span
/// first feeds its plane address through
/// [`crate::graphics::GraphicsContext::feed_bink_plane`] against
/// `memory` (binding a not-yet-backed tiled-size GPU-mapped texture to
/// the plane buffer when the recorded shape proves it), then bumps the
/// guest-write epoch of overlapping guest-backed resources via
/// [`crate::graphics::GraphicsContext::note_guest_write`], which is what
/// invalidates sampled-texture cache entries keyed on
/// `(handle, guest_write_epoch)`. Feed runs first so a texture bound by
/// this very span still receives its epoch bump. Returns the bumped
/// handles (unordered, one entry per span-resource hit).
///
/// Limit: neither the interpreter step nor the DBT dispatcher owns a
/// `GraphicsContext` (it lives behind the services layer), so this cannot
/// be invoked synchronously at the return watch. The watch therefore
/// queues spans for the scheduler-turn drain
/// ([`drain_bink_writeback_spans`]) and, at a PresentX/service entry that
/// already holds the graphics lock,
/// [`drain_bink_writeback_spans_locked`], from both the interpreter step
/// and DBT dispatcher block entries.
pub(crate) fn apply_bink_writeback_spans(
    graphics: &mut crate::graphics::GraphicsContext,
    memory: &GuestMemory,
    spans: &[BinkPlaneSpan],
) -> Vec<crate::graphics::GraphicsHandle> {
    let mut bumped = Vec::new();
    for span in spans {
        let _ = graphics.feed_bink_plane(memory, span.address, span.pitch, span.plane);
        bumped.extend(graphics.note_guest_write(span.address, span.len));
    }
    bumped
}

/// Capped diagnostic for a writeback return that queued no planes: print
/// the snapshot fields (read-only, same offsets as
/// [`snapshot_bink_writeback_planes`]) plus the raw present-plane count
/// across all sets < 3, so a `present_planes=0` return names its failing
/// condition instead of staying blind. Only `no_textures` is a gate now;
/// `state` and `set` are printed as diagnostics (neither drops planes).
/// First eight empty returns only; never faults the guest.
fn bink_writeback_gate_trace(memory: &GuestMemory, player: u64) {
    static LOGGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 8 {
        return;
    }
    let no_textures = bink_read_u8(memory, player, BINK_PLAYER_NO_TEXTURES_OFFSET);
    let state = bink_read_u8(memory, player, BINK_PLAYER_STATE_OFFSET);
    let set = bink_read_u32(memory, player, BINK_PLAYER_SET_OFFSET);
    let raw_present_planes = {
        let sets_base = player.checked_add(BINK_PLAYER_SETS_OFFSET);
        let mut raw = 0u64;
        if let Some(sets_base) = sets_base {
            for set_index in 0..3u64 {
                let Some(set_base) = sets_base.checked_add(set_index * BINK_SET_STRIDE) else {
                    continue;
                };
                for plane in 0..BINK_PLANES_PER_SET {
                    let Some(desc) = set_base.checked_add(plane * BINK_PLANE_STRIDE) else {
                        continue;
                    };
                    let mut bytes = [0u8; 16];
                    if memory.read_bytes(desc, &mut bytes).is_err() {
                        continue;
                    }
                    let buffer =
                        u64::from_le_bytes(bytes[0..8].try_into().expect("8 buffer bytes"));
                    let alloc = u32::from_le_bytes(bytes[8..12].try_into().expect("4 alloc bytes"));
                    if buffer != 0 && alloc != 0 {
                        raw += 1;
                    }
                }
            }
        }
        raw
    };
    eprintln!(
        "[bink-writeback-gates] player={player:#x} no_textures={no_textures:?} \
         state={state:?} set={set:?} raw_present_planes={raw_present_planes}"
    );
}

/// Bink writeback watch at one instruction/block-entry boundary: arms on
/// entry (trap bytes checked, return address read from `[rsp]`, player
/// taken from `rcx`) and snapshots on arrival at the armed return address
/// with `rsp` restored to entry `rsp + 8`, i.e. strictly after the
/// original guest function returned. Never faults the guest: every read
/// is checked and a failure is a no-op. Shared by the interpreter step
/// (every instruction) and the DBT dispatcher (every block entry); the
/// caller gates on [`bink_writeback_watch_enabled`].
pub(crate) fn bink_writeback_before_block(cpu: &CpuState, memory: &GuestMemory) {
    let Some(func_va) = bink_writeback_func_va(memory) else {
        return;
    };
    let rip = cpu.rip;
    if rip == func_va {
        if !bink_writeback_traps_match(memory, func_va) {
            // The guest reached the writeback entry but the build-hash
            // trap bytes do not match, so the watch stays dormant and
            // queues nothing. Capped (first 8): this is the discriminator
            // between "writeback never called" (no entry line at all)
            // and "called but trap-gated out on this build" in a run log.
            static TRAP_MISMATCH_LOGGED: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            if TRAP_MISMATCH_LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
                eprintln!(
                    "[bink-writeback] entry-trap-mismatch rip={rip:#x} func_va={func_va:#x} player={:#x} (watch not armed)",
                    cpu.get(Register::Rcx)
                );
            }
            return;
        }
        let rsp = cpu.get(Register::Rsp);
        let Ok(return_address) = memory.read_u64(rsp) else {
            return;
        };
        if return_address == 0 {
            return;
        }
        let pending = BinkPending {
            teb: cpu.gs_base,
            player: cpu.get(Register::Rcx),
            return_address,
            entry_rsp: rsp,
        };
        eprintln!(
            "[bink-writeback] entry player={:#x} ret={return_address:#x}",
            pending.player
        );
        BINK_WRITEBACK_PENDING.with(|slot| {
            let mut pending_stack = slot.borrow_mut();
            if pending_stack.len() >= BINK_MAX_PENDING {
                pending_stack.remove(0);
            }
            pending_stack.push(pending);
        });
        BINK_WRITEBACK_PENDING_NONEMPTY.with(|flag| flag.set(true));
        return;
    }
    if !BINK_WRITEBACK_PENDING_NONEMPTY.with(std::cell::Cell::get) {
        return;
    }
    let rsp = cpu.get(Register::Rsp);
    let teb = cpu.gs_base;
    let matched = BINK_WRITEBACK_PENDING.with(|slot| {
        let mut pending_stack = slot.borrow_mut();
        let position = pending_stack.iter().rposition(|pending| {
            pending.return_address == rip
                && pending.teb == teb
                && pending.entry_rsp.checked_add(8) == Some(rsp)
        });
        let matched = position.map(|index| pending_stack.remove(index));
        BINK_WRITEBACK_PENDING_NONEMPTY.with(|flag| flag.set(!pending_stack.is_empty()));
        matched
    });
    let Some(matched) = matched else {
        return;
    };
    // Re-check the build gate at return: a self-modifying guest that
    // rewrote the entry during the call must not snapshot.
    if !bink_writeback_traps_match(memory, func_va) {
        return;
    }
    let spans = snapshot_bink_writeback_planes(memory, matched.player);
    eprintln!(
        "[bink-writeback] return player={:#x} present_planes={}",
        matched.player,
        spans.len()
    );
    if spans.is_empty() {
        bink_writeback_gate_trace(memory, matched.player);
        return;
    }
    BINK_WRITEBACK_SPANS.with(|queue| {
        let mut queue = queue.borrow_mut();
        for span in spans {
            if queue.len() >= BINK_MAX_QUEUED_SPANS {
                queue.pop_front();
            }
            queue.push_back(span);
        }
    });
}

/// Whether the DBT dispatcher must single-step the block at `cpu.rip` for
/// the Bink watch: the writeback entry itself, or an armed pending
/// return address for this thread. Disabled watch costs one atomic load.
/// Only full blocks carry link stubs, so forcing one instruction here
/// keeps the entry (and the return) from ever becoming a link target a
/// predecessor block jumps into without the dispatcher loop top — where
/// [`bink_writeback_before_block`] runs — observing it.
pub(crate) fn bink_writeback_single_step(cpu: &CpuState, memory: &GuestMemory) -> bool {
    if !bink_writeback_watch_enabled() {
        return false;
    }
    if bink_writeback_func_va(memory).is_some_and(|func_va| cpu.rip == func_va) {
        return true;
    }
    BINK_WRITEBACK_PENDING_NONEMPTY.with(|flag| flag.get())
        && BINK_WRITEBACK_PENDING.with(|slot| {
            slot.borrow()
                .iter()
                .any(|pending| pending.return_address == cpu.rip)
        })
}

/// Outcome of recording one guest `int3` sighting (see
/// [`observe_guest_int3`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GuestInt3Observation {
    /// First non-padding sighting at this RIP on this guest thread: the
    /// sampled log line was emitted.
    Logged,
    /// This RIP/thread already logged once; the sighting was counted in
    /// the registry but not printed again.
    SuppressedDuplicate,
    /// The `int3` belongs to a run of `0xCC` alignment padding (see
    /// `guest_int3_is_padding`); not logged and not counted.
    SuppressedPadding,
    /// The byte at RIP is not `0xCC` (or is unreadable); nothing recorded.
    NotInt3,
}

/// Bounded sighting registry for the sampled guest-`int3` log, keyed by
/// (RIP, guest TEB). The TEB (`gs_base`) is the guest-thread identity the
/// writeback watch above already keys on. Counting happens only on the
/// `int3` fault path, never in the per-instruction path, so the lock is
/// paid once per faulting `int3`, not per executed instruction.
static GUEST_INT3_SIGHTINGS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(u64, u64), u64>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
/// Cap on distinct (RIP, thread) pairs ever logged; past it, new pairs are
/// suppressed silently rather than growing the registry without bound.
const GUEST_INT3_MAX_SIGHTINGS: usize = 1024;

/// Whether the `0xCC` run containing `rip` is alignment padding rather
/// than a deliberately executed `int3`.
///
/// Padding shape (the MSVC/linker idiom): a run of at least two `0xCC`
/// bytes that ends exactly on a 16-byte boundary (the next function
/// start), or a single `0xCC` completing a 16-byte boundary immediately
/// after a `ret` (`0xC3`). A lone `int3` at any other address — notably a
/// conditional-branch trap target in the middle of code — is not padding
/// under this heuristic and is reported. The Bink writeback watch has no
/// alignment heuristic to reuse (it arms on exact entry/return RIPs), so
/// this run-to-alignment shape is the gate used here.
fn guest_int3_is_padding(rip: u64, memory: &GuestMemory) -> bool {
    let byte = |address: u64| memory.fetch_instruction_byte(address).ok();
    let mut forward = 0u64;
    while forward < 64 && byte(rip.wrapping_add(forward)) == Some(0xCC) {
        forward += 1;
    }
    let mut backward = 0u64;
    while backward < 64 && rip > backward && byte(rip - 1 - backward) == Some(0xCC) {
        backward += 1;
    }
    let Some(run_end) = rip.checked_add(forward) else {
        return false;
    };
    if run_end % 16 != 0 {
        return false;
    }
    if forward + backward >= 2 {
        return true;
    }
    backward == 0 && rip > 0 && byte(rip - 1) == Some(0xC3)
}

/// VIctory-xmem #66 shape: the title's `__XMemAllocationHooks__` bump
/// allocator `int3`s when `base + align_up(size) > end`, with the pool end
/// in rax, the base in rdx, the request size in rdi and its XMemAlloc
/// attributes in rsi (15 MiB requested, `0x30808000`, against 3.25 MiB
/// remaining). Alignment is the log2 field at attribute bits 24-28 with a
/// 16-byte floor, as in that project's `xmem.rs::layout`
/// (`ALIGNMENT_SHIFT = 24`). This only names the shape in the log line;
/// it never changes the fault, and a request that fits the remaining
/// pool is not named.
fn guest_int3_xmem_pool_hint(cpu: &CpuState) -> String {
    let (end, base, size, attrs) = (
        cpu.get(Register::Rax),
        cpu.get(Register::Rdx),
        cpu.get(Register::Rdi),
        cpu.get(Register::Rsi),
    );
    if end <= base || size == 0 {
        return String::new();
    }
    let align = 1u64 << ((attrs >> 24) & 0x1f).max(4);
    let Some(aligned) = size
        .checked_add(align - 1)
        .map(|value| value & !(align - 1))
        .filter(|value| *value >= size)
    else {
        return String::new();
    };
    if base.checked_add(aligned).is_some_and(|p| p <= end) {
        return String::new();
    }
    format!(
        " xmem_hint=pool-exhausted remaining={:#x} requested={size:#x} \
         aligned={aligned:#x} attrs={attrs:#x} base={base:#x} end={end:#x}",
        end - base
    )
}

/// The sampled log line for a logged guest `int3`: RIP, image-relative
/// RVA when the main image is known, and the guest thread (TEB).
fn guest_int3_log_line(cpu: &CpuState, memory: &GuestMemory) -> String {
    let rip = cpu.rip;
    let teb = cpu.gs_base;
    let rva = memory
        .main_image
        .and_then(|image| {
            rip.checked_sub(image.base)
                .filter(|offset| image.size == 0 || *offset < u64::from(image.size))
        })
        .map_or_else(String::new, |offset| format!(" rva={offset:#x}"));
    let thread = if teb != 0 {
        format!("{teb:#x}")
    } else {
        format!("{:?}", std::thread::current().id())
    };
    let xmem_hint = guest_int3_xmem_pool_hint(cpu);
    format!(
        "[guest-int3] rip={rip:#x}{rva} thread={thread} teb={teb:#x}{xmem_hint} \
         action=fault-at-int3-not-stepped-over"
    )
}

/// Record one guest `int3` fault sighting and log it the first time a
/// given (RIP, guest thread) is seen, subject to the padding gate.
///
/// This is observability only: it never advances RIP, never converts the
/// fault into a step, and never changes the exit reason. Both engines
/// keep their existing stop: the decoder refuses `0xCC`, the fault
/// becomes `IllegalInstruction(0xCC)` with RIP still on the `int3`, and
/// `exceptions::dispatch_fault` then either dispatches
/// `STATUS_BREAKPOINT` to a guest handler or stops the guest — the
/// `int3` is never silently single-stepped past by either engine.
/// Callers invoke this on the fault path only (interpreter `step` decode
/// failure, DBT `emit_fault_diagnostics`), and the (RIP, TEB) registry
/// keeps repeat hits — including a handler that resumes onto the same
/// `int3` — to one log line per pair.
pub(crate) fn observe_guest_int3(cpu: &CpuState, memory: &GuestMemory) -> GuestInt3Observation {
    let rip = cpu.rip;
    if memory.fetch_instruction_byte(rip).ok() != Some(0xCC) {
        return GuestInt3Observation::NotInt3;
    }
    if guest_int3_is_padding(rip, memory) {
        return GuestInt3Observation::SuppressedPadding;
    }
    let line = guest_int3_log_line(cpu, memory);
    let key = (rip, cpu.gs_base);
    let mut sightings = GUEST_INT3_SIGHTINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(count) = sightings.get_mut(&key) {
        *count += 1;
        return GuestInt3Observation::SuppressedDuplicate;
    }
    if sightings.len() >= GUEST_INT3_MAX_SIGHTINGS {
        return GuestInt3Observation::SuppressedDuplicate;
    }
    sightings.insert(key, 1);
    drop(sightings);
    eprintln!("{line}");
    GuestInt3Observation::Logged
}

#[cfg(test)]
pub(crate) fn guest_int3_sightings_for_test(rip: u64, teb: u64) -> Option<u64> {
    GUEST_INT3_SIGHTINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&(rip, teb))
        .copied()
}

/// Deepest caller chain [`guest_call_chain`] reports. Bounds the walk so a
/// corrupt or self-referential guest stack cannot make a fault report
/// unbounded.
pub(crate) const GUEST_CALL_CHAIN_MAX_FRAMES: usize = 16;
/// Stack qwords [`guest_call_chain`] scans for call-preceded return addresses
/// when the metadata walk stops early. 2 KiB, one qword read each.
pub(crate) const GUEST_CALL_SCAN_SLOTS: u64 = 256;
/// Most stack-scan candidates reported.
pub(crate) const GUEST_CALL_SCAN_MAX_CANDIDATES: usize = 8;
/// Bytes behind a return address searched for the `call` that produced it.
const GUEST_CALL_BACKTRACK: u64 = crate::x86_decode::MAX_INSTRUCTION_LEN as u64;

/// One caller named by the bounded guest call-chain walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GuestCallFrame {
    /// The return address the callee returns to.
    pub(crate) return_address: u64,
    /// The frame's stack pointer before the step. For `from_unwind_metadata`
    /// frames this is the frame base, not the slot that holds the return
    /// address: the unwind codes name that slot at some offset above it, which
    /// this walk deliberately does not decode. For leaf-fallback frames the
    /// qword read at this exact address was the return address.
    pub(crate) frame_rsp: u64,
    /// True when a `.pdata` unwind entry produced the frame; false is the leaf
    /// fallback (the qword at RSP taken as the return address).
    pub(crate) from_unwind_metadata: bool,
}

/// A stack qword that is exactly the end of a `call` instruction: a candidate
/// return address, not proof, because the qword may be stale data from an
/// earlier call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GuestCallCandidate {
    pub(crate) stack_slot: u64,
    pub(crate) return_address: u64,
}

/// Result of one bounded fault-report walk.
#[derive(Debug)]
pub(crate) struct GuestCallChain {
    pub(crate) frames: Vec<GuestCallFrame>,
    /// Why the walk stopped. One of `depth-limit`, `chain-end`,
    /// `unreadable-stack`, `no-progress`, `not-code`,
    /// `unwind-metadata-rejected` or `unwind-metadata-unreadable`.
    pub(crate) stop: &'static str,
    /// Call-preceded stack qwords, gathered only when the walk stopped before
    /// the depth cap. Empty when the chain reached the cap.
    pub(crate) scan: Vec<GuestCallCandidate>,
}

/// The `[begin, end)` guest virtual span of the `.pdata` function covering
/// `pc`, when the image registered an exception directory. `None` covers leaf
/// functions without unwind data and addresses in no registered image.
pub(crate) fn guest_function_span(memory: &GuestMemory, pc: u64) -> Option<(u64, u64)> {
    let (base, entry) = crate::exceptions::lookup(memory, pc).ok().flatten()?;
    let begin = u64::from(memory.read_u32(entry).ok()?);
    let end = u64::from(memory.read_u32(entry + 4).ok()?);
    Some((base.checked_add(begin)?, base.checked_add(end)?))
}

/// Image-relative offset of `pc` in the main image, when that image is known
/// and covers the address.
pub(crate) fn guest_image_rva(memory: &GuestMemory, pc: u64) -> Option<u64> {
    memory.main_image.and_then(|image| {
        pc.checked_sub(image.base)
            .filter(|offset| image.size == 0 || *offset < u64::from(image.size))
    })
}

/// Whether the byte immediately before `return_address` ends a `call`
/// instruction. Decoded backwards with the shared decoder: of the at most 15
/// start offsets, one must decode to a `call` that ends exactly at the
/// return address. This is the same structural test a profiler uses; it
/// cannot prove the qword belongs to a live frame, so callers label the
/// result a candidate.
fn guest_call_precedes(memory: &GuestMemory, return_address: u64) -> bool {
    let Some(start) = return_address.checked_sub(GUEST_CALL_BACKTRACK) else {
        return false;
    };
    (start..return_address).any(|at| {
        decode(at, |address| memory.fetch_instruction_byte(address)).is_ok_and(|insn| {
            insn.next_rip() == return_address && insn.op == crate::x86_table::Op::Call
        })
    })
}

/// Walk the guest call chain for a fault report.
///
/// This is the model the guest-visible `RtlCaptureStackBackTrace` already uses
/// (`exceptions_parts/backtrace_register.rs`): when `.pdata` describes the
/// current RIP, `virtual_unwind` undoes the frame and pops the return address;
/// otherwise the qword at RSP is taken as the return address and the frame is
/// marked as the leaf fallback, because a function without unwind data may
/// keep locals below its return address. RSP must strictly increase, so a
/// corrupt cycle stops the walk. The walk reads guest memory only, never
/// writes it, never raises an exception and never changes the fault. An
/// unreadable slot, a zero or sentinel-page return address, a non-executable
/// return address, rejected unwind metadata and the depth cap each end the
/// walk with a named `stop`.
///
/// When the walk stops before the depth cap, a bounded scan of the stack
/// window follows. It reports qwords that are exactly the end of a `call`
/// instruction, which is evidence of a return address but not proof.
pub(crate) fn guest_call_chain(cpu: &CpuState, memory: &GuestMemory) -> GuestCallChain {
    let mut frame = cpu.clone();
    let mut frames = Vec::new();
    let mut stop = "depth-limit";
    while frames.len() < GUEST_CALL_CHAIN_MAX_FRAMES {
        let rsp = frame.get(Register::Rsp);
        let rip = frame.rip;
        let mut next = frame;
        let from_unwind_metadata = match crate::exceptions::lookup(memory, rip) {
            Ok(Some((base, entry))) => {
                match crate::exceptions::virtual_unwind(memory, base, entry, &mut next, 0) {
                    Ok(_) => true,
                    Err(_) => {
                        stop = "unwind-metadata-rejected";
                        break;
                    }
                }
            }
            Ok(None) => {
                let Ok(value) = memory.read_u64(rsp) else {
                    stop = "unreadable-stack";
                    break;
                };
                let Some(after) = rsp.checked_add(8) else {
                    stop = "no-progress";
                    break;
                };
                next.rip = value;
                next.set(Register::Rsp, after);
                false
            }
            Err(_) => {
                stop = "unwind-metadata-unreadable";
                break;
            }
        };
        let next_rsp = next.get(Register::Rsp);
        if next_rsp <= rsp {
            stop = "no-progress";
            break;
        }
        let return_address = next.rip;
        if return_address == 0 || return_address & !0xFFF == crate::imports::RETURN_SENTINEL_PAGE {
            stop = "chain-end";
            break;
        }
        if memory.fetch_instruction_byte(return_address).is_err() {
            stop = "not-code";
            break;
        }
        frames.push(GuestCallFrame {
            return_address,
            frame_rsp: rsp,
            from_unwind_metadata,
        });
        frame = next;
    }

    let mut scan = Vec::new();
    if stop != "depth-limit" {
        let rsp = cpu.get(Register::Rsp);
        for index in 0..GUEST_CALL_SCAN_SLOTS {
            let Some(slot) = rsp.checked_add(index * 8) else {
                break;
            };
            let Ok(value) = memory.read_u64(slot) else {
                break;
            };
            if value == 0
                || value & !0xFFF == crate::imports::RETURN_SENTINEL_PAGE
                || frames.iter().any(|frame| frame.return_address == value)
                || memory.fetch_instruction_byte(value).is_err()
            {
                continue;
            }
            if guest_call_precedes(memory, value) {
                scan.push(GuestCallCandidate {
                    stack_slot: slot,
                    return_address: value,
                });
                if scan.len() == GUEST_CALL_SCAN_MAX_CANDIDATES {
                    break;
                }
            }
        }
    }

    GuestCallChain { frames, stop, scan }
}

#[cfg(test)]
mod guest_call_chain_tests {
    //! Expected values are worked by hand from the x64 unwind rules and the
    //! `call rel32` encoding, not taken from a run. The synthetic image is the
    //! same layout the exception-dispatch tests use: one `.pdata` function
    //! whose prolog is `push rbp; push rbx; sub rsp, 0x28`, so its return
    //! address sits at `rsp + 0x38`.
    use super::{GUEST_CALL_CHAIN_MAX_FRAMES, guest_call_chain, guest_function_span};
    use crate::cpu::{CpuState, Register};
    use crate::exceptions::register_exception_directory;
    use crate::memory::{GuestMemory, MemoryPermissions};

    const BASE: u64 = 0x1_4000_0000;
    const IMAGE: u32 = 0x4000;
    const STACK: u64 = 0x10_0000;
    const BEGIN: u64 = 0x1000;
    const INFO: u64 = 0x2000;
    /// Caller addresses used by the tests; `ret` filler lives there.
    const CALLER: u64 = 0x1200;
    const CALLER2: u64 = 0x1300;

    /// PE headers naming an exception directory at `rva`, `size`.
    fn headers(rva: u32, size: u32) -> Vec<u8> {
        let mut bytes = vec![0; 0x40 + 24 + 240];
        bytes[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        bytes[0x40 + 4 + 16..0x40 + 4 + 18].copy_from_slice(&240u16.to_le_bytes());
        let optional = 0x40 + 24;
        bytes[optional + 108..optional + 112].copy_from_slice(&16u32.to_le_bytes());
        bytes[optional + 136..optional + 140].copy_from_slice(&rva.to_le_bytes());
        bytes[optional + 140..optional + 144].copy_from_slice(&size.to_le_bytes());
        bytes
    }

    fn memory() -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE, IMAGE as usize, MemoryPermissions::READ_WRITE_EXECUTE)
            .unwrap();
        memory
            .map_region(STACK, 0x10_000, MemoryPermissions::READ_WRITE)
            .unwrap();
        for pc in [BASE + CALLER, BASE + CALLER2] {
            memory.write_bytes(pc, &[0xC3]).unwrap();
        }
        memory
    }

    /// [`memory`] plus one `.pdata` function at `BEGIN..BEGIN+0x100`.
    fn image() -> GuestMemory {
        let mut memory = memory();
        let entry = [BEGIN as u32, BEGIN as u32 + 0x100, INFO as u32];
        for (index, value) in entry.iter().enumerate() {
            memory
                .write_u32(BASE + 0x3000 + 4 * index as u64, *value)
                .unwrap();
        }
        // UWOP_ALLOC_SMALL 0x28 at offset 6, saved RBP at offset 2, saved RBX
        // at offset 1 — the codes the exception tests validate.
        let codes: [u16; 3] = [0x4206, 0x3002, 0x5001];
        memory
            .write_bytes(BASE + INFO, &[1, 6, codes.len() as u8, 0])
            .unwrap();
        for (index, code) in codes.iter().enumerate() {
            memory
                .write_u16(BASE + INFO + 4 + 2 * index as u64, *code)
                .unwrap();
        }
        register_exception_directory(&headers(0x3000, 12), BASE, IMAGE, &mut memory).unwrap();
        memory
    }

    /// A body frame at `body_rsp`: the 0x28 allocation, saved values, and the
    /// return address at `body_rsp + 0x38`.
    fn body(memory: &mut GuestMemory, body_rsp: u64, return_address: u64) {
        memory.write_u64(body_rsp + 0x28, 0xB0B0).unwrap();
        memory.write_u64(body_rsp + 0x30, 0xBEBE).unwrap();
        memory.write_u64(body_rsp + 0x38, return_address).unwrap();
    }

    /// The metadata walk reads the return address the unwind codes declare,
    /// then continues through two leaf frames and stops at the sentinel.
    #[test]
    fn metadata_frame_then_leaf_frames_stop_at_the_sentinel() {
        let mut memory = image();
        let body_rsp = STACK + 0xF00;
        body(&mut memory, body_rsp, BASE + CALLER);
        memory.write_u64(body_rsp + 0x40, BASE + CALLER2).unwrap();
        memory
            .write_u64(body_rsp + 0x48, crate::imports::ENTRY_RETURN)
            .unwrap();
        let cpu = CpuState::new(BASE + BEGIN + 0x40, body_rsp);

        let chain = guest_call_chain(&cpu, &memory);

        assert_eq!(chain.stop, "chain-end");
        assert_eq!(chain.frames.len(), 2);
        assert_eq!(chain.frames[0].return_address, BASE + CALLER);
        assert_eq!(chain.frames[0].frame_rsp, body_rsp);
        assert!(chain.frames[0].from_unwind_metadata, "unwind codes name it");
        assert_eq!(chain.frames[1].return_address, BASE + CALLER2);
        assert_eq!(chain.frames[1].frame_rsp, body_rsp + 0x40);
        assert!(!chain.frames[1].from_unwind_metadata, "leaf fallback");
        assert_eq!(
            guest_function_span(&memory, BASE + BEGIN + 0x40),
            Some((BASE + BEGIN, BASE + BEGIN + 0x100))
        );
        assert_eq!(guest_function_span(&memory, BASE + CALLER), None);
    }

    /// An unmapped stack slot ends the walk instead of faulting.
    #[test]
    fn unreadable_stack_ends_the_walk() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE, IMAGE as usize, MemoryPermissions::READ_WRITE_EXECUTE)
            .unwrap();
        memory.write_bytes(BASE + CALLER, &[0xC3]).unwrap();
        let cpu = CpuState::new(BASE + CALLER, 0xDEAD_0000);

        let chain = guest_call_chain(&cpu, &memory);

        assert_eq!(chain.stop, "unreadable-stack");
        assert!(chain.frames.is_empty());
        assert!(chain.scan.is_empty());
    }

    /// A mapped but non-executable return address is not a caller.
    #[test]
    fn non_executable_return_address_ends_the_walk() {
        let mut memory = memory();
        let rsp = STACK + 0xF00;
        memory.write_u64(rsp, STACK + 0x100).unwrap();
        let cpu = CpuState::new(BASE + CALLER, rsp);

        let chain = guest_call_chain(&cpu, &memory);

        assert_eq!(chain.stop, "not-code");
        assert!(chain.frames.is_empty());
    }

    /// A stack of valid return addresses stops at the depth cap, and a chain
    /// that reaches the cap gathers no scan candidates.
    #[test]
    fn depth_cap_bounds_a_long_leaf_chain() {
        let mut memory = memory();
        let rsp = STACK + 0x100;
        for index in 0..32 {
            memory.write_u64(rsp + 8 * index, BASE + CALLER).unwrap();
        }
        let cpu = CpuState::new(BASE + CALLER, rsp);

        let chain = guest_call_chain(&cpu, &memory);

        assert_eq!(chain.stop, "depth-limit");
        assert_eq!(chain.frames.len(), GUEST_CALL_CHAIN_MAX_FRAMES);
        assert!(chain.scan.is_empty(), "a complete chain needs no scan");
    }

    /// When the metadata walk stops at once, the scan reports a qword whose
    /// address is exactly the end of a `call`, and not one that is not.
    #[test]
    fn scan_reports_only_call_preceded_qwords() {
        let mut memory = image();
        let rsp = STACK + 0xF00;
        // The fault is in a leaf without unwind data: the qword at RSP is 0,
        // so the chain ends immediately and the scan takes over.
        memory.write_u64(rsp, 0).unwrap();
        memory.write_u64(rsp + 8, BASE + CALLER).unwrap();
        memory.write_u64(rsp + 0x28, BASE + 0x1405).unwrap();
        // `call rel32` at 0x1400 ends at 0x1405: E8 with a zero displacement.
        memory
            .write_bytes(BASE + 0x1400, &[0xE8, 0, 0, 0, 0])
            .unwrap();
        let cpu = CpuState::new(BASE + CALLER, rsp);

        let chain = guest_call_chain(&cpu, &memory);

        assert_eq!(chain.stop, "chain-end");
        assert!(chain.frames.is_empty());
        assert_eq!(chain.scan.len(), 1);
        assert_eq!(chain.scan[0].return_address, BASE + 0x1405);
        assert_eq!(chain.scan[0].stack_slot, rsp + 0x28);
    }
}

/// Outcome of checking one executed control transfer for a null target
/// (see [`observe_guest_null_dispatch`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GuestNullDispatchObservation {
    /// First null dispatch at this call site on this guest thread: the
    /// sampled log line was emitted.
    Logged,
    /// This call site/thread already logged once; counted, not re-printed.
    SuppressedDuplicate,
    /// Not a refused null dispatch (target is not 0, or 0 is mapped and
    /// therefore fetchable); nothing recorded.
    NotNullDispatch,
}

/// Bounded sighting registry for the sampled null-dispatch log, keyed by
/// (dispatch RIP, guest TEB, op tag), mirroring [`GUEST_INT3_SIGHTINGS`].
/// Counting happens only on the dispatch-fault path, never per instruction.
static GUEST_NULL_DISPATCH_SIGHTINGS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(u64, u64, u8), u64>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
/// Cap on distinct (dispatch RIP, thread, op) triples ever logged.
const GUEST_NULL_DISPATCH_MAX_SIGHTINGS: usize = 1024;

/// The sampled log line for a refused null dispatch: the call site (not the
/// zero target), its image-relative RVA when known, and the guest thread.
fn guest_null_dispatch_log_line(
    cpu: &CpuState,
    memory: &GuestMemory,
    dispatch_rip: u64,
    op_name: &'static str,
) -> String {
    let teb = cpu.gs_base;
    let rva = memory
        .main_image
        .and_then(|image| {
            dispatch_rip
                .checked_sub(image.base)
                .filter(|offset| image.size == 0 || *offset < u64::from(image.size))
        })
        .map_or_else(String::new, |offset| format!(" rva={offset:#x}"));
    let thread = if teb != 0 {
        format!("{teb:#x}")
    } else {
        format!("{:?}", std::thread::current().id())
    };
    format!(
        "[guest-null-dispatch] rip={dispatch_rip:#x}{rva} target=0x0 \
         thread={thread} teb={teb:#x} op={op_name} \
         action=refuse-fetch-at-null"
    )
}

/// Record one null-object dispatch and decide whether the transfer is
/// refused: `cpu.rip` (the transfer target `x86_exec` just committed) is 0
/// and address 0 is not fetchable in guest memory.
///
/// This is the post-opening crash shape in the GDK reference #120: the title walks
/// owned child objects and calls each one's deleting destructor through its
/// vtable (`mov r8, [rax]; call [r8]`), one object's first qword reads 0,
/// and the call dispatches to 0. On the interpreter the transfer itself
/// succeeds (`call` pushes the return address, RIP becomes 0) and only the
/// next fetch would fault. Refusing here returns exactly that fetch fault
/// — `MemoryFault(UnmappedAddress(0))`, RIP still 0, the pushed frame
/// intact for exception dispatch — one step earlier, with the call site
/// sampled-logged once per (site, thread, op), so a zeroed-vtable call is
/// distinguishable from a data read/write through a null or garbage
/// pointer. A transfer to a deliberately mapped page 0 is not refused.
/// Scope: `Call`/`Jmp`/`Ret` on the interpreter `step` path only; the DBT
/// dispatcher does not call this yet and keeps its fetch-at-0 fault.
pub(crate) fn observe_guest_null_dispatch(
    cpu: &CpuState,
    memory: &GuestMemory,
    dispatch_rip: u64,
    op_tag: u8,
    op_name: &'static str,
) -> GuestNullDispatchObservation {
    if cpu.rip != 0 || memory.fetch_instruction_byte(0).is_ok() {
        return GuestNullDispatchObservation::NotNullDispatch;
    }
    let line = guest_null_dispatch_log_line(cpu, memory, dispatch_rip, op_name);
    let key = (dispatch_rip, cpu.gs_base, op_tag);
    let mut sightings = GUEST_NULL_DISPATCH_SIGHTINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(count) = sightings.get_mut(&key) {
        *count += 1;
        return GuestNullDispatchObservation::SuppressedDuplicate;
    }
    if sightings.len() >= GUEST_NULL_DISPATCH_MAX_SIGHTINGS {
        return GuestNullDispatchObservation::SuppressedDuplicate;
    }
    sightings.insert(key, 1);
    drop(sightings);
    eprintln!("{line}");
    GuestNullDispatchObservation::Logged
}

#[cfg(test)]
pub(crate) fn guest_null_dispatch_sightings_for_test(
    dispatch_rip: u64,
    teb: u64,
    op_tag: u8,
) -> Option<u64> {
    GUEST_NULL_DISPATCH_SIGHTINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&(dispatch_rip, teb, op_tag))
        .copied()
}

/// Minimum instructions an interpreter slice executes before a
/// `PAUSE`/`MWAITX` wait hint may end it, mirroring the DBT dispatcher's
/// `WAIT_HINT_MIN_SLICE_INSTRUCTIONS` coalescing threshold (`dbt.rs`):
/// a hint below it does not break the slice, so a calibrated guest spin
/// count is not turned into one scheduler turn per hint. The DBT path
/// needs a separate constant there because native blocks set a
/// `wait_hint` word the dispatcher may ignore for exact-budget runs;
/// this interpreter has no exact/slice distinction of its own — both
/// `run` and the scheduler's interpreter slice loop charge errors
/// through `instructions_executed` — so the threshold lives here.
const INTERPRETER_WAIT_HINT_MIN_INSTRUCTIONS: usize = 64;

/// Slots in the interpreter's direct-mapped decoded-instruction cache
/// (see `Interpreter::decode_cache`).
const DECODE_CACHE_ENTRIES: usize = 256;

/// One cached decode: the instruction at `rip` plus the exact source
/// bytes (`bytes[..len]`, at most the 15-byte maximum instruction length)
/// it was decoded from. A lookup replays `insn` only when the current
/// bytes at `rip` still memcmp-equal `bytes[..len]`, so self-modifying
/// code is re-decoded rather than served a stale decode.
#[derive(Clone, Copy, Debug)]
struct DecodedInsnCacheEntry {
    rip: u64,
    insn: crate::x86_decode::Insn,
    bytes: [u8; 15],
    len: u8,
}

/// Value mask of an operand of `size` bytes. Mirrors `x86_exec::mask`
/// (private there); `Interpreter::fast_reg_op` calls only with
/// `size` in 1, 2, 4, 8, where the shift cannot overflow. The
/// differential tests (`fast_reg_op_tests`) pin this against
/// `x86_exec::execute` on identical machine state.
fn fast_mask(size: u8) -> u64 {
    u64::MAX >> (64 - 8 * u32::from(size))
}

fn fast_sign_bit(size: u8) -> u64 {
    1 << (8 * u32::from(size) - 1)
}

/// Sign-extend `value` from `size` bytes, mirroring `x86_exec`.
fn fast_sign_extend(value: u64, size: u8) -> u64 {
    let shift = 64 - 8 * u32::from(size);
    ((value << shift) as i64 >> shift) as u64
}

/// ZF, SF and PF of a result, mirroring `x86_exec::result_flags`
/// (it deliberately leaves AF alone; logic ops keep the old AF,
/// exactly as `x86_exec::execute` does).
fn fast_result_flags(flags: &mut RFlags, value: u64, size: u8) {
    flags.zf = value & fast_mask(size) == 0;
    flags.sf = value & fast_sign_bit(size) != 0;
    flags.pf = (value as u8).count_ones().is_multiple_of(2);
}

/// `a + b + carry` with every arithmetic flag, mirroring
/// `x86_exec::add` formula for formula.
fn fast_add(a: u64, b: u64, carry: bool, size: u8) -> (u64, RFlags) {
    let wide = u128::from(a) + u128::from(b) + u128::from(carry);
    let value = wide as u64 & fast_mask(size);
    let mut flags = RFlags {
        cf: wide > u128::from(fast_mask(size)),
        of: (a ^ value) & (b ^ value) & fast_sign_bit(size) != 0,
        af: (a ^ b ^ value) & 0x10 != 0,
        ..RFlags::default()
    };
    fast_result_flags(&mut flags, value, size);
    (value, flags)
}

/// `a - b - borrow` with every arithmetic flag, mirroring
/// `x86_exec::sub` formula for formula.
fn fast_sub(a: u64, b: u64, borrow: bool, size: u8) -> (u64, RFlags) {
    let value = a.wrapping_sub(b).wrapping_sub(u64::from(borrow)) & fast_mask(size);
    let mut flags = RFlags {
        cf: u128::from(a) < u128::from(b) + u128::from(borrow),
        of: (a ^ b) & (a ^ value) & fast_sign_bit(size) != 0,
        af: (a ^ b ^ value) & 0x10 != 0,
        ..RFlags::default()
    };
    fast_result_flags(&mut flags, value, size);
    (value, flags)
}

/// Shifts and rotates, mirroring `x86_exec::shift` formula for formula
/// (masked count, count-of-one OF, the `count >= bits` CF-preserve rule
/// for 8/16-bit logical shifts). `None` is a masked count of zero: the
/// caller writes the destination back unchanged, exactly as the shared
/// semantics' `None` arm does.
fn fast_shift(
    op: crate::x86_table::Op,
    value: u64,
    count: u64,
    size: u8,
    old: RFlags,
) -> Option<(u64, RFlags)> {
    use crate::x86_table::Op;
    let count = (count & if size == 8 { 0x3F } else { 0x1F }) as u32;
    if count == 0 {
        return None;
    }
    let bits = 8 * u32::from(size);
    let top = fast_sign_bit(size);
    let mut flags = old;
    let wide = u128::from(value);
    let result = match op {
        Op::Shl => {
            let shifted = wide << count;
            flags.cf = shifted >> bits & 1 != 0;
            shifted as u64
        }
        Op::Shr => {
            flags.cf = wide >> (count - 1) & 1 != 0;
            (wide >> count) as u64
        }
        Op::Sar => {
            let signed = i128::from(fast_sign_extend(value, size) as i64);
            flags.cf = signed >> (count - 1) & 1 != 0;
            (signed >> count) as u64
        }
        Op::Rcl | Op::Rcr => {
            // The carry flag is one more bit above the operand, so the
            // rotation is over `bits + 1` positions and the count is
            // reduced modulo that.
            let width = bits + 1;
            let ring = wide | u128::from(old.cf) << bits;
            let by = count % width;
            let left = if op == Op::Rcl {
                by
            } else {
                (width - by) % width
            };
            let rotated = if left == 0 {
                ring
            } else {
                ring << left | ring >> (width - left)
            };
            flags.cf = rotated >> bits & 1 != 0;
            rotated as u64
        }
        _ => {
            let by = count % bits;
            let left = if op == Op::Rol {
                by
            } else {
                (bits - by) % bits
            };
            let rotated = if left == 0 {
                value
            } else {
                value << left | value >> (bits - left)
            };
            flags.cf = rotated & if op == Op::Rol { 1 } else { top } != 0;
            rotated
        }
    } & fast_mask(size);
    if matches!(op, Op::Shl | Op::Shr | Op::Sar) {
        fast_result_flags(&mut flags, result, size);
        // CF after a left or logical right shift by the width or more is
        // undefined for 8- and 16-bit operands; keep the previous value.
        if count >= bits && op != Op::Sar {
            flags.cf = old.cf;
        }
    }
    // OF is defined only for a count of one.
    if count == 1 {
        flags.of = match op {
            Op::Shl | Op::Rol | Op::Rcl => (result & top != 0) != flags.cf,
            Op::Shr => value & top != 0,
            Op::Sar => false,
            _ => (result & top != 0) != (result & (top >> 1) != 0),
        };
    }
    Some((result, flags))
}

/// Double shifts, mirroring `x86_exec::double_shift` formula for
/// formula, including the `count > bits` case that writes the
/// concatenated result with every flag kept. `None` is a masked count
/// of zero (destination written back unchanged by the caller).
fn fast_double_shift(
    op: crate::x86_table::Op,
    dst: u64,
    src: u64,
    count: u64,
    size: u8,
    old: RFlags,
) -> Option<(u64, RFlags)> {
    use crate::x86_table::Op;
    let count = (count & if size == 8 { 0x3F } else { 0x1F }) as u32;
    if count == 0 {
        return None;
    }
    let bits = 8 * u32::from(size);
    let (dst, src) = (u128::from(dst), u128::from(src));
    // SHLD shifts `dst:src` left and keeps the high half; SHRD shifts
    // `src:dst` right and keeps the low half. CF is the last bit shifted
    // out of the destination.
    let (result, cf) = if op == Op::Shld {
        let pair = dst << bits | src;
        let shifted = pair << count;
        (shifted >> bits, pair >> (2 * bits - count) & 1 != 0)
    } else {
        let pair = src << bits | dst;
        (pair >> count, pair >> (count - 1) & 1 != 0)
    };
    let result = result as u64 & fast_mask(size);
    let mut flags = old;
    if count > bits {
        return Some((result, flags));
    }
    flags.cf = cf;
    fast_result_flags(&mut flags, result, size);
    // OF is defined only for a count of one: set when the sign changed.
    if count == 1 {
        let top = u128::from(fast_sign_bit(size));
        flags.of = (u128::from(result) & top != 0) != (dst & top != 0);
    }
    Some((result, flags))
}

/// Process-global mirror of the DBT engine's cumulative per-class
/// fallback histogram (`DbtEngine::fallback_histogram_snapshot`, class
/// order `crate::dbt::FALLBACK_HISTOGRAM_NAMES`). The engine merge site
/// in the DBT dispatcher publishes into this mirror when the
/// `XENORA_DBT_FALLBACK_HIST` latch is on; the runner reads it at exit
/// to print per-class counts. Publishing is 15 relaxed stores per
/// engine slice and only while the latch is on, so the normal path
/// pays nothing. Last writer wins across engines: diagnostic only.
static DBT_FALLBACK_HISTOGRAM_MIRROR: [std::sync::atomic::AtomicU64;
    crate::dbt::FALLBACK_HISTOGRAM_CLASSES] =
    [const { std::sync::atomic::AtomicU64::new(0) }; crate::dbt::FALLBACK_HISTOGRAM_CLASSES];

/// Publish one engine's cumulative fallback totals into the mirror the
/// runner prints at exit. Called by the DBT dispatcher's merge site
/// only while its `XENORA_DBT_FALLBACK_HIST` latch is enabled.
pub fn publish_dbt_fallback_histogram(totals: &[u64; crate::dbt::FALLBACK_HISTOGRAM_CLASSES]) {
    use std::sync::atomic::Ordering::Relaxed;
    for (slot, total) in DBT_FALLBACK_HISTOGRAM_MIRROR.iter().zip(totals.iter()) {
        slot.store(*total, Relaxed);
    }
}

/// Latest published DBT fallback totals, or all zeros when nothing has
/// published (latch off, or no DBT slice has merged yet).
pub fn dbt_fallback_histogram_snapshot() -> [u64; crate::dbt::FALLBACK_HISTOGRAM_CLASSES] {
    use std::sync::atomic::Ordering::Relaxed;
    std::array::from_fn(|index| DBT_FALLBACK_HISTOGRAM_MIRROR[index].load(Relaxed))
}

/// Bounded software interpreter for x86-64 instructions.
pub struct Interpreter<'a> {
    pub cpu: CpuState,
    pub memory: &'a mut GuestMemory,
    pub max_instructions: usize,
    pub instructions_executed: usize,
    /// Diagnostic write watchpoint (see `watch_poll`): when armed via
    /// `XENORA_WRITE_WATCH_GLOBAL`/`XENORA_WRITE_WATCH_REL`, each step
    /// polls `*[global]+rel` for value changes and logs the writer
    /// RIP/TEB. Inert when the env is unset.
    pub watch_global: u64,
    pub watch_rel: u64,
    pub watch_last_owner: u64,
    pub watch_last_value: u32,
    pub watch_prev_rip: u64,
    pub watch_logs: u32,
    /// Latched at construction: `true` when no RIP-watch address is
    /// configured (`XENORA_RIP_WATCH` unset or empty), so `step` skips
    /// the per-instruction watch lookup entirely in the common case.
    pub rip_watch_empty: bool,
    /// Latched at construction from [`crate::guest_word_watch::enabled`]:
    /// `step` samples the watched guest words after each instruction only
    /// when `XENORA_GUEST_WORD_WATCH` armed at least one. Off means one
    /// plain-field test and no memory reads.
    pub guest_word_watch: bool,
    /// Latched at construction from [`bink_writeback_watch_enabled`]:
    /// mirrors the atomic gate into a plain field so `step` does not
    /// load the atomic (or re-probe the env latch) per instruction.
    pub bink_watch_enabled: bool,
    /// Latched at construction from [`intro_splash_force_armed`], the
    /// same per-slice latch the DBT block-entry hooks capture: `step`
    /// then tests a plain field instead of a `OnceLock` load per
    /// instruction. The latch is process-wide and one-way, so the
    /// captured value cannot diverge from re-reading it.
    pub intro_splash_force: bool,
    /// Splash-driver guest RIP derived from `memory.main_image` at
    /// construction (`base + INTRO_SPLASH_DRIVER_RVA`, saturating, as
    /// in [`force_intro_splash_before_block`]), or `None` when no main
    /// image is recorded. `step` compares RIP against this field before
    /// calling the forcing helper, so an armed run pays one plain-field
    /// compare per instruction instead of the helper's `OnceLock` read,
    /// `main_image` copy and saturating add. `main_image` is assigned
    /// only during image setup (PE/package/startup mapping), never while
    /// a slice executes, and the scheduler builds a fresh `Interpreter`
    /// per slice, so the latched value cannot go stale within a slice;
    /// on a driver-RIP match `step` still calls the helper unchanged.
    pub intro_splash_driver_rip: Option<u64>,
    /// Direct-mapped decoded-instruction cache: 256 slots keyed by
    /// `(rip >> 2) & 255`. An entry is reused only when its `rip`
    /// matches and the current `instruction_bytes` slice memcmp-equals
    /// the stored source bytes (SMC-safe; see `DecodedInsnCacheEntry`).
    decode_cache: [Option<DecodedInsnCacheEntry>; DECODE_CACHE_ENTRIES],
}

impl<'a> Interpreter<'a> {
    pub fn new(cpu: CpuState, memory: &'a mut GuestMemory, max_instructions: usize) -> Self {
        // Env-latched watchpoint configuration (diagnostic only).
        static WATCH_CFG: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
        let (watch_global, watch_rel) = *WATCH_CFG.get_or_init(|| {
            let parse = |name: &str, default: u64| {
                std::env::var(name)
                    .ok()
                    .and_then(|v| {
                        let v = v.trim();
                        u64::from_str_radix(v.trim_start_matches("0x"), 16).ok()
                    })
                    .unwrap_or(default)
            };
            (
                parse("XENORA_WRITE_WATCH_GLOBAL", 0),
                parse("XENORA_WRITE_WATCH_REL", 0),
            )
        });
        // Latched diagnostic gates: read once here instead of on every
        // stepped instruction. The RIP-watch list is process-latched
        // inside `rip_watch_addresses`; the Bink gate mirrors its
        // atomic behind `bink_writeback_watch_enabled`.
        let rip_watch_empty = Self::rip_watch_addresses().is_empty();
        let bink_watch_enabled = bink_writeback_watch_enabled();
        let intro_splash_force = intro_splash_force_armed();
        let intro_splash_driver_rip = memory
            .main_image
            .map(|image| image.base.saturating_add(INTRO_SPLASH_DRIVER_RVA));
        let guest_word_watch = crate::guest_word_watch::enabled();
        if guest_word_watch {
            crate::guest_word_watch::note_baseline(&*memory);
        }
        Self {
            cpu,
            memory,
            max_instructions,
            instructions_executed: 0,
            watch_global,
            watch_rel,
            watch_last_owner: 0,
            watch_last_value: 0,
            watch_prev_rip: 0,
            watch_logs: 0,
            rip_watch_empty,
            guest_word_watch,
            bink_watch_enabled,
            intro_splash_force,
            intro_splash_driver_rip,
            decode_cache: [None; DECODE_CACHE_ENTRIES],
        }
    }

    /// Configured RIP-watch addresses (`XENORA_RIP_WATCH=0x...,0x...`
    /// runtime VAs, diagnostic), parsed once per process and sorted for
    /// `binary_search`. Latched here (rather than in `step`) so
    /// [`Interpreter::new`] can record emptiness in `rip_watch_empty`
    /// and `step` can skip the lookup when no address is armed.
    fn rip_watch_addresses() -> &'static [u64] {
        static RIP_WATCH: std::sync::OnceLock<Vec<u64>> = std::sync::OnceLock::new();
        RIP_WATCH.get_or_init(|| {
            let mut addrs: Vec<u64> = std::env::var("XENORA_RIP_WATCH")
                .map(|v| {
                    v.split(',')
                        .filter_map(|s| {
                            u64::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
                        })
                        .collect()
                })
                .unwrap_or_default();
            addrs.sort_unstable();
            addrs
        })
    }

    /// RIP execution watch body (`XENORA_RIP_WATCH=0x...,0x...` runtime
    /// VAs, diagnostic), outlined cold so `step`'s hot path carries
    /// only the latched-empty check: log the first hits per watched
    /// address with the caller return address read from `[rsp]`.
    #[cold]
    #[inline(never)]
    fn rip_watch_poll(&self) {
        static RIP_COUNTS: std::sync::OnceLock<Vec<std::sync::atomic::AtomicU32>> =
            std::sync::OnceLock::new();
        let watch = Self::rip_watch_addresses();
        if let Ok(i) = watch.binary_search(&self.cpu.rip) {
            let counts = RIP_COUNTS.get_or_init(|| {
                watch
                    .iter()
                    .map(|_| std::sync::atomic::AtomicU32::new(0))
                    .collect()
            });
            let n = counts[i].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 4 {
                let rsp = self.cpu.get(Register::Rsp);
                let ret = self.memory.read_u64(rsp).unwrap_or(0);
                eprintln!(
                    "[rip-watch] hit={:#x} n={} teb={:#x} ret={:#x}",
                    self.cpu.rip, n, self.cpu.gs_base, ret
                );
            }
        }
    }

    /// Poll the armed watchpoint VA for a value change since the last
    /// instruction and log the writer (previous RIP + thread TEB).
    /// Runs only when `XENORA_WRITE_WATCH_GLOBAL` is set. Outlined
    /// cold: the body is large diagnostic machinery (multi-field and
    /// scan modes) that must not inflate `step`'s hot footprint; the
    /// call site already gates on the latched `watch_global != 0`.
    #[cold]
    #[inline(never)]
    fn watch_poll(&mut self) {
        if self.watch_global != 0 {
            // One-shot liveness marker per process (diagnostic only).
            static MARKER: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !MARKER.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "[write-watch] armed global={:#x} rel={:#x} teb={:#x}",
                    self.watch_global, self.watch_rel, self.cpu.gs_base
                );
            }
        }
        if self.watch_global == 0 {
            return;
        }
        let Ok(owner) = self.memory.read_u64(self.watch_global) else {
            return;
        };
        if owner == 0 {
            return;
        }
        // Multi-field mode (`XENORA_WRITE_WATCH_FIELDS=1`): track the
        // owner build fields (+0xc count, +0x10/+0x40/+0x88 arrays,
        // +0x1c/+0x3c/+0x90 counts) to reveal the setter-subtree build
        // sequence and which fields never get built.
        static FIELDS_MODE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let fields_mode = *FIELDS_MODE.get_or_init(|| {
            std::env::var_os("XENORA_WRITE_WATCH_FIELDS").is_some_and(|v| v == "1")
        });
        if fields_mode {
            use std::sync::atomic::{AtomicU64, Ordering};
            static LAST: [AtomicU64; 26] = [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ];
            static LAST_OWNER_F: AtomicU64 = AtomicU64::new(0);
            static LOG_COUNT_F: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let read_field = |off: u64, wide: bool| -> Option<u64> {
                if wide {
                    self.memory.read_u64(owner + off).ok()
                } else if off == 0x90 {
                    self.memory.read_u16(owner + off).ok().map(u64::from)
                } else {
                    self.memory.read_u32(owner + off).ok().map(u64::from)
                }
            };
            const FIELD_DEFS: [(u64, bool); 26] = [
                (0x0c, false),
                (0x10, true),
                (0x1c, false),
                (0x3c, false),
                (0x40, true),
                (0x88, true),
                (0x90, false),
                (0x44c, false),
                (0x450, true),
                (0x45c, false),
                (0x460, true),
                (0x468, true),
                (0x7c, false),
                (0x80, true),
                (0x5e, false),
                (0x70, false),
                (0x128, true),
                (0x168, true),
                (0x1c8, true),
                (0x208, true),
                (0xc8, true),
                (0x470, false),
                (0x2ac, false),
                (0x2b0, true),
                (0x78, false),
                (0x2a8, true),
            ];
            let prev_owner = LAST_OWNER_F.load(Ordering::Relaxed);
            if owner != prev_owner {
                if LOG_COUNT_F.fetch_add(1, Ordering::Relaxed) < 1024 {
                    eprintln!(
                        "[write-watch-fields] teb={:#x} prev_rip={:#x} cur_rip={:#x} owner={:#x}->{:#x}",
                        self.cpu.gs_base, self.watch_prev_rip, self.cpu.rip, prev_owner, owner
                    );
                }
                LAST_OWNER_F.store(owner, Ordering::Relaxed);
                for (i, (off, wide)) in FIELD_DEFS.iter().enumerate() {
                    if let Some(v) = read_field(*off, *wide) {
                        LAST[i].store(v, Ordering::Relaxed);
                    }
                }
                return;
            }
            for (i, (off, wide)) in FIELD_DEFS.iter().enumerate() {
                let Some(value) = read_field(*off, *wide) else {
                    continue;
                };
                let last = LAST[i].load(Ordering::Relaxed);
                if value != last {
                    if LOG_COUNT_F.fetch_add(1, Ordering::Relaxed) < 1024 {
                        eprintln!(
                            "[write-watch-fields] teb={:#x} prev_rip={:#x} cur_rip={:#x} owner={:#x} field=+{:#x} {:#x}->{:#x}",
                            self.cpu.gs_base,
                            self.watch_prev_rip,
                            self.cpu.rip,
                            owner,
                            off,
                            last,
                            value
                        );
                    }
                    LAST[i].store(value, Ordering::Relaxed);
                }
            }
            // Element scan (`XENORA_WRITE_WATCH_SCAN=1`): periodically
            // check descriptor/bigobject +0xa0 keys and +0xa8 tables
            // for first nonzero, logging the writer RIP. Identifies
            // the vec10 key builder or fn143bb0 phase2 (tables set).
            static SCAN_MODE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let scan_mode = *SCAN_MODE.get_or_init(|| {
                std::env::var_os("XENORA_WRITE_WATCH_SCAN").is_some_and(|v| v == "1")
            });
            if scan_mode {
                use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
                static TICK: AtomicU64 = AtomicU64::new(0);
                static SEEN_DESC: [AtomicBool; 512] = [const { AtomicBool::new(false) }; 512];
                static SEEN_BIG: [AtomicBool; 512] = [const { AtomicBool::new(false) }; 512];
                if TICK.fetch_add(1, Ordering::Relaxed) % 4096 == 0 {
                    fn scan_vec(
                        mem: &GuestMemory,
                        owner: u64,
                        ptr_off: u64,
                        count_off: u64,
                        seen: &[AtomicBool; 512],
                        label: &str,
                        teb: u64,
                        prev_rip: u64,
                        cur_rip: u64,
                    ) {
                        let Ok(ptr) = mem.read_u64(owner + ptr_off) else {
                            return;
                        };
                        let Ok(count) = mem.read_u32(owner + count_off) else {
                            return;
                        };
                        if ptr == 0 {
                            return;
                        }
                        for idx in 0..(count as usize).min(512) {
                            let Ok(elem) = mem.read_u64(ptr + idx as u64 * 8) else {
                                continue;
                            };
                            if elem == 0 {
                                continue;
                            }
                            let key = mem.read_u16(elem + 0xa0).unwrap_or(0);
                            let tab = mem.read_u64(elem + 0xa8).unwrap_or(0);
                            if (key != 0 || tab != 0) && !seen[idx].swap(true, Ordering::Relaxed) {
                                eprintln!(
                                    "[write-watch-scan] {} idx={} elem={:#x} key={:#x} tab={:#x} teb={:#x} prev_rip={:#x} cur_rip={:#x}",
                                    label, idx, elem, key, tab, teb, prev_rip, cur_rip
                                );
                            }
                        }
                    }
                    scan_vec(
                        self.memory,
                        owner,
                        0x40,
                        0x3c,
                        &SEEN_DESC,
                        "desc",
                        self.cpu.gs_base,
                        self.watch_prev_rip,
                        self.cpu.rip,
                    );
                    scan_vec(
                        self.memory,
                        owner,
                        0x20,
                        0x1c,
                        &SEEN_BIG,
                        "big",
                        self.cpu.gs_base,
                        self.watch_prev_rip,
                        self.cpu.rip,
                    );
                }
            }
            return;
        }
        let va = owner + self.watch_rel;
        let Ok(value) = self.memory.read_u32(va) else {
            return;
        };
        // Transition tracking is process-global: interpreter instances
        // are created per slice, so per-instance state would log the
        // same first poll on every slice.
        static LAST_OWNER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        static LAST_VALUE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        static LOG_COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let last_owner = LAST_OWNER.load(std::sync::atomic::Ordering::Relaxed);
        let last_value = LAST_VALUE.load(std::sync::atomic::Ordering::Relaxed);
        if owner != last_owner || value != last_value {
            if LOG_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 128 {
                eprintln!(
                    "[write-watch] teb={:#x} prev_rip={:#x} cur_rip={:#x} owner={:#x} va={:#x} rel={:#x} {:#x}->{:#x}",
                    self.cpu.gs_base,
                    self.watch_prev_rip,
                    self.cpu.rip,
                    owner,
                    va,
                    self.watch_rel,
                    last_value,
                    value
                );
            }
            LAST_OWNER.store(owner, std::sync::atomic::Ordering::Relaxed);
            LAST_VALUE.store(value, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Fast path for the common register-only integer ops, bypassing
    /// `x86_exec::execute`'s full dispatch for forms that cannot
    /// touch memory: MOV (reg/reg and reg/imm32), the logic ops,
    /// ADD/ADC/SUB/SBB/CMP, INC/DEC/NEG/NOT, MOVZX/MOVSX/MOVSXD,
    /// the shifts/rotates (count forms 1/CL/imm8) and double shifts
    /// (CL/imm8), and MUL/IMUL (one- and two-operand, imm forms of the
    /// two-operand included) with a register source/destination, plus
    /// NOP. Semantics are
    /// `x86_exec::execute`'s, mirrored arm for arm (same
    /// `read_reg`/`write_reg`, same flag formulas via the `fast_*`
    /// helpers above, same next-RIP advance); the `fast_reg_op_tests`
    /// differential tests pin fast vs. `execute` on identical state.
    ///
    /// Returns `None` — and `step` falls back to `x86_exec::execute`
    /// unchanged — for anything with a memory operand, a VEX or LOCK
    /// or REP prefix, an operand size outside 1/2/4/8 bytes, or an op
    /// not listed above. The applicability check runs before any
    /// state (including the DBT watch hook `execute` performs first)
    /// so a declined insn is executed by `execute` exactly once,
    /// watch included. Handled ops return `Ok(None)` with RIP past
    /// the insn, the same shape `execute` returns for them.
    fn fast_reg_op(
        &mut self,
        insn: &crate::x86_decode::Insn,
    ) -> Option<Result<Option<ExitReason>, ExitReason>> {
        use crate::x86_decode::{Encoding, RegOperand, RmOperand};
        use crate::x86_exec::{read_reg, write_reg};
        use crate::x86_table::Op;

        let size = insn.size;
        let size_ok = matches!(size, 1 | 2 | 4 | 8);
        let rm_size_ok = matches!(insn.rm_size, 1 | 2 | 4 | 8);
        let rm_reg = match insn.rm {
            Some(RmOperand::Reg(reg)) => Some(reg),
            _ => None,
        };
        let applies = insn.vex.is_none()
            && !insn.lock
            && !insn.rep
            && !insn.repne
            && (match insn.op {
                Op::Nop => true,
                Op::Mov => match insn.encoding {
                    Encoding::RmReg | Encoding::RegRm | Encoding::RmImm => {
                        rm_reg.is_some() && size_ok && rm_size_ok
                    }
                    Encoding::OpRegImm => size_ok,
                    _ => false,
                },
                Op::Add
                | Op::Adc
                | Op::Sub
                | Op::Sbb
                | Op::Cmp
                | Op::And
                | Op::Or
                | Op::Xor
                | Op::Test => {
                    matches!(insn.encoding, Encoding::RmReg | Encoding::RegRm)
                        && rm_reg.is_some()
                        && size_ok
                        && rm_size_ok
                }
                Op::Inc | Op::Dec | Op::Neg | Op::Not => rm_reg.is_some() && size_ok && rm_size_ok,
                Op::Movzx | Op::Movsx | Op::Movsxd => rm_reg.is_some() && size_ok && rm_size_ok,
                Op::Shl | Op::Shr | Op::Sar | Op::Rol | Op::Ror | Op::Rcl | Op::Rcr => {
                    rm_reg.is_some()
                        && size_ok
                        && rm_size_ok
                        && matches!(
                            insn.encoding,
                            Encoding::RmImm | Encoding::RmOne | Encoding::RmCl
                        )
                }
                Op::Shld | Op::Shrd => {
                    rm_reg.is_some()
                        && size_ok
                        && rm_size_ok
                        && matches!(insn.encoding, Encoding::RmRegCl | Encoding::RmRegImm)
                }
                Op::Mul | Op::Imul => rm_reg.is_some() && size_ok && rm_size_ok,
                Op::Imul2 => {
                    rm_reg.is_some()
                        && size_ok
                        && rm_size_ok
                        && matches!(insn.encoding, Encoding::RegRm | Encoding::RegRmImm)
                }
                _ => false,
            });
        if !applies {
            return None;
        }
        // Same first statement `x86_exec::execute` performs, held for
        // the (register-only) execution so PC-watch recording parity
        // is preserved; no memory access happens on this path.
        let _watch = crate::dbt::watch_instruction(insn.rip);
        let cpu = &mut self.cpu;
        match insn.op {
            Op::Nop => {}
            Op::Mov => match insn.encoding {
                Encoding::RmReg => {
                    let value = read_reg(cpu, insn.reg, size);
                    write_reg(cpu, rm_reg?, insn.rm_size, value);
                }
                Encoding::RegRm => {
                    let value = read_reg(cpu, rm_reg?, insn.rm_size);
                    write_reg(cpu, insn.reg, size, value);
                }
                Encoding::OpRegImm => write_reg(cpu, insn.reg, size, insn.imm),
                _ => write_reg(cpu, rm_reg?, insn.rm_size, insn.imm & fast_mask(size)),
            },
            Op::And | Op::Or | Op::Xor | Op::Test => {
                let (a, b) = match insn.encoding {
                    Encoding::RmReg => (
                        read_reg(cpu, rm_reg?, insn.rm_size),
                        read_reg(cpu, insn.reg, size),
                    ),
                    _ => (
                        read_reg(cpu, insn.reg, size),
                        read_reg(cpu, rm_reg?, insn.rm_size),
                    ),
                };
                let value = match insn.op {
                    Op::Or => a | b,
                    Op::Xor => a ^ b,
                    _ => a & b,
                };
                if insn.op != Op::Test {
                    match insn.encoding {
                        Encoding::RegRm => write_reg(cpu, insn.reg, size, value),
                        _ => write_reg(cpu, rm_reg?, insn.rm_size, value),
                    }
                }
                cpu.flags.cf = false;
                cpu.flags.of = false;
                fast_result_flags(&mut cpu.flags, value, size);
            }
            Op::Add | Op::Adc | Op::Sub | Op::Sbb | Op::Cmp => {
                let (a, b) = match insn.encoding {
                    Encoding::RmReg => (
                        read_reg(cpu, rm_reg?, insn.rm_size),
                        read_reg(cpu, insn.reg, size),
                    ),
                    _ => (
                        read_reg(cpu, insn.reg, size),
                        read_reg(cpu, rm_reg?, insn.rm_size),
                    ),
                };
                let carry = cpu.flags.cf;
                let (value, flags) = match insn.op {
                    Op::Add => fast_add(a, b, false, size),
                    Op::Adc => fast_add(a, b, carry, size),
                    Op::Sbb => fast_sub(a, b, carry, size),
                    _ => fast_sub(a, b, false, size),
                };
                if insn.op != Op::Cmp {
                    match insn.encoding {
                        Encoding::RegRm => write_reg(cpu, insn.reg, size, value),
                        _ => write_reg(cpu, rm_reg?, insn.rm_size, value),
                    }
                }
                cpu.flags = flags;
            }
            Op::Inc | Op::Dec => {
                let a = read_reg(cpu, rm_reg?, insn.rm_size);
                let (value, mut flags) = if insn.op == Op::Inc {
                    fast_add(a, 1, false, size)
                } else {
                    fast_sub(a, 1, false, size)
                };
                write_reg(cpu, rm_reg?, insn.rm_size, value);
                flags.cf = cpu.flags.cf;
                cpu.flags = flags;
            }
            Op::Neg => {
                let a = read_reg(cpu, rm_reg?, insn.rm_size);
                let (value, flags) = fast_sub(0, a, false, size);
                write_reg(cpu, rm_reg?, insn.rm_size, value);
                cpu.flags = flags;
            }
            Op::Not => {
                let a = read_reg(cpu, rm_reg?, insn.rm_size);
                write_reg(cpu, rm_reg?, insn.rm_size, !a & fast_mask(size));
            }
            Op::Movzx => {
                let value = read_reg(cpu, rm_reg?, insn.rm_size);
                write_reg(cpu, insn.reg, size, value);
            }
            Op::Movsx | Op::Movsxd => {
                let source = read_reg(cpu, rm_reg?, insn.rm_size);
                let value = fast_sign_extend(source, insn.rm_size);
                write_reg(cpu, insn.reg, size, value);
            }
            Op::Shl | Op::Shr | Op::Sar | Op::Rol | Op::Ror | Op::Rcl | Op::Rcr => {
                let a = read_reg(cpu, rm_reg?, insn.rm_size);
                let count = match insn.encoding {
                    Encoding::RmCl => cpu.gpr[Register::Rcx as usize] & 0xFF,
                    Encoding::RmOne => 1,
                    _ => insn.imm,
                };
                match fast_shift(insn.op, a, count, size, cpu.flags) {
                    Some((value, flags)) => {
                        write_reg(cpu, rm_reg?, insn.rm_size, value);
                        cpu.flags = flags;
                    }
                    // Masked count zero: flags and destination unchanged
                    // (the write-back mirrors `x86_exec`'s `None` arm).
                    None => write_reg(cpu, rm_reg?, insn.rm_size, a),
                }
            }
            Op::Shld | Op::Shrd => {
                let dst = read_reg(cpu, rm_reg?, insn.rm_size);
                let src = read_reg(cpu, insn.reg, size);
                let count = match insn.encoding {
                    Encoding::RmRegCl => cpu.gpr[Register::Rcx as usize] & 0xFF,
                    _ => insn.imm & 0xFF,
                };
                match fast_double_shift(insn.op, dst, src, count, size, cpu.flags) {
                    Some((value, flags)) => {
                        write_reg(cpu, rm_reg?, insn.rm_size, value);
                        cpu.flags = flags;
                    }
                    None => write_reg(cpu, rm_reg?, insn.rm_size, dst),
                }
            }
            Op::Mul | Op::Imul => {
                let factor = read_reg(cpu, rm_reg?, insn.rm_size);
                let rax = RegOperand {
                    index: Register::Rax as u8,
                    high: false,
                };
                let acc = read_reg(cpu, rax, size);
                let bits = 8 * u32::from(size);
                let product = if insn.op == Op::Mul {
                    u128::from(acc) * u128::from(factor)
                } else {
                    (i128::from(fast_sign_extend(acc, size) as i64)
                        * i128::from(fast_sign_extend(factor, size) as i64))
                        as u128
                };
                let low = product as u64 & fast_mask(size);
                let high = (product >> bits) as u64 & fast_mask(size);
                if size == 1 {
                    write_reg(cpu, rax, 2, high << 8 | low);
                } else {
                    write_reg(cpu, rax, size, low);
                    write_reg(
                        cpu,
                        RegOperand {
                            index: Register::Rdx as u8,
                            high: false,
                        },
                        size,
                        high,
                    );
                }
                let overflow = if insn.op == Op::Mul {
                    high != 0
                } else {
                    high != if low & fast_sign_bit(size) != 0 {
                        fast_mask(size)
                    } else {
                        0
                    }
                };
                cpu.flags.cf = overflow;
                cpu.flags.of = overflow;
            }
            Op::Imul2 => {
                // Mirrors `x86_exec::operands`: the imm form multiplies
                // the r/m operand by the immediate (the reg field is
                // only the destination), the register form multiplies
                // reg by r/m.
                let (a, b) = match insn.encoding {
                    Encoding::RegRmImm => (
                        read_reg(cpu, rm_reg?, insn.rm_size),
                        insn.imm & fast_mask(size),
                    ),
                    _ => (
                        read_reg(cpu, insn.reg, size),
                        read_reg(cpu, rm_reg?, insn.rm_size),
                    ),
                };
                let product = i128::from(fast_sign_extend(a, size) as i64)
                    * i128::from(fast_sign_extend(b, size) as i64);
                let value = product as u64 & fast_mask(size);
                write_reg(cpu, insn.reg, size, value);
                let overflow = i128::from(fast_sign_extend(value, size) as i64) != product;
                cpu.flags.cf = overflow;
                cpu.flags.of = overflow;
            }
            _ => return None,
        }
        cpu.rip = insn.next_rip();
        Some(Ok(None))
    }

    /// Run interpreter until halt, error, or instruction budget limit.
    pub fn run(&mut self) -> ExecutionResult {
        while self.instructions_executed < self.max_instructions {
            match self.step() {
                Ok(None) => {
                    self.instructions_executed += 1;
                }
                Ok(Some(reason)) => {
                    self.instructions_executed += 1;
                    return ExecutionResult {
                        instructions_executed: self.instructions_executed,
                        final_state: self.cpu.clone(),
                        exit_reason: reason,
                    };
                }
                Err(reason) => {
                    return ExecutionResult {
                        instructions_executed: self.instructions_executed,
                        final_state: self.cpu.clone(),
                        exit_reason: reason,
                    };
                }
            }
        }

        ExecutionResult {
            instructions_executed: self.instructions_executed,
            final_state: self.cpu.clone(),
            exit_reason: ExitReason::StepLimitExceeded,
        }
    }

    /// Single-step execution. Returns Ok(Some(ExitReason)) on clean exit
    /// (HLT/SYSCALL). An error leaves the guest state unchanged. The Bink
    /// writeback watch runs before the instruction at RIP executes (see
    /// [`bink_writeback_before_block`]).
    ///
    /// `PAUSE`/`MWAITX` parity with the DBT lowering: `MONITORX` arms the
    /// per-thread, non-architectural monitor in both engines (it changes no
    /// guest-visible state and never ends a slice), and `MWAITX` consumes it.
    /// The DBT lowers `PAUSE` and `MWAITX` to ARM64 `yield` plus `wait_hint`
    /// (and the shared-slice `MWAITX` helper may park on the monitored word),
    /// ending a scheduled slice at the block boundary once the coalescing
    /// threshold is met. The interpreter's shared semantics (`x86_exec`) cannot
    /// park - its slice is exclusive - so after a successful `PAUSE`/`MWAITX`
    /// step this applies the same slice-break split: `PAUSE` first reaches the
    /// host spin hint ([`std::hint::spin_loop`], the interpreter-side form of
    /// the emitted ARM64 `yield`), then - for either hint - a slice that has
    /// executed at least [`INTERPRETER_WAIT_HINT_MIN_INSTRUCTIONS`]
    /// instructions (counting this one, as both callers charge it after `step`
    /// returns) ends with `Ok(Some(StepLimitExceeded))` and RIP already past
    /// the hint, exactly the resumable shape the DBT slice break returns.
    /// Returning the budget reason rather than `GuestYield` keeps the
    /// scheduler's requeue-at-back treatment identical to a `wait_hint` break.
    /// `MONITORX` never breaks.
    ///
    /// After a successful `Call`/`Jmp`/`Ret`, a transfer whose committed
    /// target is an unmapped address 0 is refused here instead of being
    /// handed to the next step's fetch: the same
    /// `MemoryFault(UnmappedAddress(0))` the fetch would produce, returned
    /// at the call site and sampled-logged by
    /// [`observe_guest_null_dispatch`] (the the GDK reference #120 zeroed-vtable
    /// call shape). RIP stays 0 and any pushed return address stays
    /// pushed, exactly as before this check.
    pub fn step(&mut self) -> Result<Option<ExitReason>, ExitReason> {
        // Write-watchpoint poll (diagnostic; inert unless armed):
        // catches the previous instruction's store landing on the
        // watched VA with this instruction's RIP as prev_rip. Gated on
        // the latched field here so the call (and its entry checks)
        // costs nothing when `XENORA_WRITE_WATCH_GLOBAL` is unset.
        if self.watch_global != 0 {
            self.watch_poll();
            // Only the armed poll reads `watch_prev_rip`; recording it
            // unconditionally cost one store per instruction on the
            // common disarmed path.
            self.watch_prev_rip = self.cpu.rip;
        }
        // RIP execution watch (`XENORA_RIP_WATCH=0x...,0x...` runtime
        // VAs, diagnostic): log the first hits per watched address
        // with the caller return address read from `[rsp]`. Skipped
        // entirely when the address list latched empty at construction.
        if !self.rip_watch_empty {
            self.rip_watch_poll();
        }
        if self.bink_watch_enabled {
            bink_writeback_before_block(&self.cpu, self.memory);
        }
        if self.intro_splash_force && Some(self.cpu.rip) == self.intro_splash_driver_rip {
            force_intro_splash_before_block(self.memory, self.cpu.rip);
        }
        let rip = self.cpu.rip;
        // When a dense executable region holds a maximum-length instruction
        // at RIP, fetch from its slice instead of rescanning the region
        // table for every byte; the bytewise path is unchanged otherwise.
        // The slice path consults the direct-mapped decode cache first
        // (256 slots, keyed by `(rip >> 2) & 255`): an entry replays only
        // when its RIP matches and the current slice bytes memcmp-equal
        // the stored source bytes for the cached length, so a
        // self-modifying store to this instruction misses and re-decodes
        // (no epoch needed). Decode failures are never cached.
        let slot = ((rip >> 2) & (DECODE_CACHE_ENTRIES as u64 - 1)) as usize;
        let decoded = if let Some((code, code_len)) = self.memory.instruction_bytes(rip) {
            // SAFETY: the span points into the dense region's storage, which
            // does not move while this decode runs (no exclusive mutation),
            // and is only read here.
            let code = unsafe { std::slice::from_raw_parts(code, code_len) };
            let hit = match self.decode_cache[slot] {
                Some(entry) if entry.rip == rip => {
                    let len = entry.len as usize;
                    (len != 0 && code.get(..len) == Some(&entry.bytes[..len])).then_some(entry.insn)
                }
                _ => None,
            };
            match hit {
                Some(insn) => Ok(insn),
                None => {
                    let decoded = decode(rip, |address| {
                        let index = address.wrapping_sub(rip) as usize;
                        code.get(index)
                            .copied()
                            .ok_or(MemoryError::UnmappedAddress(address))
                    });
                    if let Ok(insn) = decoded {
                        let len = insn.len as usize;
                        if len != 0 && len <= 15 {
                            if let Some(source) = code.get(..len) {
                                let mut bytes = [0u8; 15];
                                bytes[..len].copy_from_slice(source);
                                self.decode_cache[slot] = Some(DecodedInsnCacheEntry {
                                    rip,
                                    insn,
                                    bytes,
                                    len: insn.len,
                                });
                            }
                        }
                    }
                    decoded
                }
            }
        } else {
            let memory = &*self.memory;
            decode(rip, |address| memory.fetch_instruction_byte(address))
        };
        let insn = match decoded {
            Ok(insn) => insn,
            Err(error) => {
                let reason = ExitReason::from(error);
                // Observable, never stepped over: a guest `int3` (the
                // title's deadlock/assert tripwire shape) logs sampled
                // through `observe_guest_int3`, and the fault still
                // returns with RIP on the `int3` for exception dispatch.
                if reason == ExitReason::IllegalInstruction(0xCC) {
                    observe_guest_int3(&self.cpu, &*self.memory);
                }
                return Err(reason);
            }
        };
        // Register-only integer ops take the fast path (see
        // `fast_reg_op`); everything else falls back to the full
        // `x86_exec` dispatch unchanged.
        let outcome = match self.fast_reg_op(&insn) {
            Some(outcome) => outcome,
            None => x86_exec::execute(&mut self.cpu, self.memory, &insn),
        };
        // Guest-word watch (diagnostic; inert unless armed): attribute any
        // watched-word transition to this instruction's RIP and the thread's
        // TEB. Sampling after execution keeps the word reads off the
        // instruction's own critical path and adds no guest-visible state.
        if self.guest_word_watch {
            crate::guest_word_watch::poll(&*self.memory, rip, self.cpu.gs_base);
        }
        // Null-object dispatch refusal (see `step` doc and
        // `observe_guest_null_dispatch`): only after a committed control
        // transfer to 0, only for Call/Jmp/Ret, and only when 0 is not
        // fetchable. Returning the fetch fault here means the caller does
        // not charge this instruction, matching a decode failure at the
        // target on the next step.
        if matches!(outcome, Ok(None)) && self.cpu.rip == 0 {
            let (op_tag, op_name) = match insn.op {
                crate::x86_table::Op::Call => (0, "call"),
                crate::x86_table::Op::Jmp => (1, "jmp"),
                crate::x86_table::Op::Ret => (2, "ret"),
                _ => (u8::MAX, ""),
            };
            if op_tag != u8::MAX
                && observe_guest_null_dispatch(&self.cpu, &*self.memory, insn.rip, op_tag, op_name)
                    != GuestNullDispatchObservation::NotNullDispatch
            {
                return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(0)));
            }
        }
        // PAUSE/MWAITX slice-break parity with the DBT emitter (see the
        // `step` doc): only on a successful, non-stopping step, only for
        // the two hint opcodes, and only past the coalescing threshold.
        // Callers charge this instruction after `step` returns, so the
        // count tested here is `instructions_executed + 1`.
        if matches!(outcome, Ok(None))
            && matches!(
                insn.op,
                crate::x86_table::Op::Pause | crate::x86_table::Op::Mwaitx
            )
        {
            if insn.op == crate::x86_table::Op::Pause {
                std::hint::spin_loop();
            }
            let executed = self.instructions_executed.saturating_add(1);
            if executed >= INTERPRETER_WAIT_HINT_MIN_INSTRUCTIONS
                && executed < self.max_instructions
            {
                return Ok(Some(ExitReason::StepLimitExceeded));
            }
        }
        outcome
    }
}

#[cfg(test)]
mod wait_hint_tests {
    use super::{CpuState, ExitReason, Interpreter};
    use crate::memory::{GuestMemory, MemoryPermissions};

    const CODE_BASE: u64 = 0x3_0000;
    const STACK_BASE: u64 = 0x8000_0000;

    fn memory_with_code(code: &[u8]) -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                CODE_BASE,
                0x1000,
                MemoryPermissions::READ_WRITE_EXECUTE,
                code,
            )
            .expect("code region");
        memory
            .map_region(STACK_BASE, 0x10000, MemoryPermissions::READ_WRITE)
            .expect("stack region");
        memory
    }

    fn cpu() -> CpuState {
        CpuState::new(CODE_BASE, STACK_BASE + 0x8000)
    }

    /// PAUSE spin (`pause; jmp back`), stepped exactly as the scheduler's
    /// interpreter slice loop steps it: count after each `step`, stop on
    /// the first `Ok(Some(..))`. The hint break must land past the
    /// coalescing threshold (parity with the DBT `wait_hint` break in
    /// `dbt_parts/tests.rs::pause_spin_loop_slice_breaks_after_minimum_work`)
    /// and be resumable slice after slice.
    #[test]
    fn pause_spin_breaks_the_slice_at_the_hint_once_coalesced() {
        let mut memory = memory_with_code(&[0xF3, 0x90, 0xEB, 0xFC]);
        let mut state = cpu();
        for _ in 0..3 {
            let mut interp = Interpreter::new(state, &mut memory, 1000);
            let reason = loop {
                match interp.step() {
                    Ok(None) => interp.instructions_executed += 1,
                    Ok(Some(reason)) => {
                        interp.instructions_executed += 1;
                        break reason;
                    }
                    Err(reason) => panic!("pause spin faulted: {reason:?}"),
                }
            };
            assert_eq!(reason, ExitReason::StepLimitExceeded);
            assert!(
                (super::INTERPRETER_WAIT_HINT_MIN_INSTRUCTIONS..1000)
                    .contains(&interp.instructions_executed),
                "{}",
                interp.instructions_executed
            );
            assert_eq!(interp.cpu.rip, CODE_BASE + 2);
            state = interp.cpu;
        }
    }

    /// MWAITX spin through `run`: same slice break as PAUSE, resumable
    /// at the instruction after the hint.
    #[test]
    fn mwaitx_spin_breaks_the_slice_at_the_hint_once_coalesced() {
        // L: mwaitx; jmp L
        let mut memory = memory_with_code(&[0x0F, 0x01, 0xFB, 0xEB, 0xFB]);
        let mut interp = Interpreter::new(cpu(), &mut memory, 1000);
        let result = interp.run();
        assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
        assert!(
            (super::INTERPRETER_WAIT_HINT_MIN_INSTRUCTIONS..1000)
                .contains(&result.instructions_executed),
            "{result:?}"
        );
        assert_eq!(result.final_state.rip, CODE_BASE + 3);
    }

    /// MONITORX is a plain NOP in both engines: it must never break the
    /// slice, so a monitorx spin spends its whole budget.
    #[test]
    fn monitorx_spin_never_breaks_the_slice() {
        // L: monitorx; jmp L
        let mut memory = memory_with_code(&[0x0F, 0x01, 0xFA, 0xEB, 0xFB]);
        let mut interp = Interpreter::new(cpu(), &mut memory, 200);
        let result = interp.run();
        assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
        assert_eq!(result.instructions_executed, 200);
        assert_eq!(result.final_state.rip, CODE_BASE);
    }

    /// Below the coalescing threshold the hints (and MONITORX) do not
    /// end the slice: `monitorx; pause; mwaitx; hlt` runs to the halt,
    /// mirroring the DBT shape in `zen_wait_hints_do_not_end_short_slices`.
    #[test]
    fn wait_hints_below_the_threshold_do_not_end_the_slice() {
        let code = [0x0F, 0x01, 0xFA, 0xF3, 0x90, 0x0F, 0x01, 0xFB, 0xF4];
        let mut memory = memory_with_code(&code);
        let mut interp = Interpreter::new(cpu(), &mut memory, 32);
        let result = interp.run();
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(result.instructions_executed, 4);
        assert_eq!(result.final_state.rip, CODE_BASE + 9);
    }

    /// A budget below the threshold is spent in full: the budget, not
    /// the hint, stops a seven-instruction pause spin.
    #[test]
    fn small_budget_pause_spin_is_stopped_by_the_budget() {
        let mut memory = memory_with_code(&[0xF3, 0x90, 0xEB, 0xFC]);
        let mut interp = Interpreter::new(cpu(), &mut memory, 7);
        let result = interp.run();
        assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
        assert_eq!(result.instructions_executed, 7);
        assert_eq!(result.final_state.rip, CODE_BASE + 2);
    }

    /// The monitor is per-thread hint state: one `MONITORX` arms one
    /// `MWAITX`, and a second wait without a new arm sees nothing.
    #[test]
    fn monitor_is_armed_and_consumed_once() {
        let mut cpu = CpuState::default();
        assert_eq!(cpu.take_monitor(), None);
        cpu.arm_monitor(0x4000, 7);
        assert_eq!(cpu.take_monitor(), Some((0x4000, 7)));
        assert_eq!(cpu.take_monitor(), None);
    }
}

#[cfg(test)]
mod fast_reg_op_tests {
    use super::{CpuState, ExitReason, Interpreter, RFlags};
    use crate::Register;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::x86_decode::decode;

    const CODE_BASE: u64 = 0x3_0000;
    const STACK_BASE: u64 = 0x8000_0000;

    fn memory_with_code(code: &[u8]) -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                CODE_BASE,
                0x1000,
                MemoryPermissions::READ_WRITE_EXECUTE,
                code,
            )
            .expect("code region");
        memory
            .map_region(STACK_BASE, 0x10000, MemoryPermissions::READ_WRITE)
            .expect("stack region");
        memory
    }

    /// Distinct register patterns (sign bits and varied low bytes set)
    /// so every size/partial-write path reads different source bits.
    fn setup_cpu(all_flags: bool) -> CpuState {
        let mut cpu = CpuState::new(CODE_BASE, STACK_BASE + 0x8000);
        cpu.gpr = [
            0x7FFF_FFFF_FFFF_FFFF,
            0xABCD_EF01_2345_6789,
            0x8000_0000_0000_0001,
            1,
            cpu.gpr[Register::Rsp as usize],
            0x00FF_00FF_00FF_00FF,
            0x1234_5678_9ABC_DEF0,
            0xFFFF_FFFF_FFFF_FFFF,
            0x8000_8080_8080_8080,
            2,
            0x0F0F_0F0F_0F0F_0F0F,
            0xDEAD_BEEF_CAFE_BABE,
            0x1111_2222_3333_4444,
            0x5555_6666_7777_8888,
            0x9999_AAAA_BBBB_CCCC,
            0x7FFF_8000_7FFF_8000,
        ];
        if all_flags {
            cpu.flags = RFlags {
                cf: true,
                zf: true,
                sf: true,
                of: true,
                pf: true,
                af: true,
            };
        }
        cpu
    }

    /// Run one reg-only insn through the fast path and through
    /// `x86_exec::execute` on clones of the same machine state;
    /// the resulting full CPU states (registers, RIP, flags) and
    /// the `Ok(None)` outcome must be identical, and the fast path
    /// must have taken the insn.
    fn assert_fast_matches_execute(bytes: &[u8], all_flags: bool) {
        let cpu = setup_cpu(all_flags);
        let mut fast_memory = memory_with_code(bytes);
        let insn = decode(CODE_BASE, |address| {
            fast_memory.fetch_instruction_byte(address)
        })
        .expect("test bytes decode");
        let mut interp = Interpreter::new(cpu.clone(), &mut fast_memory, 16);
        let fast_outcome = interp.fast_reg_op(&insn);
        assert_eq!(
            fast_outcome,
            Some(Ok(None)),
            "fast path must take {bytes:02x?} (op {:?})",
            insn.op
        );

        let mut exec_memory = memory_with_code(bytes);
        let mut exec_cpu = cpu;
        let exec_outcome = crate::x86_exec::execute(&mut exec_cpu, &mut exec_memory, &insn);
        assert_eq!(exec_outcome, Ok(None));
        assert_eq!(
            interp.cpu, exec_cpu,
            "fast vs execute diverged on {bytes:02x?} all_flags={all_flags}"
        );
    }

    fn modrm(reg: u8, rm: u8) -> u8 {
        0xC0 | (reg << 3) | rm
    }

    /// (name, bytes) for every fast-path arm family: MOV reg/reg and
    /// reg/imm at 8/16/32/64-bit, high-byte regs, extended regs,
    /// logic, arithmetic (incl. carry forms), inc/dec/neg/not, and
    /// the movzx/movsx/movsxd widenings.
    fn reg_op_cases() -> Vec<(&'static str, Vec<u8>)> {
        const RAX: u8 = 0;
        const RCX: u8 = 1;
        const RDX: u8 = 2;
        const RBX: u8 = 3;
        vec![
            ("mov rax,rbx 64", vec![0x48, 0x89, modrm(RBX, RAX)]),
            ("mov ecx,edx 32", vec![0x8B, modrm(RCX, RDX)]),
            ("mov ax,cx 16", vec![0x66, 0x89, modrm(RCX, RAX)]),
            ("mov ah,cl 8-high", vec![0x88, 0xCC]),
            ("mov al,bl 8", vec![0x88, modrm(RBX, RAX)]),
            (
                "mov r8,rbx 64",
                vec![0x49, 0x89, modrm(RBX, RAX)], // REX.W+B: rm=r8
            ),
            ("mov eax,imm32 opcode", vec![0xB8, 0x78, 0x56, 0x34, 0x12]),
            (
                "mov rax,imm32 sign-ext",
                vec![0x48, 0xC7, 0xC0, 0xFF, 0xFF, 0xFF, 0xFF],
            ),
            ("xor eax,eax", vec![0x33, modrm(RAX, RAX)]),
            ("xor r8,r8 64", vec![0x4D, 0x33, 0xC0]),
            ("xor rax,rbx 64", vec![0x48, 0x33, modrm(RBX, RAX)]),
            ("add rax,rbx 64", vec![0x48, 0x01, modrm(RBX, RAX)]),
            ("add al,cl 8", vec![0x02, modrm(RAX, RCX)]),
            ("adc rax,rbx 64", vec![0x48, 0x11, modrm(RBX, RAX)]),
            ("sub rax,rbx 64", vec![0x48, 0x29, modrm(RBX, RAX)]),
            ("sbb rbx,rax 64", vec![0x48, 0x1B, modrm(RAX, RBX)]),
            ("cmp rax,rbx 64", vec![0x48, 0x39, modrm(RBX, RAX)]),
            ("cmp ax,cx 16", vec![0x66, 0x39, modrm(RCX, RAX)]),
            ("and rax,rbx 64", vec![0x48, 0x21, modrm(RBX, RAX)]),
            ("or edx,ecx 32", vec![0x09, modrm(RCX, RDX)]),
            ("test rax,rbx 64", vec![0x48, 0x85, modrm(RBX, RAX)]),
            ("inc rax 64", vec![0x48, 0xFF, modrm(0, RAX)]),
            ("dec rax 64", vec![0x48, 0xFF, modrm(1, RAX)]),
            ("neg rax 64", vec![0x48, 0xF7, modrm(3, RAX)]),
            ("not rax 64", vec![0x48, 0xF7, modrm(2, RAX)]),
            ("movzx rax,bl", vec![0x48, 0x0F, 0xB6, modrm(RAX, RBX)]),
            ("movzx eax,bl", vec![0x0F, 0xB6, modrm(RAX, RBX)]),
            ("movsx rax,bl", vec![0x48, 0x0F, 0xBE, modrm(RAX, RBX)]),
            ("movsxd rax,ebx", vec![0x48, 0x63, modrm(RAX, RBX)]),
            ("nop via step only", vec![0x90]),
        ]
    }

    #[test]
    fn fast_reg_ops_match_execute_on_identical_state() {
        for (name, bytes) in reg_op_cases() {
            if name.contains("step only") {
                continue;
            }
            for all_flags in [false, true] {
                assert_fast_matches_execute(&bytes, all_flags);
            }
        }
        // Extended-reg MOV source (REX.R): mov rax, r8 is
        // 4C 89 C0-shaped; encode directly: REX.W+R=0x4C, 89,
        // modrm reg=000 (+R -> r8), rm=rax(000) -> modrm 0xC0.
        for all_flags in [false, true] {
            assert_fast_matches_execute(&[0x4C, 0x89, 0xC0], all_flags);
        }
    }

    #[test]
    fn fast_path_declines_memory_operands_and_step_still_executes() {
        // mov rax, [rbx]: memory source must decline the fast path
        // (no watch side effect, cpu untouched) and execute via
        // `x86_exec` through `step`.
        let data_base = 0x4000_0000u64;
        let mut memory = memory_with_code(&[0x48, 0x8B, 0x03, 0xF4]);
        memory
            .map_region(data_base, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("data region");
        memory
            .write_u64(data_base, 0x1122_3344_5566_7788)
            .expect("data bytes");
        let mut cpu = setup_cpu(false);
        cpu.gpr[Register::Rbx as usize] = data_base;
        let insn = decode(CODE_BASE, |address| memory.fetch_instruction_byte(address))
            .expect("mov rax,[rbx] decodes");
        let mut interp = Interpreter::new(cpu.clone(), &mut memory, 16);
        assert_eq!(interp.fast_reg_op(&insn), None);
        assert_eq!(interp.cpu, cpu, "declined fast path must not mutate");
        let result = interp.run();
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(interp.cpu.get(Register::Rax), 0x1122_3344_5566_7788);
    }

    #[test]
    fn nop_and_push_fall_through_step_correctly() {
        // 90 (nop); 50 (push rax); 48 8B 0C 24? not needed: halt.
        // push is not a fast-path op, so this also pins the fallback.
        let mut memory = memory_with_code(&[0x90, 0x50, 0x58, 0xF4]);
        let mut cpu = setup_cpu(false);
        cpu.gpr[Register::Rax as usize] = 0xCAFE;
        let rsp0 = cpu.get(Register::Rsp);
        let mut interp = Interpreter::new(cpu, &mut memory, 16);
        let result = interp.run();
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(result.instructions_executed, 4);
        // push rax; pop rax restores both rax and rsp.
        assert_eq!(interp.cpu.get(Register::Rax), 0xCAFE);
        assert_eq!(interp.cpu.get(Register::Rsp), rsp0);
    }

    /// Shifts/rotates (1/CL/imm8 counts, incl. masked-count-zero and
    /// 16-bit width-or-more counts), double shifts, and one-/two-
    /// operand multiply (incl. imm forms and the 8-bit AX write) take
    /// the fast path with state identical to `x86_exec::execute`.
    #[test]
    fn shift_and_multiply_fast_paths_match_execute_on_identical_state() {
        const RAX: u8 = 0;
        const RCX: u8 = 1;
        const RDX: u8 = 2;
        const RBX: u8 = 3;
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("shl rax,3", vec![0x48, 0xC1, modrm(4, RAX), 0x03]),
            ("shl al,1", vec![0xC0, modrm(4, RAX), 0x01]),
            (
                "shl ax,20 width-or-more",
                vec![0x66, 0xC1, modrm(4, RAX), 20],
            ),
            ("shl r8,2", vec![0x49, 0xC1, modrm(4, RAX), 0x02]),
            ("shr rbx,cl", vec![0x48, 0xD3, modrm(5, RBX)]),
            ("shr ah,cl", vec![0xD2, 0xEC]),
            ("sar rcx,1", vec![0x48, 0xD1, modrm(7, RCX)]),
            ("sar eax,31", vec![0xC1, modrm(7, RAX), 0x1F]),
            ("rol rdx,5", vec![0x48, 0xC1, modrm(0, RDX), 0x05]),
            ("ror rax,cl", vec![0x48, 0xD3, modrm(1, RAX)]),
            ("rcl rax,1", vec![0x48, 0xD1, modrm(2, RAX)]),
            ("rcr rax,7", vec![0x48, 0xC1, modrm(3, RAX), 0x07]),
            ("shl eax,0 count-zero", vec![0xC1, modrm(4, RAX), 0x00]),
            (
                "shld rax,rbx,7",
                vec![0x48, 0x0F, 0xA4, modrm(RBX, RAX), 0x07],
            ),
            ("shrd rcx,rdx,cl", vec![0x48, 0x0F, 0xAD, modrm(RDX, RCX)]),
            (
                "shld eax,ecx,0 count-zero",
                vec![0x0F, 0xA4, modrm(RCX, RAX), 0x00],
            ),
            ("mul rbx", vec![0x48, 0xF7, modrm(4, RBX)]),
            ("mul bl", vec![0xF6, modrm(4, RBX)]),
            ("mul ax", vec![0x66, 0xF7, modrm(4, RAX)]),
            ("imul rbx", vec![0x48, 0xF7, modrm(5, RBX)]),
            ("imul rax,rbx", vec![0x48, 0x0F, 0xAF, modrm(RAX, RBX)]),
            ("imul eax,ebx", vec![0x0F, 0xAF, modrm(RAX, RBX)]),
            ("imul rax,rbx,-3", vec![0x48, 0x6B, modrm(RAX, RBX), 0xFD]),
            (
                "imul rax,rbx,imm32",
                vec![0x48, 0x69, modrm(RAX, RBX), 0x78, 0x56, 0x34, 0x12],
            ),
        ];
        for (name, bytes) in cases {
            for all_flags in [false, true] {
                assert_fast_matches_execute(&bytes, all_flags);
            }
            let _ = name;
        }

        // Memory-operand shifts and unimplemented DIV decline without
        // touching state (the declined insn then runs via `x86_exec`).
        for bytes in [&[0x48, 0xC1, 0x23, 0x01][..], &[0x48, 0xF7, 0xF0][..]] {
            let cpu = setup_cpu(true);
            let mut memory = memory_with_code(bytes);
            let insn = decode(CODE_BASE, |address| memory.fetch_instruction_byte(address))
                .expect("decline-case bytes decode");
            let mut interp = Interpreter::new(cpu.clone(), &mut memory, 16);
            assert_eq!(interp.fast_reg_op(&insn), None, "must decline {bytes:02x?}");
            assert_eq!(interp.cpu, cpu, "declined fast path must not mutate");
        }
    }

    #[test]
    fn dbt_fallback_histogram_mirror_round_trips() {
        let mut totals = [0u64; crate::dbt::FALLBACK_HISTOGRAM_CLASSES];
        for (index, total) in totals.iter_mut().enumerate() {
            *total = (index as u64 + 1) * 17;
        }
        super::publish_dbt_fallback_histogram(&totals);
        assert_eq!(super::dbt_fallback_histogram_snapshot(), totals);
        // Leave the process-global clean for any later reader in-process.
        super::publish_dbt_fallback_histogram(&[0; crate::dbt::FALLBACK_HISTOGRAM_CLASSES]);
    }
}

#[cfg(test)]
mod bink_writeback_tests {
    use super::{
        BinkPlaneSpan, Interpreter, apply_bink_writeback_spans, bink_writeback_watch_enabled_value,
        drain_bink_writeback_spans, drain_bink_writeback_spans_locked,
        force_bink_writeback_watch_enabled_for_test, snapshot_bink_writeback_planes,
        take_bink_writeback_spans,
    };
    use crate::cpu::{CpuState, ExitReason, Register};
    use crate::memory::{GuestMemory, MemoryPermissions};

    const FUNC_VA: u64 = 0x1453_2F140;
    const FUNC_REGION: u64 = 0x1453_2F000;
    // Near the function region so the caller's rel32 reaches it.
    const CALLER_BASE: u64 = 0x145300000;
    const PLAYER: u64 = 0x500000;
    const PLANE0_BUFFER: u64 = 0x600000;
    const PLANE3_BUFFER: u64 = 0x610000;
    const ALLOC: u64 = 0x620000;
    const STACK_BASE: u64 = 0x8000000;

    /// Memory with the writeback function (trap bytes + balanced
    /// prologue/epilogue + `ret`), a caller (`mov rcx, PLAYER; call func;
    /// hlt`) and a player whose set 1 has present planes 0 and 3 only.
    fn writeback_memory(state: u32, trap_ok: bool) -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(FUNC_REGION, 0x2000, MemoryPermissions::READ_WRITE_EXECUTE)
            .expect("func region");
        let mut func = vec![
            0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20, // trap: push rsi/rdi/rbx; sub rsp,0x20
            0x48, 0x83, 0xC4, 0x20, // add rsp,0x20
            0x5B, 0x5F, 0x5E, 0xC3, // pop rbx; pop rdi; pop rsi; ret
        ];
        if !trap_ok {
            // Swap the first two pushes: still stack-balanced (the `ret`
            // works) but the trap bytes no longer match, so the build
            // gate must stay dormant.
            func[0] = 0x57;
            func[1] = 0x56;
        }
        memory.write_bytes(FUNC_VA, &func).expect("func bytes");

        memory
            .map_region(CALLER_BASE, 0x1000, MemoryPermissions::READ_WRITE_EXECUTE)
            .expect("caller region");
        let mut caller = vec![0x48, 0xB9];
        caller.extend_from_slice(&PLAYER.to_le_bytes());
        let rel = (i64::try_from(FUNC_VA).expect("func fits i64")
            - i64::try_from(CALLER_BASE + 15).expect("caller fits i64")) as i32;
        caller.push(0xE8);
        caller.extend_from_slice(&rel.to_le_bytes());
        caller.push(0xF4); // hlt
        memory
            .write_bytes(CALLER_BASE, &caller)
            .expect("caller bytes");

        memory
            .map_region(PLAYER, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("player region");
        memory.write_u32(PLAYER + 108, 1).expect("set index");
        // Set 1 starts at +112 + 80; plane stride 16, buffer@+0, alloc@+8.
        let set1 = PLAYER + 112 + 80;
        let plane = |memory: &mut GuestMemory, index: u64, buffer: u64, alloc: u64| {
            let desc = set1 + index * 16;
            memory.write_u64(desc, buffer).expect("plane buffer");
            memory.write_u64(desc + 8, alloc).expect("plane alloc");
        };
        plane(&mut memory, 0, PLANE0_BUFFER, ALLOC);
        plane(&mut memory, 1, 0, ALLOC); // absent: no buffer
        plane(&mut memory, 2, PLANE0_BUFFER, 0); // absent: no alloc
        plane(&mut memory, 3, PLANE3_BUFFER, ALLOC);
        plane(&mut memory, 4, 0, 0); // absent: both zero
        // Distinct pitches at descriptor +12 (the `plane` helper's u64
        // alloc write leaves the pitch half zero): full-width plane 0
        // vs half-width plane 3, so span pitch propagation is asserted.
        memory.write_u32(set1 + 12, 1920).expect("plane0 pitch");
        memory.write_u32(set1 + 48 + 12, 960).expect("plane3 pitch");
        memory.write_bytes(PLAYER + 408, &[0]).expect("no_textures");
        memory.write_u32(PLAYER + 452, state).expect("state");

        for base in [PLANE0_BUFFER, PLANE3_BUFFER, ALLOC] {
            memory
                .map_region(base, 0x1000, MemoryPermissions::READ_WRITE)
                .expect("plane buffer region");
        }
        memory
            .map_region(STACK_BASE, 0x10000, MemoryPermissions::READ_WRITE)
            .expect("stack region");
        memory
    }

    fn run_caller(memory: &mut GuestMemory) -> u64 {
        force_bink_writeback_watch_enabled_for_test();
        let _ = take_bink_writeback_spans();
        let cpu = CpuState::new(CALLER_BASE, STACK_BASE + 0x8000);
        let mut interp = Interpreter::new(cpu, memory, 64);
        let result = interp.run();
        assert_eq!(result.exit_reason, ExitReason::Halt);
        interp.cpu.get(Register::Rcx)
    }

    #[test]
    fn return_watch_snapshots_present_planes_after_original_returns() {
        let mut memory = writeback_memory(9, true);
        let rcx = run_caller(&mut memory);
        assert_eq!(rcx, PLAYER);
        assert_eq!(
            take_bink_writeback_spans(),
            vec![
                BinkPlaneSpan {
                    address: PLANE0_BUFFER,
                    len: 1,
                    pitch: 1920,
                    plane: 0,
                },
                BinkPlaneSpan {
                    address: PLANE3_BUFFER,
                    len: 1,
                    pitch: 960,
                    plane: 3,
                },
            ]
        );
        assert!(
            take_bink_writeback_spans().is_empty(),
            "drain empties the queue"
        );
    }

    #[test]
    fn watch_env_opt_out_is_exactly_zero() {
        use std::ffi::OsStr;
        // Default on (unset), opt out only with exactly "0"; any other
        // value (including empty) keeps the watch on.
        assert!(bink_writeback_watch_enabled_value(None));
        assert!(!bink_writeback_watch_enabled_value(Some(OsStr::new("0"))));
        assert!(bink_writeback_watch_enabled_value(Some(OsStr::new("1"))));
        assert!(bink_writeback_watch_enabled_value(Some(OsStr::new(""))));
    }

    #[test]
    fn snapshot_keeps_only_no_textures_gate() {
        // State is diagnostic only (P1-3): a not-yet-playing player
        // (state != 9) still snapshots its present planes, so an early
        // feed is not dropped before the player reaches state 9.
        let memory = writeback_memory(8, true);
        assert_eq!(snapshot_bink_writeback_planes(&memory, PLAYER).len(), 2);
        let mut memory = writeback_memory(9, true);
        assert_eq!(snapshot_bink_writeback_planes(&memory, PLAYER).len(), 2);
        // State is a byte at +452: nonzero bytes at +453..455 do not
        // change the snapshot either way.
        memory
            .write_bytes(PLAYER + 452, &[9, 0xFF, 0x7F, 0xAB])
            .expect("state bytes");
        assert_eq!(snapshot_bink_writeback_planes(&memory, PLAYER).len(), 2);
        // Alloc is a u32 at descriptor +8: zero alloc with nonzero pitch
        // (+12) is absent; nonzero alloc with nonzero pitch is present.
        let plane0 = PLAYER + 112 + 80;
        memory.write_u32(plane0 + 8, 0).expect("alloc zero");
        memory.write_u32(plane0 + 12, 1920).expect("pitch nonzero");
        assert_eq!(snapshot_bink_writeback_planes(&memory, PLAYER).len(), 1);
        memory.write_u32(plane0 + 8, 1).expect("alloc nonzero");
        assert_eq!(snapshot_bink_writeback_planes(&memory, PLAYER).len(), 2);
        // `no_textures` remains the sanity gate: nonzero fails closed.
        memory
            .write_bytes(PLAYER + 408, &[1])
            .expect("no_textures on");
        assert!(snapshot_bink_writeback_planes(&memory, PLAYER).is_empty());
        memory
            .write_bytes(PLAYER + 408, &[0])
            .expect("no_textures off");
        // The current-set field is diagnostic only (P1-3): an
        // out-of-range `set` no longer drops the snapshot; all sets
        // < 3 are scanned instead (here only set 1 has present planes,
        // and plane 0's alloc was restored above).
        memory.write_u32(PLAYER + 108, 3).expect("set 3");
        assert_eq!(snapshot_bink_writeback_planes(&memory, PLAYER).len(), 2);
        assert!(snapshot_bink_writeback_planes(&memory, 0).is_empty());
    }

    /// P1-3 (1): one snapshot covers every plane set < 3, not only the
    /// set named by the player's current-set field — plane buffers in
    /// sets 0 and 2 queue alongside the current set's planes (set-major,
    /// then plane slot), even when the current-set field is out of range.
    #[test]
    fn snapshot_covers_all_plane_sets_not_only_current() {
        const SET0_PLANE1_BUFFER: u64 = 0x630000;
        const SET2_PLANE4_BUFFER: u64 = 0x640000;
        let mut memory = writeback_memory(9, true);
        for base in [SET0_PLANE1_BUFFER, SET2_PLANE4_BUFFER] {
            memory
                .map_region(base, 0x1000, MemoryPermissions::READ_WRITE)
                .expect("extra plane buffer region");
        }
        // Set 0 plane 1 and set 2 plane 4 (descriptor: buffer@+0,
        // alloc u64@+8, mirroring the fixture's plane helper).
        let set0_plane1 = PLAYER + 112 + 16;
        memory
            .write_u64(set0_plane1, SET0_PLANE1_BUFFER)
            .expect("set0 plane1 buffer");
        memory
            .write_u64(set0_plane1 + 8, ALLOC)
            .expect("set0 plane1 alloc");
        let set2_plane4 = PLAYER + 112 + 2 * 80 + 4 * 16;
        memory
            .write_u64(set2_plane4, SET2_PLANE4_BUFFER)
            .expect("set2 plane4 buffer");
        memory
            .write_u64(set2_plane4 + 8, ALLOC)
            .expect("set2 plane4 alloc");
        // Current-set field points nowhere valid; it must not gate.
        memory.write_u32(PLAYER + 108, 3).expect("set 3");
        assert_eq!(
            snapshot_bink_writeback_planes(&memory, PLAYER),
            vec![
                BinkPlaneSpan {
                    address: SET0_PLANE1_BUFFER,
                    len: 1,
                    pitch: 0,
                    plane: 1,
                },
                BinkPlaneSpan {
                    address: PLANE0_BUFFER,
                    len: 1,
                    pitch: 1920,
                    plane: 0,
                },
                BinkPlaneSpan {
                    address: PLANE3_BUFFER,
                    len: 1,
                    pitch: 960,
                    plane: 3,
                },
                BinkPlaneSpan {
                    address: SET2_PLANE4_BUFFER,
                    len: 1,
                    pitch: 0,
                    plane: 4,
                },
            ]
        );
    }

    /// P1-3 (2): the interpreter return watch queues present planes
    /// even before the player reaches the playing state (state != 9),
    /// so an early frame is not dropped until the post-slice drain.
    #[test]
    fn return_watch_queues_planes_before_playing_state() {
        let mut memory = writeback_memory(8, true);
        run_caller(&mut memory);
        assert_eq!(
            take_bink_writeback_spans(),
            vec![
                BinkPlaneSpan {
                    address: PLANE0_BUFFER,
                    len: 1,
                    pitch: 1920,
                    plane: 0,
                },
                BinkPlaneSpan {
                    address: PLANE3_BUFFER,
                    len: 1,
                    pitch: 960,
                    plane: 3,
                },
            ]
        );
    }

    #[test]
    fn trap_byte_mismatch_keeps_watch_dormant() {
        let mut memory = writeback_memory(9, false);
        run_caller(&mut memory);
        assert!(take_bink_writeback_spans().is_empty());
    }

    #[test]
    fn apply_spans_bumps_only_overlapping_guest_write_epochs() {
        let mut graphics = crate::graphics::GraphicsContext::new();
        let device = graphics.create_device().expect("device");
        let handle = graphics
            .create_committed_texture2d(
                device,
                2,
                2,
                28,
                crate::graphics::ResourceStates::COMMON,
                Some(PLANE0_BUFFER),
            )
            .expect("guest-backed texture");
        assert_eq!(graphics.guest_write_epoch(handle), Some(0));
        // `feed_bink_plane` reads the plane through guest memory; an empty
        // address space leaves that feed unresolved (logged once), which
        // does not affect the epoch bumps this test asserts.
        let memory = GuestMemory::new();
        let bumped = apply_bink_writeback_spans(
            &mut graphics,
            &memory,
            &[
                BinkPlaneSpan {
                    address: PLANE0_BUFFER,
                    len: 1,
                    pitch: 0,
                    plane: 0,
                },
                BinkPlaneSpan {
                    address: 0x700000,
                    len: 16,
                    pitch: 0,
                    plane: 0,
                },
            ],
        );
        assert_eq!(bumped, vec![handle]);
        assert_eq!(graphics.guest_write_epoch(handle), Some(1));
    }

    /// The scheduler-turn drain wiring: spans queued by the interpreter
    /// return watch during a slice are applied to the graphics context
    /// (bumping both present planes' epochs), and a second drain with an
    /// empty queue bumps nothing.
    #[test]
    fn drain_applies_queued_interpreter_spans_to_graphics() {
        let mut memory = writeback_memory(9, true);
        run_caller(&mut memory);

        let mut graphics = crate::graphics::GraphicsContext::new();
        let device = graphics.create_device().expect("device");
        let backing = |graphics: &mut crate::graphics::GraphicsContext, base| {
            graphics
                .create_committed_texture2d(
                    device,
                    2,
                    2,
                    28,
                    crate::graphics::ResourceStates::COMMON,
                    Some(base),
                )
                .expect("guest-backed texture")
        };
        let plane0 = backing(&mut graphics, PLANE0_BUFFER);
        let plane3 = backing(&mut graphics, PLANE3_BUFFER);
        let graphics = std::sync::Mutex::new(graphics);

        let mut bumped = drain_bink_writeback_spans(&graphics, &memory);
        bumped.sort_by_key(|handle| handle.to_u64());
        let mut want = vec![plane0, plane3];
        want.sort_by_key(|handle| handle.to_u64());
        assert_eq!(bumped, want);
        {
            let held = graphics.lock().unwrap();
            assert_eq!(held.guest_write_epoch(plane0), Some(1));
            assert_eq!(held.guest_write_epoch(plane3), Some(1));
        }

        assert!(drain_bink_writeback_spans(&graphics, &memory).is_empty());
        let held = graphics.lock().unwrap();
        assert_eq!(held.guest_write_epoch(plane0), Some(1));
        assert_eq!(held.guest_write_epoch(plane3), Some(1));
    }

    /// Fence-offlock analogue (the native reference port beta #1075): while the
    /// graphics lock is held elsewhere, the drain must not block and
    /// must not lose the queued spans — it returns empty with both
    /// epochs untouched, and a later drain (lock free) applies them.
    #[test]
    fn drain_defers_queued_spans_while_graphics_lock_is_held() {
        let mut memory = writeback_memory(9, true);
        run_caller(&mut memory);

        let mut graphics = crate::graphics::GraphicsContext::new();
        let device = graphics.create_device().expect("device");
        let backing = |graphics: &mut crate::graphics::GraphicsContext, base| {
            graphics
                .create_committed_texture2d(
                    device,
                    2,
                    2,
                    28,
                    crate::graphics::ResourceStates::COMMON,
                    Some(base),
                )
                .expect("guest-backed texture")
        };
        let plane0 = backing(&mut graphics, PLANE0_BUFFER);
        let plane3 = backing(&mut graphics, PLANE3_BUFFER);
        let graphics = std::sync::Mutex::new(graphics);

        // Same-thread holder: `try_lock` in the drain sees contention
        // exactly as a long-held lock on another host thread would.
        // Epochs are checked through the holder itself, with no second
        // lock acquisition needed.
        let held = graphics.lock().unwrap();
        assert!(
            drain_bink_writeback_spans(&graphics, &memory).is_empty(),
            "contended drain defers instead of blocking"
        );
        assert_eq!(held.guest_write_epoch(plane0), Some(0));
        assert_eq!(held.guest_write_epoch(plane3), Some(0));
        drop(held);

        let mut bumped = drain_bink_writeback_spans(&graphics, &memory);
        bumped.sort_by_key(|handle| handle.to_u64());
        let mut want = vec![plane0, plane3];
        want.sort_by_key(|handle| handle.to_u64());
        assert_eq!(bumped, want, "deferred spans drain once the lock frees");
        let held = graphics.lock().unwrap();
        assert_eq!(held.guest_write_epoch(plane0), Some(1));
        assert_eq!(held.guest_write_epoch(plane3), Some(1));
    }

    /// P1-3 (3): the locked drain hook applies spans queued during a
    /// slice directly to an already-locked graphics context (the
    /// PresentX-entry shape, where the `try_lock` drain would defer),
    /// empties the queue, and is a no-op on a second call.
    #[test]
    fn locked_drain_applies_queued_spans_to_held_graphics() {
        let mut memory = writeback_memory(9, true);
        run_caller(&mut memory);

        let mut graphics = crate::graphics::GraphicsContext::new();
        let device = graphics.create_device().expect("device");
        let backing = |graphics: &mut crate::graphics::GraphicsContext, base| {
            graphics
                .create_committed_texture2d(
                    device,
                    2,
                    2,
                    28,
                    crate::graphics::ResourceStates::COMMON,
                    Some(base),
                )
                .expect("guest-backed texture")
        };
        let plane0 = backing(&mut graphics, PLANE0_BUFFER);
        let plane3 = backing(&mut graphics, PLANE3_BUFFER);

        let mut bumped = drain_bink_writeback_spans_locked(&mut graphics, &memory);
        bumped.sort_by_key(|handle| handle.to_u64());
        let mut want = vec![plane0, plane3];
        want.sort_by_key(|handle| handle.to_u64());
        assert_eq!(bumped, want);
        assert_eq!(graphics.guest_write_epoch(plane0), Some(1));
        assert_eq!(graphics.guest_write_epoch(plane3), Some(1));
        assert!(take_bink_writeback_spans().is_empty());

        assert!(drain_bink_writeback_spans_locked(&mut graphics, &memory).is_empty());
        assert_eq!(graphics.guest_write_epoch(plane0), Some(1));
        assert_eq!(graphics.guest_write_epoch(plane3), Some(1));
    }
}

impl From<DecodeError<MemoryError>> for ExitReason {
    fn from(error: DecodeError<MemoryError>) -> Self {
        match error {
            DecodeError::Fetch(fault) => Self::MemoryFault(fault),
            DecodeError::Unsupported(byte) => Self::IllegalInstruction(byte),
            // Intel SDM Vol. 3A, 7.15: exceeding the 15-byte limit is #GP(0).
            DecodeError::TooLong => Self::GeneralProtection,
        }
    }
}
