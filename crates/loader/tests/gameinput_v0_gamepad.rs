// SPDX-License-Identifier: GPL-3.0-or-later

mod support;

use std::sync::Arc;
use support::{Guest, SCRATCH, STACK_TOP, routine};
use xenora_loader::cpu::{ExitReason, Register};
use xenora_loader::services::{MockClock, ServicesState, XInputControllerState};

const INPUT_KIND: u64 = 0x0004_0000;
const OUT: u64 = SCRATCH + 0x100;
const STATE: u64 = SCRATCH + 0x120;
const IID: u64 = SCRATCH + 0x150;
const XINPUT_STATE: u64 = SCRATCH + 0x180;
const NEXT_READING_ROUTINE: usize = 23;
const PREVIOUS_READING_ROUTINE: usize = 24;
const READING_NOT_FOUND: u64 = 0x838a0003;
const REFERENCE_TOO_OLD: u64 = 0x838a0004;
const DEVICE_DISCONNECTED: u64 = 0x838a0001;

fn guest(clock: Arc<MockClock>) -> Guest {
    // Public v0 Win64 virtual calls. Each routine loads four arguments, reads
    // the guest object's vtable and calls a literal slot before halting.
    let routines: Vec<_> = (0..=22u32)
        .map(|slot| (slot, false))
        .chain([(5, true), (6, true)])
        .map(|(slot, history)| {
            let mut code = vec![0x49, 0xbb]; // mov r11, imm64
            code.extend_from_slice(&SCRATCH.to_le_bytes());
            code.extend_from_slice(&[
                0x49, 0x8b, 0x0b, // mov rcx,[r11]
                0x49, 0x8b, 0x53, 8, // mov rdx,[r11+8]
                0x4d, 0x8b, 0x43, 16, // mov r8,[r11+16]
                0x4d, 0x8b, 0x4b, 24, // mov r9,[r11+24]
            ]);
            if history {
                // Microsoft GameInput v0 header at 4a3150cbe27d: slots 5/6 take This in rcx,
                // referenceReading in rdx, inputKind in r8, device in r9 and
                // reading** on the stack after the 32-byte caller home area.
                code.extend_from_slice(&[
                    0x4d, 0x8b, 0x53, 32, // mov r10,[r11+32]
                    0x48, 0x83, 0xec, 0x30, // sub rsp,0x30
                    0x4c, 0x89, 0x54, 0x24, 0x20, // mov [rsp+0x20],r10
                ]);
            }
            code.extend_from_slice(&[
                0x48, 0x8b, 0x01, // mov rax,[rcx]
                0xff, 0x90, // call [rax+disp32]
            ]);
            code.extend_from_slice(&(8 * slot).to_le_bytes());
            if history {
                code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x30]); // add rsp,0x30
            }
            code.push(0xf4); // hlt
            code
        })
        .collect();
    Guest::with_state(
        &[
            ("gameinput.dll", "GameInputCreate"),
            ("xinput1_4.dll", "XInputEnable"),
            ("xinput1_4.dll", "XInputGetState"),
        ],
        &routines,
        ServicesState::new(clock),
    )
}

fn run_vcall(g: &mut Guest, slot: usize, args: [u64; 4]) -> (u64, ExitReason) {
    run_guest_call(g, slot, &args)
}

fn run_guest_call(g: &mut Guest, slot: usize, args: &[u64]) -> (u64, ExitReason) {
    for (index, &arg) in args.iter().enumerate() {
        g.memory.write_u64(SCRATCH + 8 * index as u64, arg).unwrap();
    }
    let (cpu, exit) = g.execute(routine(slot), 1_000);
    if exit == ExitReason::Halt {
        assert_eq!(cpu.get(Register::Rsp), STACK_TOP);
    }
    (cpu.get(Register::Rax), exit)
}

fn vcall(g: &mut Guest, slot: usize, args: [u64; 4]) -> u64 {
    let (result, exit) = run_vcall(g, slot, args);
    assert_eq!(exit, ExitReason::Halt, "vtable slot {slot}");
    result
}

