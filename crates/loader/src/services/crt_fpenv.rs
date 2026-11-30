// SPDX-License-Identifier: GPL-3.0-or-later

//! Universal CRT floating-point rounding-mode services.
//!
//! Microsoft's `fegetround`/`fesetround` contract names four modern `FE_*`
//! values: nearest is 0, downward 0x100, upward 0x200 and toward zero 0x300.
//! They translate exactly to the x86 MXCSR rounding-control encoding in bits
//! 14:13 (nearest, down, up and toward zero). The service therefore keeps no
//! shadow state: the query reads the calling guest thread's architectural
//! MXCSR, and a successful setter changes only those two bits. An invalid
//! `int` value returns nonzero and leaves the whole register unchanged.
//!
//! This is deliberately partial. The x87 control word and propagation into
//! CRT formatters and CRT math services are outside this change. Guest SSE
//! instructions already honor the register through the shared soft-float
//! implementation, so CVTSD2SI and the arithmetic that model MXCSR observe a
//! mode as soon as it is set.

use crate::cpu::{CpuState, ExitReason};
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;

const UCRT: &str = "ucrtbase.dll";
const RUNTIME_API: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
const ROUNDING_MASK: u32 = 3 << 13;
const ROUNDING_SHIFT: u32 = 13;
/// The public FE values carry the same encoding eight bits higher.
const CRT_MODE_SHIFT: u32 = 8;

fn control(mode: u32) -> Option<u32> {
    // Windows SDK 10 version 14393 and later: downward is 0x100 and upward
    // 0x200. Only the low 32 bits of the Win64 argument are the int.
    match mode {
        0x000 => Some(0),
        0x100 => Some(1 << ROUNDING_SHIFT),
        0x200 => Some(2 << ROUNDING_SHIFT),
        0x300 => Some(3 << ROUNDING_SHIFT),
        _ => None,
    }
}

fn fegetround(_: &Win64Args, cpu: &mut CpuState, _: &mut GuestMemory) -> Result<u64, ExitReason> {
    // Every two-bit control value names a valid mode, so this partial MXCSR
    // contract always has a determined answer.
    let control = (cpu.mxcsr.0 & ROUNDING_MASK) >> ROUNDING_SHIFT;
    Ok(u64::from(control << CRT_MODE_SHIFT))
}

fn fesetround(
    args: &Win64Args,
    cpu: &mut CpuState,
    _: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let mode = args.rcx as u32;
    let Some(control) = control(mode) else {
        // The contract requires a nonzero failure value but does not choose
        // one; errno is not part of it.
        return Ok(1);
    };
    cpu.mxcsr.0 = (cpu.mxcsr.0 & !ROUNDING_MASK) | control;
    Ok(0)
}

pub(super) fn register(registry: &mut ImportRegistry) {
    registry.register_with_status(UCRT, "fegetround", ServiceStatus::Partial, fegetround);
    registry.register_with_status(UCRT, "fesetround", ServiceStatus::Partial, fesetround);
    for symbol in ["fegetround", "fesetround"] {
        registry.alias(RUNTIME_API, UCRT, symbol);
    }
}
