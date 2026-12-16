// SPDX-License-Identifier: GPL-3.0-or-later

//! Integration conformance for the XInput controller-state services: direct
//! handler invocation exactly as the generated integration harness does,
//! verifying the connection gating, serialization, enable-neutrality,
//! vibration, capabilities, battery, keystroke and audio boundary contracts
//! each service documents.

use std::sync::Arc;

use xenora_loader::cpu::CpuState;
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{
    MockClock, ServicesState, XInputBatteryChargeState, XInputBatteryState, XInputControllerState,
    register_standard_services,
};

const OUTPUT: u64 = 0x20_0000;
const INPUT: u64 = 0x21_0000;

const ERROR_BAD_ARGUMENTS: u64 = 160;
const ERROR_DEVICE_NOT_CONNECTED: u64 = 1167;
const ERROR_EMPTY: u64 = 4306;

struct Harness {
    registry: ImportRegistry,
    state: Arc<ServicesState>,
    cpu: CpuState,
    memory: GuestMemory,
}

fn harness() -> Harness {
    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register_standard_services(&mut registry, Arc::clone(&state));
    let mut memory = GuestMemory::new();
    memory
        .map_region(OUTPUT, 0x20000, MemoryPermissions::READ_WRITE)
        .expect("map");
    // The fifth Win64 argument is read from the caller's stack frame.
    memory
        .map_region(0x7000, 0x2000, MemoryPermissions::READ_WRITE)
        .expect("map stack");
    Harness {
        registry,
        state,
        cpu: CpuState::new(0x1000, 0x8000),
        memory,
    }
}

fn invoke(harness: &mut Harness, symbol: &str, rcx: u64, rdx: u64, r8: u64) -> u64 {
    let desc = harness
        .registry
        .binding("xinput1_4.dll", symbol)
        .unwrap_or_else(|| panic!("{symbol} not registered"));
    let args = Win64Args {
        rcx,
        rdx,
        r8,
        r9: 0,
        rsp: 0x8000,
    };
    (desc.handler)(&args, &mut harness.cpu, &mut harness.memory)
        .unwrap_or_else(|reason| panic!("{symbol} failed: {reason:?}"))
}

fn read(harness: &Harness, address: u64, count: usize) -> Vec<u8> {
    let mut bytes = vec![0; count];
    harness
        .memory
        .read_bytes(address, &mut bytes)
        .expect("read");
    bytes
}

fn pad(index: u32, state: XInputControllerState, harness: &Harness) {
    assert!(harness.state.set_xinput_controller(index, Some(state)));
}

fn a_pad(buttons: u16) -> XInputControllerState {
    XInputControllerState {
        buttons,
        left_trigger: 0x40,
        right_trigger: 0x80,
        left_x: -32768,
        left_y: 16384,
        right_x: 42,
        right_y: -7,
    }
}

#[test]
fn disconnected_slots_refuse_and_bad_arguments_are_rejected() {
    let mut harness = harness();
    // Slot 0 is the one exception: reading it with nothing
    // published adopts the neutral fallback stand-in, so it
    // reports a connected zeroed pad instead of refusing.
    assert_eq!(invoke(&mut harness, "XInputGetState", 0, OUTPUT, 0), 0);
    let bytes = read(&harness, OUTPUT, 16);
    assert_eq!(&bytes[4..], &[0u8; 12], "neutral fallback pad state");
    // Slots 1..3 have no fallback and refuse.
    assert_eq!(
        invoke(&mut harness, "XInputGetState", 1, OUTPUT, 0),
        ERROR_DEVICE_NOT_CONNECTED
    );
    assert_eq!(
        invoke(&mut harness, "XInputGetState", 4, OUTPUT, 0),
        ERROR_BAD_ARGUMENTS
    );
    assert_eq!(
        invoke(&mut harness, "XInputGetState", 0, 0, 0),
        ERROR_BAD_ARGUMENTS
    );
    // Vibration/capabilities refusal is exercised on slot 1, which
    // no fallback adoption ever connected.
    assert_eq!(
        invoke(&mut harness, "XInputSetState", 1, INPUT, 0),
        ERROR_DEVICE_NOT_CONNECTED
    );
    assert_eq!(
        invoke(&mut harness, "XInputGetCapabilities", 1, 0, OUTPUT),
        ERROR_DEVICE_NOT_CONNECTED
    );
}