#[test]
fn gamepad_polling_uses_immutable_readings_across_changes_and_disconnect() {
    let clock = Arc::new(MockClock::new(0));
    let mut guest = guest(Arc::clone(&clock));
    assert_eq!(guest.call("GameInputCreate", &[OUT]), 0);
    let input = guest.u64_at(OUT);
    assert_eq!(
        vcall(&mut guest, 4, [input, INPUT_KIND, 0, OUT]),
        0x838a0003
    );
    assert_eq!(guest.u64_at(OUT), 0);

    // Literal public XInput input values. GameInput buttons intentionally
    // differ: Y, Menu, D-pad left, right shoulder and left stick click.
    let pad = XInputControllerState {
        buttons: 0x8654,
        left_trigger: 255,
        right_trigger: 0,
        left_x: i16::MIN,
        left_y: i16::MAX,
        right_x: -16384,
        right_y: 0,
    };
    clock.advance(770);
    assert!(
        guest
            .state
            .set_xinput_controller(2, Some(XInputControllerState::default()))
    );
    // The higher-index slot publishes last at the same clock tick.
    assert!(guest.state.set_xinput_controller(3, Some(pad)));
    clock.advance(450);
    assert_eq!(vcall(&mut guest, 4, [input, INPUT_KIND | 1, 0, OUT]), 0);
    let original = guest.u64_at(OUT);
    assert_eq!(vcall(&mut guest, 3, [original, 0, 0, 0]), INPUT_KIND);
    let timestamp = vcall(&mut guest, 5, [original, 0, 0, 0]);
    assert_eq!(timestamp, 77);
    assert_eq!(vcall(&mut guest, 3, [input, 0, 0, 0]), 122);

    guest.memory.write_u32(STATE + 28, 0xfeed_beef).unwrap();
    assert_eq!(vcall(&mut guest, 22, [original, STATE, 0, 0]), 1);
    let original_words = [
        0x1921,
        0x3f80_0000,
        0,
        0xbf80_0000,
        0x3f80_0000,
        0xbf00_0000,
        0,
    ];
    let read_words =
        |guest: &Guest| std::array::from_fn::<_, 7, _>(|i| guest.u32_at(STATE + 4 * i as u64));
    assert_eq!(read_words(&guest), original_words);
    assert_eq!(guest.u32_at(STATE + 28), 0xfeed_beef);
    assert_eq!(vcall(&mut guest, 22, [original, 0, 0, 0]), 0);

    let updated = XInputControllerState {
        buttons: 0x1000,
        ..pad
    };
    assert!(guest.state.set_xinput_controller(2, Some(updated)));
    clock.advance(780);
    // Republishing either unchanged state must preserve both timestamp and
    // order, even when the older slot's host metadata changes.
    assert!(guest.state.set_xinput_controller(2, Some(updated)));
    assert!(
        guest
            .state
            .set_xinput_controller_with_vibration(3, Some(pad), true)
    );
    assert_eq!(guest.call("XInputGetState", &[2, XINPUT_STATE]), 0);
    assert_eq!(guest.u32_at(XINPUT_STATE), 2);
    assert_eq!(guest.call("XInputGetState", &[3, XINPUT_STATE]), 0);
    assert_eq!(guest.u32_at(XINPUT_STATE), 1);
    guest.call("XInputEnable", &[0]);
    assert_eq!(guest.call("XInputGetState", &[2, XINPUT_STATE]), 0);
    assert_eq!(guest.u64_at(XINPUT_STATE), 0);
    assert_eq!(guest.u64_at(XINPUT_STATE + 8), 0);

    assert_eq!(vcall(&mut guest, 4, [input, INPUT_KIND, 0, OUT]), 0);
    let changed = guest.u64_at(OUT);
    assert_eq!(vcall(&mut guest, 3, [input, 0, 0, 0]), 200);
    assert_eq!(vcall(&mut guest, 5, [changed, 0, 0, 0]), 122);
    assert_ne!(original, changed);
    assert_eq!(vcall(&mut guest, 22, [changed, STATE, 0, 0]), 1);
    assert_eq!(guest.u32_at(STATE), 0x0004);
    guest.call("XInputEnable", &[1]);
    assert_eq!(guest.call("XInputGetState", &[2, XINPUT_STATE]), 0);
    assert_eq!(guest.u32_at(XINPUT_STATE), 2);
    assert_eq!(guest.u16_at(XINPUT_STATE + 4), 0x1000);

    assert!(guest.state.set_xinput_controller(2, None));
    assert_eq!(vcall(&mut guest, 4, [input, INPUT_KIND, 0, OUT]), 0);
    let other = guest.u64_at(OUT);
    assert_eq!(vcall(&mut guest, 22, [other, STATE, 0, 0]), 1);
    assert_eq!(read_words(&guest), original_words);
    assert_eq!(vcall(&mut guest, 5, [other, 0, 0, 0]), 77);

    // Reconnection publishes even if the state matches the last connection.
    clock.advance(100);
    assert!(guest.state.set_xinput_controller(2, Some(updated)));
    assert_eq!(vcall(&mut guest, 4, [input, INPUT_KIND, 0, OUT]), 0);
    let reconnected = guest.u64_at(OUT);
    assert_eq!(vcall(&mut guest, 5, [reconnected, 0, 0, 0]), 210);
    assert_eq!(vcall(&mut guest, 22, [reconnected, STATE, 0, 0]), 1);
    assert_eq!(guest.u32_at(STATE), 0x0004);
    assert!(guest.state.set_xinput_controller(2, None));
    assert!(guest.state.set_xinput_controller(3, None));
    assert_eq!(
        vcall(&mut guest, 4, [input, INPUT_KIND, 0, OUT]),
        0x838a0003
    );
    assert_eq!(guest.u64_at(OUT), 0);

    assert_eq!(vcall(&mut guest, 2, [input, 0, 0, 0]), 0);
    assert_eq!(vcall(&mut guest, 22, [original, STATE, 0, 0]), 1);
    assert_eq!(read_words(&guest), original_words);
    assert_eq!(vcall(&mut guest, 5, [original, 0, 0, 0]), timestamp);
    for reading in [original, changed, other, reconnected] {
        assert_eq!(vcall(&mut guest, 2, [reading, 0, 0, 0]), 0);
    }
}

