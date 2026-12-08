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

fn guest(clock: Arc<MockClock>) -> Guest {
    // Public v0 Win64 virtual calls. Each routine loads four arguments, reads
    // the guest object's vtable and calls a literal slot before halting.
    let routines: Vec<_> = (0..=22u32)
        .map(|slot| {
            let mut code = vec![0x49, 0xbb]; // mov r11, imm64
            code.extend_from_slice(&SCRATCH.to_le_bytes());
            code.extend_from_slice(&[
                0x49, 0x8b, 0x0b, // mov rcx,[r11]
                0x49, 0x8b, 0x53, 8, // mov rdx,[r11+8]
                0x4d, 0x8b, 0x43, 16, // mov r8,[r11+16]
                0x4d, 0x8b, 0x4b, 24, // mov r9,[r11+24]
                0x48, 0x8b, 0x01, // mov rax,[rcx]
                0xff, 0x90, // call [rax+disp32]
            ]);
            code.extend_from_slice(&(8 * slot).to_le_bytes());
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

fn vcall(g: &mut Guest, slot: usize, args: [u64; 4]) -> u64 {
    for (index, arg) in args.into_iter().enumerate() {
        g.memory.write_u64(SCRATCH + 8 * index as u64, arg).unwrap();
    }
    let (cpu, exit) = g.execute(routine(slot), 1_000);
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(cpu.get(Register::Rsp), STACK_TOP);
    cpu.get(Register::Rax)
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
