// SPDX-License-Identifier: GPL-3.0-or-later

//! The publicly documented XNetworking connectivity-hint and statistics
//! queries.
//!
//! Xenora's network machine is deliberately narrower than a host or console
//! network stack: it provides process-local loopback sockets and no external
//! network route. The connectivity query therefore reports an initialized
//! networking facility with no device-wide connectivity level, unknown cost
//! and the IANA software-loopback interface type. It never claims Internet
//! access. The machine also has no kernel-mode TCP queued-receive-buffer
//! allocator, so the documented statistics counters are honestly zero.

use super::ERROR_INVALID_PARAMETER;
use crate::memory::GuestMemory;
use crate::runtime::HResult;

const LEVEL_NONE: u32 = 1;
const COST_UNKNOWN: u32 = 0;
const IANA_SOFTWARE_LOOPBACK: u32 = 24;
const MAX_STATISTICS_TYPE: u32 = 2;
const MAX_CONFIGURATION_SETTING: u32 = 2;
const TCP_QUEUED_RECEIVE_STATISTICS_SIZE: usize = 40;
/// The documented default preferred UDP multiplayer port. Xenora's bounded
/// network machine has no external route, UPnP negotiation or user override,
/// so this fixed value is the exact preference of its loopback machine rather
/// than Internet or NAT evidence.
const PREFERRED_LOCAL_UDP_MULTIPLAYER_PORT: u16 = 3074;

/// The connectivity hint of the bounded loopback machine: an initialized
/// networking facility with no device-wide connectivity level, unknown cost
/// and the IANA software-loopback interface type — never Internet access.
pub(super) fn connectivity_hint_typed(memory: &mut GuestMemory, output: u64) -> u64 {
    if output == 0 {
        return HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return();
    }
    let mut packed = [0_u8; 16];
    packed[0..4].copy_from_slice(&LEVEL_NONE.to_le_bytes());
    packed[4..8].copy_from_slice(&COST_UNKNOWN.to_le_bytes());
    packed[8..12].copy_from_slice(&IANA_SOFTWARE_LOOPBACK.to_le_bytes());
    packed[12] = 1; // networkInitialized: the bounded loopback facility exists.
    // approachingDataLimit, overDataLimit and roaming stay false: the
    // machine has no data plan, no roaming interface and no external route.
    if memory.write_bytes(output, &packed).is_err() {
        return HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return();
    }
    HResult::OK.guest_return()
}

/// The documented statistics query. All three currently documented
/// statistics types share the same output structure. Xenora does not
/// implement the kernel-mode TCP buffering facility those counters
/// describe, so zero is the truthful value for current, peak, total and
/// dropped byte counts.
pub(super) fn query_statistics_typed(
    memory: &mut GuestMemory,
    statistics_type: u32,
    output: u64,
) -> u64 {
    if statistics_type > MAX_STATISTICS_TYPE || output == 0 {
        return HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return();
    }
    let zeroed = [0_u8; TCP_QUEUED_RECEIVE_STATISTICS_SIZE];
    if memory.write_bytes(output, &zeroed).is_err() {
        return HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return();
    }
    HResult::OK.guest_return()
}

/// The documented configuration query is read-only here. Zero is not a
/// claimed Xbox default: it is the exact limit of this machine, which has
/// no configurable kernel-mode TCP queued-receive-buffer allocator.
pub(super) fn query_configuration_setting_typed(
    memory: &mut GuestMemory,
    setting: u32,
    output: u64,
) -> u64 {
    if setting > MAX_CONFIGURATION_SETTING || output == 0 {
        return HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return();
    }
    if memory.write_u64(output, 0).is_err() {
        return HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return();
    }
    HResult::OK.guest_return()
}

/// The synchronous preferred-port query. The fixed value is meaningful for
/// a UDP bind inside Xenora's loopback network only: no router traversal,
/// NAT type or external reachability follows from it.
pub(super) fn query_preferred_local_udp_multiplayer_port_typed(
    memory: &mut GuestMemory,
    output: u64,
) -> u64 {
    if output == 0
        || memory
            .write_u16(output, PREFERRED_LOCAL_UDP_MULTIPLAYER_PORT)
            .is_err()
    {
        return HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return();
    }
    HResult::OK.guest_return()
}