#[test]
fn reading_errors_and_com_reference_limit_leave_valid_readings_usable() {
    let mut guest = guest(Arc::new(MockClock::new(0)));
    assert_eq!(guest.call("GameInputCreate", &[OUT]), 0);
    let input = guest.u64_at(OUT);
    assert!(
        guest
            .state
            .set_xinput_controller(0, Some(XInputControllerState::default()))
    );

    assert_eq!(vcall(&mut guest, 4, [input, INPUT_KIND, 0, 0]), 0x80004003);
    for (kind, device, error) in [
        (1, 0, 0x838a0003),
        (0, 0, 0x80070057),
        (INPUT_KIND, 1, 0x838a0001),
    ] {
        guest.memory.write_u64(OUT, 1).unwrap();
        assert_eq!(vcall(&mut guest, 4, [input, kind, device, OUT]), error);
        assert_eq!(guest.u64_at(OUT), 0);
    }

    let readings: Vec<_> = (0..128)
        .map(|_| {
            assert_eq!(vcall(&mut guest, 4, [input, INPUT_KIND, 0, OUT]), 0);
            guest.u64_at(OUT)
        })
        .collect();
    assert_eq!(
        vcall(&mut guest, 4, [input, INPUT_KIND, 0, OUT]),
        0x8007000e
    );
    assert_eq!(guest.u64_at(OUT), 0);

    let first = readings[0];
    assert_eq!(vcall(&mut guest, 1, [first, 0, 0, 0]), 2);
    // IGameInputReading v0, in Win64 GUID byte order.
    let iid = [
        0x7a, 0x94, 0x56, 0x21, 0xfa, 0xe1, 0xe0, 0x4d, 0xa3, 0x0b, 0xd8, 0x12, 0x93, 0x1d, 0xbd,
        0x8d,
    ];
    guest.memory.write_bytes(IID, &iid).unwrap();
    assert_eq!(vcall(&mut guest, 0, [first, IID, OUT, 0]), 0);
    assert_eq!(guest.u64_at(OUT), first);
    guest.memory.write_bytes(IID, &[0xff; 16]).unwrap();
    assert_eq!(vcall(&mut guest, 0, [first, IID, OUT, 0]), 0x80004002);
    assert_eq!(guest.u64_at(OUT), 0);
    for remaining in (0..=2).rev() {
        assert_eq!(vcall(&mut guest, 2, [first, 0, 0, 0]), remaining);
    }

    assert_eq!(vcall(&mut guest, 4, [input, INPUT_KIND, 0, OUT]), 0);
    let replacement = guest.u64_at(OUT);
    for reading in readings[1..].iter().copied().chain([replacement]) {
        assert_eq!(vcall(&mut guest, 2, [reading, 0, 0, 0]), 0);
    }
    assert_eq!(vcall(&mut guest, 2, [input, 0, 0, 0]), 0);
}

