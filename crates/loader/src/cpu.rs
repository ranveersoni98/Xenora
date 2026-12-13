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
        }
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
/// Layout/gates, from the larp evidence supplied with the task (struct
/// field widths are the natural reading of that shorthand and every check
/// fails closed to "no spans" on an unreadable field): player frames are
/// gated, in order, on `no_textures` (byte at +408, must be 0), `state`
/// (u32 at +452, must be 9 = playing) and `set` (u32 at +108, must be
/// < 3). Plane descriptors live in sets based at player +112, stride 80
/// per set and 16 per plane (hence 5 slots per set; slots beyond the real
/// plane count are filtered by the same nonzero predicate). A plane is
/// present iff `buffer` (u64 at descriptor +0) and `alloc` (u64 at
/// descriptor +8) are both nonzero and the buffer is readable.
pub(crate) const BINK_WRITEBACK_RVA: u64 = 0x0532_F140;
/// Preferred image base of the observed build (VA 0x14532F140 at RVA above).
const BINK_WRITEBACK_PREFERRED_VA: u64 = 0x1453_2F140;
/// Entry bytes of the observed build: `push rsi; push rdi; push rbx; sub rsp, 0x20`.
const BINK_WRITEBACK_TRAP: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20];
const BINK_PLAYER_SET_OFFSET: u64 = 108;
const BINK_PLAYER_SETS_OFFSET: u64 = 112;
const BINK_PLAYER_NO_TEXTURES_OFFSET: u64 = 408;
const BINK_PLAYER_STATE_OFFSET: u64 = 452;
const BINK_PLAYER_STATE_PLAYING: u32 = 9;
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BinkPlaneSpan {
    pub address: u64,
    pub len: u64,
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

/// The intercept is opt-in via `XENORA_BINK_WRITEBACK_WATCH` (presence) and
/// dormant otherwise, so the per-instruction check is one atomic load.
pub(crate) fn bink_writeback_watch_enabled() -> bool {
    if BINK_WATCH_ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    // Disabled steady state: one atomic load plus the latched probe
    // (the previous form re-loaded the atomic a second time here).
    let probed = *BINK_WATCH_PROBED
        .get_or_init(|| std::env::var_os("XENORA_BINK_WRITEBACK_WATCH").is_some());
    if probed {
        BINK_WATCH_ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    probed
}

#[cfg(test)]
pub(crate) fn force_bink_writeback_watch_enabled_for_test() {
    BINK_WATCH_ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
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

/// Snapshot the player's currently-selected set's present planes.
///
/// Gates apply in order — `no_textures` byte at +408 must be 0, `state`
/// u32 at +452 must be 9 (playing), `set` u32 at +108 must be < 3 — then
/// each plane descriptor (sets at +112, set stride 80, plane stride 16) is
/// read with `read_bytes`; a plane is present iff buffer (+0) and alloc
/// (+8) are nonzero and one byte at the buffer is readable. Any unreadable
/// field fails closed to no spans for that gate/plane. Read-only: guest
/// memory and register state are never modified.
pub(crate) fn snapshot_bink_writeback_planes(
    memory: &GuestMemory,
    player: u64,
) -> Vec<BinkPlaneSpan> {
    if player == 0 {
        return Vec::new();
    }
    let no_textures = player
        .checked_add(BINK_PLAYER_NO_TEXTURES_OFFSET)
        .and_then(|at| {
            let mut byte = [0u8; 1];
            memory.read_bytes(at, &mut byte).ok().map(|()| byte[0])
        });
    if no_textures != Some(0) {
        return Vec::new();
    }
    if bink_read_u32(memory, player, BINK_PLAYER_STATE_OFFSET) != Some(BINK_PLAYER_STATE_PLAYING) {
        return Vec::new();
    }
    let Some(set) = bink_read_u32(memory, player, BINK_PLAYER_SET_OFFSET) else {
        return Vec::new();
    };
    if set >= 3 {
        return Vec::new();
    }
    let Some(set_base) = player
        .checked_add(BINK_PLAYER_SETS_OFFSET)
        .and_then(|base| base.checked_add(u64::from(set) * BINK_SET_STRIDE))
    else {
        return Vec::new();
    };
    let mut spans = Vec::new();
    for plane in 0..BINK_PLANES_PER_SET {
        let Some(desc) = set_base.checked_add(plane * BINK_PLANE_STRIDE) else {
            continue;
        };
        let mut bytes = [0u8; 16];
        if memory.read_bytes(desc, &mut bytes).is_err() {
            continue;
        }
        let buffer = u64::from_le_bytes(bytes[0..8].try_into().expect("8 buffer bytes"));
        let alloc = u64::from_le_bytes(bytes[8..16].try_into().expect("8 alloc bytes"));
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
        });
    }
    spans
}

/// Drain spans queued by the interpreter return watch. The scheduler
/// turn drain ([`drain_bink_writeback_spans`]) is the production caller;
/// tests may also take spans directly.
pub(crate) fn take_bink_writeback_spans() -> Vec<BinkPlaneSpan> {
    BINK_WRITEBACK_SPANS.with(|queue| queue.borrow_mut().drain(..).collect())
}

/// Drain every queued writeback span into `graphics`, bumping the
/// guest-write epoch of each overlapping guest-backed resource via
/// [`apply_bink_writeback_spans`]. Returns the bumped handles. An empty
/// queue returns immediately without locking the graphics context, so
/// the per-slice call site pays one thread-local peek in the common
/// case where no watch return fired.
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
pub(crate) fn drain_bink_writeback_spans(
    graphics: &std::sync::Mutex<crate::graphics::GraphicsContext>,
) -> Vec<crate::graphics::GraphicsHandle> {
    let queued = BINK_WRITEBACK_SPANS.with(|queue| !queue.borrow().is_empty());
    if !queued {
        return Vec::new();
    }
    let spans = take_bink_writeback_spans();
    let mut graphics = graphics.lock().unwrap_or_else(|e| e.into_inner());
    apply_bink_writeback_spans(&mut graphics, &spans)
}

/// Apply queued/fresh Bink plane spans to a graphics context: each span
/// bumps the guest-write epoch of overlapping guest-backed resources via
/// [`crate::graphics::GraphicsContext::note_guest_write`], which is what
/// invalidates sampled-texture cache entries keyed on
/// `(handle, guest_write_epoch)`. Returns the bumped handles (unordered,
/// one entry per span-resource hit).
///
/// Limit: neither the interpreter step nor the DBT dispatcher owns a
/// `GraphicsContext` (it lives behind the services layer), so this cannot
/// be invoked synchronously at the return watch. The watch therefore
/// queues spans for the scheduler-turn drain
/// ([`drain_bink_writeback_spans`]), from both the interpreter step and
/// DBT dispatcher block entries.
pub(crate) fn apply_bink_writeback_spans(
    graphics: &mut crate::graphics::GraphicsContext,
    spans: &[BinkPlaneSpan],
) -> Vec<crate::graphics::GraphicsHandle> {
    let mut bumped = Vec::new();
    for span in spans {
        bumped.extend(graphics.note_guest_write(span.address, span.len));
    }
    bumped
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

/// Bounded software interpreter for x86-64 instructions.
pub struct Interpreter<'a> {
    pub cpu: CpuState,
    pub memory: &'a mut GuestMemory,
    pub max_instructions: usize,
    pub instructions_executed: usize,
}

impl<'a> Interpreter<'a> {
    pub fn new(cpu: CpuState, memory: &'a mut GuestMemory, max_instructions: usize) -> Self {
        Self {
            cpu,
            memory,
            max_instructions,
            instructions_executed: 0,
        }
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
    pub fn step(&mut self) -> Result<Option<ExitReason>, ExitReason> {
        if bink_writeback_watch_enabled() {
            bink_writeback_before_block(&self.cpu, self.memory);
        }
        let rip = self.cpu.rip;
        // When a dense executable region holds a maximum-length instruction
        // at RIP, fetch from its slice instead of rescanning the region
        // table for every byte; the bytewise path is unchanged otherwise.
        let insn = if let Some(code) = self.memory.instruction_bytes(rip) {
            decode(rip, |address| {
                let index = address.wrapping_sub(rip) as usize;
                code.get(index)
                    .copied()
                    .ok_or(MemoryError::UnmappedAddress(address))
            })
        } else {
            let memory = &*self.memory;
            decode(rip, |address| memory.fetch_instruction_byte(address))
        }
        .map_err(ExitReason::from)?;
        x86_exec::execute(&mut self.cpu, self.memory, &insn)
    }
}

#[cfg(test)]
mod bink_writeback_tests {
    use super::{
        BinkPlaneSpan, Interpreter, apply_bink_writeback_spans, drain_bink_writeback_spans,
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
                    len: 1
                },
                BinkPlaneSpan {
                    address: PLANE3_BUFFER,
                    len: 1
                },
            ]
        );
        assert!(
            take_bink_writeback_spans().is_empty(),
            "drain empties the queue"
        );
    }

    #[test]
    fn snapshot_gates_fail_closed_in_order() {
        // state != 9 (not playing): no planes, both via snapshot and watch.
        let memory = writeback_memory(8, true);
        assert!(snapshot_bink_writeback_planes(&memory, PLAYER).is_empty());
        let mut memory = writeback_memory(9, true);
        assert_eq!(snapshot_bink_writeback_planes(&memory, PLAYER).len(), 2);
        memory
            .write_bytes(PLAYER + 408, &[1])
            .expect("no_textures on");
        assert!(snapshot_bink_writeback_planes(&memory, PLAYER).is_empty());
        memory
            .write_bytes(PLAYER + 408, &[0])
            .expect("no_textures off");
        memory.write_u32(PLAYER + 108, 3).expect("set 3");
        assert!(snapshot_bink_writeback_planes(&memory, PLAYER).is_empty());
        assert!(snapshot_bink_writeback_planes(&memory, 0).is_empty());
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
        let bumped = apply_bink_writeback_spans(
            &mut graphics,
            &[
                BinkPlaneSpan {
                    address: PLANE0_BUFFER,
                    len: 1,
                },
                BinkPlaneSpan {
                    address: 0x700000,
                    len: 16,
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

        let mut bumped = drain_bink_writeback_spans(&graphics);
        bumped.sort_by_key(|handle| handle.to_u64());
        let mut want = vec![plane0, plane3];
        want.sort_by_key(|handle| handle.to_u64());
        assert_eq!(bumped, want);
        {
            let held = graphics.lock().unwrap();
            assert_eq!(held.guest_write_epoch(plane0), Some(1));
            assert_eq!(held.guest_write_epoch(plane3), Some(1));
        }

        assert!(drain_bink_writeback_spans(&graphics).is_empty());
        let held = graphics.lock().unwrap();
        assert_eq!(held.guest_write_epoch(plane0), Some(1));
        assert_eq!(held.guest_write_epoch(plane3), Some(1));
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
