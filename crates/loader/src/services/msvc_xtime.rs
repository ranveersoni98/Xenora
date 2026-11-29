// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft x64 MSVCP140 xtime and performance-clock services.
//!
//! The public Microsoft STL `stl/src/xtime.cpp` at commit
//! `0cabaf3c7e0a73fe3040aabce40cd8833e80392b` defines the six release
//! exports. `_Xtime_get_ticks` counts 100-nanosecond intervals since the
//! Unix epoch by subtracting the documented epoch constant from the system
//! file time, here the guest wall clock behind `GetSystemTimeAsFileTime`.
//! `xtime_get` fills the 16-byte `_timespec64` - eight bytes of seconds at
//! offset 0, four bytes of nanoseconds at offset 8, padding it never writes
//! at offset 12 - and answers its time-kind argument, or zero for any
//! other kind or a null destination. `_Xtime_diff_to_millis2` normalizes
//! only the target so its nanoseconds are nonnegative and below one billion,
//! subtracts the second argument as it stands, clamps an expired deadline
//! to zero and rounds the nanosecond remainder up to whole milliseconds;
//! `_Xtime_diff_to_millis` is the same conversion against the current
//! system time. `_Query_perf_counter` reads the same monotonic performance
//! clock as the Win32 `QueryPerformanceCounter` service and
//! `_Query_perf_frequency` answers its fixed frequency.
//!
//! The conversion core is shared with the condition-variable waits of
//! #1486, whose public `cond.cpp` contract composes `_Timespec64_get_sys`
//! and `_Xtime_diff_to_millis2` the same way.

use super::{Clock, ServicesState};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError};
use std::sync::Arc;

const MODULE: &str = "msvcp140.dll";

/// 100-nanosecond intervals between the Windows file-time epoch of
/// January 1, 1601 and the Unix epoch of January 1, 1970: the `_Epoch`
/// constant of the public source.
const FILETIME_UNIX_EPOCH_TICKS: i64 = 0x19DB1DED53E8000;
const NSEC_PER_SEC: i64 = 1_000_000_000;
const NSEC_PER_MSEC: i32 = 1_000_000;
const MSEC_PER_SEC: i64 = 1_000;
/// 100-nanosecond intervals in one second, the divisor of the public
/// `_Timespec64_get_sys`.
const NSEC100_PER_SEC: u64 = 10_000_000;
/// The one time kind the documented `xtime_get` contract accepts.
const TIME_UTC: u32 = 1;

/// The guest `_timespec64`: `long` is 32 bits in the Microsoft x64 ABI, so
/// the nanoseconds are signed 32-bit even though the record is 16 bytes.
#[derive(Clone, Copy)]
pub(super) struct Timespec64 {
    pub(super) sec: i64,
    pub(super) nsec: i32,
}

impl Timespec64 {
    /// Reads the two documented fields. The padding bytes at offset 12 are
    /// never inspected, exactly as the public implementation ignores them.
    pub(super) fn read(memory: &GuestMemory, address: u64) -> Result<Self, ExitReason> {
        let nsec_address = address
            .checked_add(8)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        let sec = memory.read_u64(address).map_err(ExitReason::MemoryFault)? as i64;
        let nsec = memory
            .read_u32(nsec_address)
            .map_err(ExitReason::MemoryFault)? as i32;
        Ok(Self { sec, nsec })
    }

    /// The documented normalization: the nanoseconds are adjusted into
    /// `[0, 1 000 000 000)` while the total time the record represents is
    /// preserved. The public loops move exactly one second per step, so the
    /// result is the Euclidean division of the original nanoseconds.
    fn normalize(&mut self) {
        let seconds = i64::from(self.nsec).div_euclid(NSEC_PER_SEC);
        self.nsec = i64::from(self.nsec).rem_euclid(NSEC_PER_SEC) as i32;
        self.sec = self.sec.wrapping_add(seconds);
    }
}

/// `_Xtime_get_ticks`: system time in 100-nanosecond intervals since the
/// Unix epoch. Times before 1970 are negative; the subtraction is the exact
/// wrapping arithmetic of the compiled public implementation.
pub(super) fn xtime_get_ticks(clock: &dyn Clock) -> i64 {
    (clock.now_filetime() as i64).wrapping_sub(FILETIME_UNIX_EPOCH_TICKS)
}