#[test]
fn gameinput_preserves_live_objects_on_overlapping_outputs() {
    let mut guest = guest(Arc::new(MockClock::new(0)));
    assert_eq!(guest.call("GameInputCreate", &[OUT]), 0);
    let input = guest.u64_at(OUT);
    assert!(
        guest
            .state
            .set_xinput_controller(0, Some(XInputControllerState::default()))
    );
    assert_eq!(vcall(&mut guest, 4, [input, INPUT_KIND, 0, OUT]), 0);
    let reading = guest.u64_at(OUT);
    let vtable = guest.u64_at(reading);

    assert_eq!(
        guest.fails("GameInputCreate", &[reading]),
        support::RUNTIME_LIMIT
    );
    assert_eq!(guest.u64_at(reading), vtable);
    assert_eq!(vcall(&mut guest, 22, [reading, STATE, 0, 0]), 1);
    assert_eq!(vcall(&mut guest, 2, [reading, 0, 0, 0]), 0);
    assert_eq!(vcall(&mut guest, 2, [input, 0, 0, 0]), 0);
}

#[test]
fn gamepad_devices_filter_live_snapshots_and_keep_disconnected_identity() {
    // Public v0 IGameInputDevice IID and IUnknown, in Win64 GUID byte order.
    const DEVICE_IID: [u8; 16] = [
        0xfb, 0x86, 0xdd, 0x31, 0x1b, 0x4c, 0x8a, 0x40, 0x86, 0x8f, 0x43, 0x9b, 0x3c, 0xd4, 0x71,
        0x25,
    ];
    const UNKNOWN_IID: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
    let clock = Arc::new(MockClock::new(0));
    let mut guest = guest(Arc::clone(&clock));
    assert_eq!(guest.call("GameInputCreate", &[OUT]), 0);
    let input = guest.u64_at(OUT);
    let pad_a = XInputControllerState {
        buttons: 0x1000,
        ..XInputControllerState::default()
    };
    let pad_b = XInputControllerState {
        buttons: 0x2000,
        ..XInputControllerState::default()
    };

    clock.advance(250);
    assert!(guest.state.set_xinput_controller(0, Some(pad_a)));
    assert_eq!(vcall(&mut guest, 4, [input, INPUT_KIND, 0, OUT]), 0);
    let original = guest.u64_at(OUT);
    vcall(&mut guest, 6, [original, OUT, 0, 0]); // void GetDevice
    let device_a = guest.u64_at(OUT);
    assert_ne!(device_a, 0);
    assert_eq!(vcall(&mut guest, 4, [device_a, 0, 0, 0]), 3);

    vcall(&mut guest, 6, [original, OUT, 0, 0]);
    assert_eq!(guest.u64_at(OUT), device_a);
    assert_eq!(vcall(&mut guest, 2, [device_a, 0, 0, 0]), 2);
    assert_eq!(vcall(&mut guest, 1, [device_a, 0, 0, 0]), 3);
    assert_eq!(vcall(&mut guest, 2, [device_a, 0, 0, 0]), 2);
    for iid in [DEVICE_IID, UNKNOWN_IID] {
        guest.memory.write_bytes(IID, &iid).unwrap();
        assert_eq!(vcall(&mut guest, 0, [device_a, IID, OUT, 0]), 0);
        assert_eq!(guest.u64_at(OUT), device_a);
        assert_eq!(vcall(&mut guest, 2, [device_a, 0, 0, 0]), 2);
    }
    guest.memory.write_bytes(IID, &[0xff; 16]).unwrap();
    assert_eq!(vcall(&mut guest, 0, [device_a, IID, OUT, 0]), 0x80004002);
    assert_eq!(guest.u64_at(OUT), 0);
    assert_eq!(vcall(&mut guest, 0, [device_a, IID, 0, 0]), 0x80004003);
    assert_eq!(vcall(&mut guest, 0, [device_a, 0, OUT, 0]), 0x80070057);
    assert_eq!(
        run_vcall(&mut guest, 3, [device_a, 0, 0, 0]).1,
        support::RUNTIME_LIMIT
    );

    let table = guest.u64_at(device_a);
    assert_eq!(
        run_vcall(&mut guest, 6, [original, 0, 0, 0]).1,
        support::RUNTIME_LIMIT
    );
    assert!(matches!(
        run_vcall(&mut guest, 6, [original, 1, 0, 0]).1,
        ExitReason::MemoryFault(_)
    ));
    assert_eq!(
        run_vcall(&mut guest, 6, [original, device_a, 0, 0]).1,
        support::RUNTIME_LIMIT
    );
    assert_eq!(
        run_vcall(&mut guest, 4, [input, INPUT_KIND, device_a, table]).1,
        support::RUNTIME_LIMIT
    );
    assert_eq!(guest.u64_at(device_a), table);

    clock.advance(500);
    assert!(guest.state.set_xinput_controller(1, Some(pad_b)));
    assert_eq!(vcall(&mut guest, 4, [input, INPUT_KIND, 0, OUT]), 0);
    let newer = guest.u64_at(OUT);
    vcall(&mut guest, 6, [newer, OUT, 0, 0]);
    let device_b = guest.u64_at(OUT);
    assert_ne!(device_a, device_b);
    assert_eq!(vcall(&mut guest, 22, [newer, STATE, 0, 0]), 1);
    assert_eq!(guest.u32_at(STATE), 0x0008);

    assert_eq!(vcall(&mut guest, 4, [input, INPUT_KIND, device_a, OUT]), 0);
    let filtered = guest.u64_at(OUT);
    assert_eq!(vcall(&mut guest, 22, [filtered, STATE, 0, 0]), 1);
    assert_eq!(guest.u32_at(STATE), 0x0004);
    assert_eq!(vcall(&mut guest, 5, [filtered, 0, 0, 0]), 25);
    vcall(&mut guest, 6, [filtered, OUT, 0, 0]);
    assert_eq!(guest.u64_at(OUT), device_a);
    assert_eq!(vcall(&mut guest, 2, [device_a, 0, 0, 0]), 3);
    assert_eq!(vcall(&mut guest, 2, [filtered, 0, 0, 0]), 0);
    assert_eq!(vcall(&mut guest, 4, [input, 1, device_a, OUT]), 0x838a0003);
    assert_eq!(guest.u64_at(OUT), 0);

    assert!(guest.state.set_xinput_controller(0, None));
    assert_eq!(vcall(&mut guest, 4, [device_a, 0, 0, 0]), 0);
    guest.memory.write_u64(OUT, 1).unwrap();
    assert_eq!(
        vcall(&mut guest, 4, [input, INPUT_KIND, device_a, OUT]),
        0x838a0001
    );
    assert_eq!(guest.u64_at(OUT), 0);
    assert_eq!(vcall(&mut guest, 22, [original, STATE, 0, 0]), 1);
    assert_eq!(guest.u32_at(STATE), 0x0004);

    // Reusing the slot does not reconnect an older episode.
    assert!(guest.state.set_xinput_controller(0, Some(pad_b)));
    assert_eq!(
        vcall(&mut guest, 4, [input, INPUT_KIND, device_a, OUT]),
        0x838a0001
    );
    assert_eq!(guest.u64_at(OUT), 0);
    assert_eq!(vcall(&mut guest, 4, [input, INPUT_KIND, 0, OUT]), 0);
    let reconnected = guest.u64_at(OUT);
    vcall(&mut guest, 6, [reconnected, OUT, 0, 0]);
    let replacement_device = guest.u64_at(OUT);
    assert_ne!(replacement_device, device_a);
    assert_ne!(replacement_device, device_b);
    assert_eq!(vcall(&mut guest, 4, [replacement_device, 0, 0, 0]), 3);

    assert_eq!(vcall(&mut guest, 2, [input, 0, 0, 0]), 0);
    // Drop all guest device refs before reacquiring the disconnected object
    // from its old reading. The reading itself still owns one reference.
    assert_eq!(vcall(&mut guest, 2, [device_a, 0, 0, 0]), 1);
    assert_eq!(
        run_vcall(&mut guest, 2, [device_a, 0, 0, 0]).1,
        support::RUNTIME_LIMIT
    );
    vcall(&mut guest, 6, [original, OUT, 0, 0]);
    assert_eq!(guest.u64_at(OUT), device_a);
    for (reading, device, status) in [
        (original, device_a, 0),
        (newer, device_b, 3),
        (reconnected, replacement_device, 3),
    ] {
        assert_eq!(vcall(&mut guest, 2, [reading, 0, 0, 0]), 0);
        assert_eq!(vcall(&mut guest, 4, [device, 0, 0, 0]), status);
        assert_eq!(vcall(&mut guest, 2, [device, 0, 0, 0]), 0);
        assert!(guest.memory.read_u64(device).is_err());
    }
}