#[test]
fn connected_controller_state_serializes_with_packet_numbers() {
    let mut harness = harness();
    pad(0, a_pad(0x0010), &harness);
    assert_eq!(invoke(&mut harness, "XInputGetState", 0, OUTPUT, 0), 0);
    let bytes = read(&harness, OUTPUT, 16);
    assert_eq!(
        u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
        1,
        "first packet number"
    );
    assert_eq!(u16::from_le_bytes(bytes[4..6].try_into().unwrap()), 0x0010);
    assert_eq!(bytes[6], 0x40);
    assert_eq!(bytes[7], 0x80);
    assert_eq!(i16::from_le_bytes(bytes[8..10].try_into().unwrap()), -32768);
    assert_eq!(i16::from_le_bytes(bytes[10..12].try_into().unwrap()), 16384);
    assert_eq!(i16::from_le_bytes(bytes[12..14].try_into().unwrap()), 42);
    assert_eq!(i16::from_le_bytes(bytes[14..16].try_into().unwrap()), -7);
    // An unchanged snapshot does not advance the packet number; a changed one does.
    pad(0, a_pad(0x0010), &harness);
    assert_eq!(invoke(&mut harness, "XInputGetState", 0, OUTPUT, 0), 0);
    assert_eq!(
        u32::from_le_bytes(read(&harness, OUTPUT, 4).try_into().unwrap()),
        1
    );
    pad(0, a_pad(0x0020), &harness);
    assert_eq!(invoke(&mut harness, "XInputGetState", 0, OUTPUT, 0), 0);
    assert_eq!(
        u32::from_le_bytes(read(&harness, OUTPUT, 4).try_into().unwrap()),
        2
    );
}

#[test]
fn disabled_input_reads_neutral_state_with_zero_packet() {
    let mut harness = harness();
    pad(0, a_pad(0x0010), &harness);
    invoke(&mut harness, "XInputEnable", 0, 0, 0);
    assert_eq!(invoke(&mut harness, "XInputGetState", 0, OUTPUT, 0), 0);
    let bytes = read(&harness, OUTPUT, 16);
    assert_eq!(
        &bytes, &[0; 16],
        "disabled input is the documented neutral state"
    );
    invoke(&mut harness, "XInputEnable", 1, 0, 0);
    assert_eq!(invoke(&mut harness, "XInputGetState", 0, OUTPUT, 0), 0);
    let bytes = read(&harness, OUTPUT, 16);
    assert_eq!(
        u16::from_le_bytes(bytes[4..6].try_into().unwrap()),
        0x0010,
        "re-enabled input surfaces the real state"
    );
}

#[test]
fn the_guide_button_is_hidden_from_the_named_get_state() {
    let mut harness = harness();
    pad(0, a_pad(0x0400 | 0x0010), &harness);
    assert_eq!(invoke(&mut harness, "XInputGetState", 0, OUTPUT, 0), 0);
    let bytes = read(&harness, OUTPUT, 16);
    assert_eq!(
        u16::from_le_bytes(bytes[4..6].try_into().unwrap()),
        0x0010,
        "guide bit stripped"
    );
}

