// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic guest calls for the XNetworking connectivity-hint and
//! statistics queries of `xgameruntime.dll`. Expectations use Microsoft's
//! public Game Development Kit documentation:
//! https://learn.microsoft.com/gaming/gdk/docs/reference/live/xnetworking/xnetworking_members
//!
//! Xenora's network machine is deliberately narrower than a host or console
//! network stack: process-local loopback sockets and no external route. The
//! connectivity and statistics answers are the exact truth of that bounded
//! machine, not Internet evidence.

mod support;

use support::{Guest, SCRATCH};

const XGAMERUNTIME: &str = "xgameruntime.dll";

const IMPORTS: &[(&str, &str)] = &[
    (XGAMERUNTIME, "XNetworkingGetConnectivityHint"),
    (XGAMERUNTIME, "XNetworkingQueryStatistics"),
    (XGAMERUNTIME, "XNetworkingQueryConfigurationSetting"),
    (
        XGAMERUNTIME,
        "XNetworkingQueryPreferredLocalUdpMultiplayerPort",
    ),
];

const OUTPUT: u64 = SCRATCH;

fn invalid_parameter() -> u64 {
    // E_INVALIDARG as the guest-visible HRESULT bits.
    0x8007_0000 | 87
}

#[test]
fn the_connectivity_hint_describes_the_bounded_loopback_machine() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let answer = guest.call("XNetworkingGetConnectivityHint", &[OUTPUT]);
    assert_eq!(answer, 0, "S_OK");
    assert_eq!(guest.u32_at(OUTPUT), 1, "connectivity level none");
    assert_eq!(guest.u32_at(OUTPUT + 4), 0, "cost unknown");
    assert_eq!(guest.u32_at(OUTPUT + 8), 24, "IANA software loopback");
    assert_eq!(guest.memory.read_u8(OUTPUT + 12).unwrap(), 1, "initialized");
    assert_eq!(
        guest.memory.read_u8(OUTPUT + 13).unwrap(),
        0,
        "no data limit"
    );
    // A null output is the documented invalid-parameter answer.
    assert_eq!(
        guest.call("XNetworkingGetConnectivityHint", &[0]),
        invalid_parameter()
    );
}

#[test]
fn the_statistics_configuration_and_port_queries_answer_the_machine_truth() {
    let mut guest = Guest::new(IMPORTS, &[]);
    // Statistics: the documented types share one zeroed structure — the
    // machine has no kernel-mode TCP buffering facility to count.
    for statistics_type in 0..=2u64 {
        guest.memory.write_bytes(OUTPUT, &[0xaa; 40]).unwrap();
        assert_eq!(
            guest.call("XNetworkingQueryStatistics", &[statistics_type, OUTPUT]),
            0
        );
        let mut bytes = [0xaa; 40];
        guest.memory.read_bytes(OUTPUT, &mut bytes).unwrap();
        assert_eq!(bytes, [0; 40], "type {statistics_type} zeroed");
    }
    assert_eq!(
        guest.call("XNetworkingQueryStatistics", &[3, OUTPUT]),
        invalid_parameter()
    );
    // Configuration: zero is the exact limit of this machine, not a claimed
    // console default.
    assert_eq!(
        guest.call("XNetworkingQueryConfigurationSetting", &[1, OUTPUT]),
        0
    );
    assert_eq!(guest.memory.read_u64(OUTPUT).unwrap(), 0);
    assert_eq!(
        guest.call("XNetworkingQueryConfigurationSetting", &[3, OUTPUT]),
        invalid_parameter()
    );
    // The preferred UDP multiplayer port is the documented fixed loopback
    // default — meaningful inside Xenora's loopback network only.
    assert_eq!(
        guest.call(
            "XNetworkingQueryPreferredLocalUdpMultiplayerPort",
            &[OUTPUT]
        ),
        0
    );
    assert_eq!(guest.memory.read_u16(OUTPUT).unwrap(), 3074);
    assert_eq!(
        guest.call("XNetworkingQueryPreferredLocalUdpMultiplayerPort", &[0]),
        invalid_parameter()
    );
}