#[test]
fn retained_disconnected_device_cap_recovers_after_release() {
    let mut guest = guest(Arc::new(MockClock::new(0)));
    assert_eq!(guest.call("GameInputCreate", &[OUT]), 0);
    let input = guest.u64_at(OUT);
    let mut devices = Vec::new();
    for _ in 0..128 {
        assert!(
            guest
                .state
                .set_xinput_controller(0, Some(XInputControllerState::default()))
        );
        assert_eq!(vcall(&mut guest, 4, [input, INPUT_KIND, 0, OUT]), 0);
        let reading = guest.u64_at(OUT);
        vcall(&mut guest, 6, [reading, OUT, 0, 0]);
        devices.push(guest.u64_at(OUT));
        assert_eq!(vcall(&mut guest, 2, [reading, 0, 0, 0]), 0);
        assert!(guest.state.set_xinput_controller(0, None));
    }
    assert!(
        guest
            .state
            .set_xinput_controller(0, Some(XInputControllerState::default()))
    );
    assert_eq!(
        vcall(&mut guest, 4, [input, INPUT_KIND, 0, OUT]),
        0x8007000e
    );
    assert_eq!(guest.u64_at(OUT), 0);
    assert_eq!(vcall(&mut guest, 2, [devices.pop().unwrap(), 0, 0, 0]), 0);
    assert_eq!(vcall(&mut guest, 4, [input, INPUT_KIND, 0, OUT]), 0);
    let reading = guest.u64_at(OUT);
    assert_eq!(vcall(&mut guest, 2, [reading, 0, 0, 0]), 0);
    for device in devices {
        assert_eq!(vcall(&mut guest, 2, [device, 0, 0, 0]), 0);
    }
    assert_eq!(vcall(&mut guest, 2, [input, 0, 0, 0]), 0);
}