#[test]
fn vibration_commands_sequence_only_while_connected() {
    let mut harness = harness();
    pad(0, a_pad(0), &harness);
    harness
        .memory
        .write_bytes(INPUT, &1000u16.to_le_bytes())
        .expect("write");
    harness
        .memory
        .write_bytes(INPUT + 2, &2000u16.to_le_bytes())
        .expect("write");
    assert_eq!(invoke(&mut harness, "XInputSetState", 0, INPUT, 0), 0);
    assert_eq!(invoke(&mut harness, "XInputSetState", 0, INPUT, 0), 0);
    let vibration = harness.state.xinput_vibration(0).expect("vibration");
    assert_eq!(vibration.0, 2, "sequence increments per accepted command");
    assert_eq!((vibration.1, vibration.2), (1000, 2000));
    assert!(harness.state.set_xinput_controller(0, None));
    assert_eq!(
        invoke(&mut harness, "XInputSetState", 0, INPUT, 0),
        ERROR_DEVICE_NOT_CONNECTED
    );
}

#[test]
fn capabilities_describe_the_virtual_gamepad_at_full_resolution() {
    let mut harness = harness();
    pad(0, a_pad(0), &harness);
    assert_eq!(
        invoke(&mut harness, "XInputGetCapabilities", 0, 1, OUTPUT),
        0
    );
    let bytes = read(&harness, OUTPUT, 20);
    assert_eq!(bytes[0], 1, "gamepad device type");
    assert_eq!(bytes[1], 1, "gamepad subtype");
    assert_eq!(
        u16::from_le_bytes(bytes[2..4].try_into().unwrap()),
        0,
        "no force feedback without host support"
    );
    assert_eq!(
        u16::from_le_bytes(bytes[4..6].try_into().unwrap()),
        0xf3ff,
        "full button mask"
    );
    assert_eq!(
        (bytes[6], bytes[7]),
        (0xff, 0xff),
        "full trigger resolution"
    );
    assert_eq!(
        i16::from_le_bytes(bytes[8..10].try_into().unwrap()),
        i16::MAX
    );
    // Unknown flags are rejected.
    assert_eq!(
        invoke(&mut harness, "XInputGetCapabilities", 0, 2, OUTPUT),
        ERROR_BAD_ARGUMENTS
    );
}

#[test]
fn vibration_capable_hosts_set_the_force_feedback_bits() {
    let mut harness = harness();
    assert!(
        harness
            .state
            .set_xinput_controller_with_vibration(1, Some(a_pad(0)), true)
    );
    assert_eq!(
        invoke(&mut harness, "XInputGetCapabilities", 1, 1, OUTPUT),
        0
    );
    let bytes = read(&harness, OUTPUT, 20);
    assert_eq!(
        u16::from_le_bytes(bytes[2..4].try_into().unwrap()),
        1,
        "FFB flag"
    );
    assert_eq!(
        u16::from_le_bytes(bytes[16..18].try_into().unwrap()),
        u16::MAX,
        "left motor resolution"
    );
    assert_eq!(
        u16::from_le_bytes(bytes[18..20].try_into().unwrap()),
        u16::MAX,
        "right motor resolution"
    );
}

#[test]
fn battery_information_reports_host_charge_evidence() {
    let mut harness = harness();
    // Disconnected: the pair is DISCONNECTED/EMPTY.
    assert_eq!(
        invoke(&mut harness, "XInputGetBatteryInformation", 0, 0, OUTPUT),
        0,
        "a disconnected slot is a result, not an error"
    );
    assert_eq!(read(&harness, OUTPUT, 2), vec![0, 0]);
    // Connected without host battery evidence: UNKNOWN type, EMPTY level.
    pad(0, a_pad(0), &harness);
    assert_eq!(
        invoke(&mut harness, "XInputGetBatteryInformation", 0, 0, OUTPUT),
        0
    );
    assert_eq!(read(&harness, OUTPUT, 2), vec![0xff, 0]);
    // Host charge evidence maps into the documented coarse bands.
    let battery = |level| XInputBatteryState {
        charge_state: XInputBatteryChargeState::Discharging,
        level_percent: level,
    };
    for (percent, expected) in [(5u8, 0u8), (20, 1), (50, 2), (90, 3)] {
        assert!(harness.state.set_xinput_controller_with_details(
            0,
            Some(a_pad(0)),
            false,
            Some(battery(Some(percent)))
        ));
        assert_eq!(
            invoke(&mut harness, "XInputGetBatteryInformation", 0, 0, OUTPUT),
            0
        );
        assert_eq!(
            read(&harness, OUTPUT, 2),
            vec![0xff, expected],
            "level {percent}"
        );
    }
    // The headset device type has no endpoint.
    assert_eq!(
        invoke(&mut harness, "XInputGetBatteryInformation", 0, 1, OUTPUT),
        0
    );
    assert_eq!(
        read(&harness, OUTPUT, 2),
        vec![0, 0],
        "headset reports disconnected"
    );
    // Out-of-range device types are rejected.
    assert_eq!(
        invoke(&mut harness, "XInputGetBatteryInformation", 0, 2, OUTPUT),
        ERROR_BAD_ARGUMENTS
    );
}