/// `_Timespec64_get_sys` of the public source: the tick count bit-copied to
/// an unsigned value, divided into seconds and nanoseconds in unsigned
/// arithmetic. It is not itself exported; the condition waits of #1486
/// compose it through this sharing.
pub(super) fn timespec64_get_sys(clock: &dyn Clock) -> Timespec64 {
    let now = xtime_get_ticks(clock) as u64;
    Timespec64 {
        sec: (now / NSEC100_PER_SEC) as i64,
        nsec: ((now % NSEC100_PER_SEC) as u32).wrapping_mul(100) as i32,
    }
}

/// `_timespec64_diff` of the public source: the normalized target minus
/// `now` as it stands - only the target is normalized - with an expired
/// deadline clamped to zero. All arithmetic reproduces the wrapping of the
/// compiled implementation, including a `now` outside the normalized range.
fn timespec64_diff(target: Timespec64, now: Timespec64) -> Timespec64 {
    let mut diff = target;
    diff.normalize();
    if diff.nsec < now.nsec {
        // avoid underflow
        diff.sec = diff.sec.wrapping_sub(now.sec.wrapping_add(1));
        diff.nsec = diff
            .nsec
            .wrapping_add((NSEC_PER_SEC as i32).wrapping_sub(now.nsec));
    } else {
        // no underflow
        diff.sec = diff.sec.wrapping_sub(now.sec);
        diff.nsec = diff.nsec.wrapping_sub(now.nsec);
    }
    if diff.sec < 0 || (diff.sec == 0 && diff.nsec <= 0) {
        // time is zero
        diff.sec = 0;
        diff.nsec = 0;
    }
    diff
}

/// `_Xtime_diff_to_millis2`: milliseconds until the target, rounding the
/// nanosecond remainder up to the next whole millisecond. The documented
/// return is the signed 32-bit `long` of the Microsoft x64 ABI, so the
/// exact millisecond count is truncated to 32 bits as the public cast does.
pub(super) fn diff_to_millis2(target: Timespec64, now: Timespec64) -> i32 {
    let diff = timespec64_diff(target, now);
    let seconds = diff.sec.wrapping_mul(MSEC_PER_SEC);
    let nanos = i64::from(
        diff.nsec
            .wrapping_add(NSEC_PER_MSEC - 1)
            .wrapping_div(NSEC_PER_MSEC),
    );
    seconds.wrapping_add(nanos) as i32
}

fn write_timespec64(
    memory: &mut GuestMemory,
    address: u64,
    value: Timespec64,
) -> Result<(), ExitReason> {
    let nsec_address = address
        .checked_add(8)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    memory
        .write_u64(address, value.sec as u64)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(nsec_address, value.nsec as u32)
        .map_err(ExitReason::MemoryFault)?;
    Ok(())
}

/// Register the six release clock exports. Every one is the complete
/// documented contract over the guest clocks: the arithmetic is the exact
/// public arithmetic, and the time itself is the definition of time in the
/// emulator, the same wall and performance clocks the Win32 services read.
pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Xtime_get_ticks",
        ServiceStatus::Implemented,
        move |_, _, _| Ok(xtime_get_ticks(s.clock.as_ref()) as u64),
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Xtime_diff_to_millis",
        ServiceStatus::Implemented,
        move |args, _, memory| {
            let target = Timespec64::read(memory, args.rcx)?;
            let now = timespec64_get_sys(s.clock.as_ref());
            // The Microsoft x64 long result sign-extends into RAX, matching
            // the compiled calling convention the CRT conversion emits.
            Ok(diff_to_millis2(target, now) as i64 as u64)
        },
    );

    registry.register_with_status(
        MODULE,
        "_Xtime_diff_to_millis2",
        ServiceStatus::Implemented,
        move |args, _, memory| {
            let target = Timespec64::read(memory, args.rcx)?;
            let now = Timespec64::read(memory, args.rdx)?;
            Ok(diff_to_millis2(target, now) as i64 as u64)
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "xtime_get",
        ServiceStatus::Implemented,
        move |args, _, memory| {
            // The kind is a 32-bit int: the upper half of RDX is not part of it.
            if args.rcx == 0 || args.rdx as u32 != TIME_UTC {
                return Ok(0);
            }
            let now = timespec64_get_sys(s.clock.as_ref());
            write_timespec64(memory, args.rcx, now)?;
            Ok(u64::from(TIME_UTC))
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Query_perf_counter",
        ServiceStatus::Implemented,
        move |_, _, _| Ok(s.clock.performance_count()),
    );

    registry.register_with_status(
        MODULE,
        "_Query_perf_frequency",
        ServiceStatus::Implemented,
        |_, _, _| Ok(super::PERFORMANCE_FREQUENCY),
    );
}