fn history_reading(
    guest: &mut Guest,
    routine_index: usize,
    input: u64,
    anchor: u64,
    kind: u64,
    device: u64,
) -> Result<u64, u64> {
    guest.memory.write_u64(OUT, 1).unwrap();
    let (result, exit) = run_guest_call(guest, routine_index, &[input, anchor, kind, device, OUT]);
    assert_eq!(exit, ExitReason::Halt, "history routine {routine_index}");
    let out = guest.u64_at(OUT);
    if result == 0 {
        assert_ne!(out, 0);
        Ok(out)
    } else {
        assert_eq!(out, 0);
        Err(result)
    }
}

fn current_gamepad(guest: &mut Guest, input: u64, device: u64) -> u64 {
    assert_eq!(vcall(guest, 4, [input, INPUT_KIND, device, OUT]), 0);
    let reading = guest.u64_at(OUT);
    assert_ne!(reading, 0);
    reading
}

fn assert_gamepad_reading(guest: &mut Guest, reading: u64, timestamp: u64, buttons: u32) {
    assert_eq!(vcall(guest, 5, [reading, 0, 0, 0]), timestamp);
    assert_eq!(vcall(guest, 22, [reading, STATE, 0, 0]), 1);
    assert_eq!(guest.u32_at(STATE), buttons);
}