#[test]
fn keystroke_reports_empty_when_connected_and_gates_bad_arguments() {
    let mut harness = harness();
    pad(0, a_pad(0), &harness);
    assert_eq!(
        invoke(&mut harness, "XInputGetKeystroke", 0, 0, OUTPUT),
        ERROR_EMPTY
    );
    assert_eq!(
        invoke(&mut harness, "XInputGetKeystroke", 0xff, 0, OUTPUT),
        ERROR_EMPTY,
        "XUSER_INDEX_ANY with one connected pad"
    );
    assert_eq!(
        invoke(&mut harness, "XInputGetKeystroke", 0, 1, OUTPUT),
        ERROR_BAD_ARGUMENTS,
        "nonzero reserved"
    );
    assert_eq!(
        invoke(&mut harness, "XInputGetKeystroke", 4, 0, OUTPUT),
        ERROR_BAD_ARGUMENTS
    );
    assert!(harness.state.set_xinput_controller(0, None));
    assert_eq!(
        invoke(&mut harness, "XInputGetKeystroke", 0, 0, OUTPUT),
        ERROR_DEVICE_NOT_CONNECTED
    );
}

#[test]
fn audio_device_ids_report_the_documented_no_headset_result() {
    let mut harness = harness();
    pad(0, a_pad(0), &harness);
    // Supply render count pointer with capacity 4: expect zero count and an
    // empty wide string terminator.
    harness
        .memory
        .write_bytes(INPUT, &4u32.to_le_bytes())
        .expect("write count");
    assert_eq!(
        invoke(
            &mut harness,
            "XInputGetAudioDeviceIds",
            0,
            INPUT + 0x100,
            INPUT
        ),
        0
    );
    assert_eq!(read(&harness, INPUT, 4), vec![0; 4], "render count zeroed");
    assert!(harness.state.set_xinput_controller(0, None));
    assert_eq!(
        invoke(
            &mut harness,
            "XInputGetAudioDeviceIds",
            0,
            INPUT + 0x100,
            INPUT
        ),
        ERROR_DEVICE_NOT_CONNECTED
    );
}

#[test]
fn dsound_audio_device_guids_are_null_without_a_headset() {
    let mut harness = harness();
    pad(0, a_pad(0), &harness);
    let desc = harness
        .registry
        .binding("xinput1_3.dll", "XInputGetDSoundAudioDeviceGuids");
    assert!(
        desc.is_some(),
        "dsound guids registered on the legacy surface"
    );
    let args = Win64Args {
        rcx: 0,
        rdx: OUTPUT,
        r8: OUTPUT + 0x100,
        r9: 0,
        rsp: 0x8000,
    };
    let result =
        (desc.unwrap().handler)(&args, &mut harness.cpu, &mut harness.memory).expect("call");
    assert_eq!(result, 0);
    assert_eq!(read(&harness, OUTPUT, 16), vec![0; 16], "GUID_NULL render");
    assert_eq!(
        read(&harness, OUTPUT + 0x100, 16),
        vec![0; 16],
        "GUID_NULL capture"
    );
}