#[test]
fn gamepad_history_walks_nearest_publications_in_both_directions() {
    let clock = Arc::new(MockClock::new(0));
    let mut guest = guest(Arc::clone(&clock));
    assert_eq!(guest.call("GameInputCreate", &[OUT]), 0);
    let input = guest.u64_at(OUT);
    let pad = |buttons| XInputControllerState {
        buttons,
        ..XInputControllerState::default()
    };

    clock.advance(100);
    assert!(guest.state.set_xinput_controller(3, Some(pad(0x1000))));
    let first = current_gamepad(&mut guest, input, 0);
    vcall(&mut guest, 6, [first, OUT, 0, 0]);
    let first_device = guest.u64_at(OUT);

    // Three changes occur between the two current polls. The first two share
    // a tick with the anchor but alternate slots and precede the final change.
    assert!(guest.state.set_xinput_controller(0, Some(pad(0x2000))));
    assert!(guest.state.set_xinput_controller(3, Some(pad(0x4000))));
    clock.advance(200);
    assert!(guest.state.set_xinput_controller(0, Some(pad(0x8000))));
    clock.advance(50);
    assert!(guest.state.set_xinput_controller(3, Some(pad(0x4000))));
    assert!(
        guest
            .state
            .set_xinput_controller_with_vibration(0, Some(pad(0x8000)), true)
    );
    let last = current_gamepad(&mut guest, input, 0);
    assert_gamepad_reading(&mut guest, last, 30, 0x0020);
    vcall(&mut guest, 6, [last, OUT, 0, 0]);
    let second_device = guest.u64_at(OUT);

    let next = |guest: &mut Guest, anchor, device| {
        history_reading(
            guest,
            NEXT_READING_ROUTINE,
            input,
            anchor,
            INPUT_KIND | 1,
            device,
        )
    };
    let previous = |guest: &mut Guest, anchor, device| {
        history_reading(
            guest,
            PREVIOUS_READING_ROUTINE,
            input,
            anchor,
            INPUT_KIND,
            device,
        )
    };
    assert_eq!(previous(&mut guest, first, 0), Err(READING_NOT_FOUND));
    let after_first = next(&mut guest, first, 0).unwrap();
    assert_gamepad_reading(&mut guest, after_first, 10, 0x0008);
    let after_second = next(&mut guest, after_first, 0).unwrap();
    assert_gamepad_reading(&mut guest, after_second, 10, 0x0010);
    let after_third = next(&mut guest, after_second, 0).unwrap();
    assert_gamepad_reading(&mut guest, after_third, 30, 0x0020);
    assert_eq!(next(&mut guest, after_third, 0), Err(READING_NOT_FOUND));

    let before_last = previous(&mut guest, last, 0).unwrap();
    assert_gamepad_reading(&mut guest, before_last, 10, 0x0010);
    let before_third = previous(&mut guest, before_last, 0).unwrap();
    assert_gamepad_reading(&mut guest, before_third, 10, 0x0008);
    let before_second = previous(&mut guest, before_third, 0).unwrap();
    assert_gamepad_reading(&mut guest, before_second, 10, 0x0004);
    assert_eq!(
        previous(&mut guest, before_second, 0),
        Err(READING_NOT_FOUND)
    );

    let filtered_next = next(&mut guest, first, first_device).unwrap();
    assert_gamepad_reading(&mut guest, filtered_next, 10, 0x0010);
    assert_eq!(
        next(&mut guest, filtered_next, first_device),
        Err(READING_NOT_FOUND)
    );
    let filtered_previous = previous(&mut guest, last, second_device).unwrap();
    assert_gamepad_reading(&mut guest, filtered_previous, 10, 0x0008);
    assert_eq!(
        history_reading(&mut guest, NEXT_READING_ROUTINE, input, first, 1, 0),
        Err(READING_NOT_FOUND)
    );
    assert_eq!(
        run_guest_call(
            &mut guest,
            NEXT_READING_ROUTINE,
            &[input, first, INPUT_KIND, 0, 0]
        ),
        (0x80004003, ExitReason::Halt)
    );

    let vtable = guest.u64_at(first);
    assert_eq!(
        run_guest_call(
            &mut guest,
            NEXT_READING_ROUTINE,
            &[input, first, INPUT_KIND, 0, first],
        )
        .1,
        support::RUNTIME_LIMIT
    );
    assert_eq!(guest.u64_at(first), vtable);
    assert!(matches!(
        run_guest_call(
            &mut guest,
            PREVIOUS_READING_ROUTINE,
            &[input, last, INPUT_KIND, 0, 1],
        )
        .1,
        ExitReason::MemoryFault(_)
    ));

    assert!(guest.state.set_xinput_controller(3, None));
    assert_eq!(
        next(&mut guest, last, first_device),
        Err(DEVICE_DISCONNECTED)
    );
    assert_eq!(vcall(&mut guest, 4, [first_device, 0, 0, 0]), 0);
    assert_gamepad_reading(&mut guest, first, 10, 0x0004);

    clock.advance(50);
    assert!(guest.state.set_xinput_controller(3, Some(pad(0x1000))));
    assert_eq!(
        previous(&mut guest, last, first_device),
        Err(DEVICE_DISCONNECTED)
    );
    let reconnected = next(&mut guest, last, 0).unwrap();
    assert_gamepad_reading(&mut guest, reconnected, 40, 0x0004);
    vcall(&mut guest, 6, [reconnected, OUT, 0, 0]);
    let replacement_device = guest.u64_at(OUT);
    assert_ne!(replacement_device, first_device);
    let replacement_reading = next(&mut guest, last, replacement_device).unwrap();
    assert_gamepad_reading(&mut guest, replacement_reading, 40, 0x0004);
    assert_eq!(
        previous(&mut guest, replacement_reading, replacement_device),
        Err(READING_NOT_FOUND)
    );

    for reading in [
        first,
        after_first,
        after_second,
        after_third,
        last,
        before_last,
        before_third,
        before_second,
        filtered_next,
        filtered_previous,
        reconnected,
        replacement_reading,
    ] {
        assert_eq!(vcall(&mut guest, 2, [reading, 0, 0, 0]), 0);
    }
    for object in [first_device, second_device, replacement_device, input] {
        assert_eq!(vcall(&mut guest, 2, [object, 0, 0, 0]), 0);
    }
}

#[test]
fn gamepad_history_limits_entries_per_slot_and_ages_out_references() {
    let clock = Arc::new(MockClock::new(0));
    let mut guest = guest(Arc::clone(&clock));
    assert_eq!(guest.call("GameInputCreate", &[OUT]), 0);
    let input = guest.u64_at(OUT);
    let neutral = XInputControllerState::default();
    assert!(guest.state.set_xinput_controller(1, Some(neutral)));
    let quiet_slot = current_gamepad(&mut guest, input, 0);
    assert!(guest.state.set_xinput_controller(0, Some(neutral)));
    let crowded_slot = current_gamepad(&mut guest, input, 0);
    vcall(&mut guest, 6, [crowded_slot, OUT, 0, 0]);
    let crowded_device = guest.u64_at(OUT);

    // Only slot 0 exceeds the synthetic 128-publication retention limit.
    // The slot 1 anchor remains in history although its publication is older.
    for index in 1..=128 {
        clock.advance(10);
        let pad = XInputControllerState {
            buttons: if index % 2 == 0 { 0x2000 } else { 0x1000 },
            ..neutral
        };
        assert!(guest.state.set_xinput_controller(0, Some(pad)));
    }
    let next = |guest: &mut Guest, anchor| {
        history_reading(
            guest,
            NEXT_READING_ROUTINE,
            input,
            anchor,
            INPUT_KIND,
            crowded_device,
        )
    };
    assert_eq!(next(&mut guest, crowded_slot), Err(REFERENCE_TOO_OLD));
    let oldest_retained = next(&mut guest, quiet_slot).unwrap();
    assert_gamepad_reading(&mut guest, oldest_retained, 1, 0x0004);
    let fresh = current_gamepad(&mut guest, input, crowded_device);
    assert_gamepad_reading(&mut guest, fresh, 128, 0x0008);
    assert_eq!(next(&mut guest, fresh), Err(READING_NOT_FOUND));

    // The quiet-slot anchor is still recent just before the half-second cutoff.
    clock.advance(5_000_000 - 1_280 - 10);
    let recent = next(&mut guest, quiet_slot).unwrap();
    assert_gamepad_reading(&mut guest, recent, 1, 0x0004);
    clock.advance(20);
    assert_eq!(next(&mut guest, quiet_slot), Err(REFERENCE_TOO_OLD));
    assert_gamepad_reading(&mut guest, oldest_retained, 1, 0x0004);

    // Latest polling still works even after the history window has moved past
    // every publication of this slot. Held readings remain immutable.
    clock.advance(1_280);
    assert_eq!(next(&mut guest, fresh), Err(REFERENCE_TOO_OLD));
    let still_current = current_gamepad(&mut guest, input, crowded_device);
    assert_gamepad_reading(&mut guest, still_current, 128, 0x0008);
    assert_gamepad_reading(&mut guest, quiet_slot, 0, 0);
    for reading in [
        quiet_slot,
        crowded_slot,
        oldest_retained,
        fresh,
        recent,
        still_current,
    ] {
        assert_eq!(vcall(&mut guest, 2, [reading, 0, 0, 0]), 0);
    }
    for object in [crowded_device, input] {
        assert_eq!(vcall(&mut guest, 2, [object, 0, 0, 0]), 0);
    }
}
