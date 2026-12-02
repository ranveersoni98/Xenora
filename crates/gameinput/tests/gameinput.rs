// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::{Arc, Mutex};

use xenora_gameinput::{
    DeviceDescriptor, DeviceEventKind, DeviceFilter, DeviceKind, GAMEPAD_BUTTON_A, GameInputHost,
    GamepadState, InputError, InputState, KeyboardState, MAX_DEVICES, MAX_EVENTS_PER_CALLBACK,
    MAX_READINGS, MOUSE_BUTTON_LEFT, MouseState, ReadingSequence,
};

fn descriptor(kind: DeviceKind, name: &str) -> DeviceDescriptor {
    DeviceDescriptor::new(kind, 0x045e, 0x02ff, name)
}

fn gamepad(host: &GameInputHost, name: &str) -> xenora_gameinput::DeviceId {
    host.connect_device(descriptor(DeviceKind::Gamepad, name))
        .unwrap()
}

#[test]
fn timestamped_readings_support_current_next_previous_and_temporal_queries() {
    let host = GameInputHost::new();
    let pad = gamepad(&host, "pad");
    let keyboard = host
        .connect_device(descriptor(DeviceKind::Keyboard, "keys"))
        .unwrap();
    let mouse = host
        .connect_device(descriptor(DeviceKind::Mouse, "mouse"))
        .unwrap();

    let first = host
        .publish_reading(
            pad,
            100,
            InputState::Gamepad(GamepadState {
                buttons: GAMEPAD_BUTTON_A,
                ..GamepadState::default()
            }),
        )
        .unwrap();
    host.publish_reading(
        keyboard,
        200,
        InputState::Keyboard(KeyboardState::default().with_key(0x41)),
    )
    .unwrap();
    let third = host
        .publish_reading(
            pad,
            300,
            InputState::Gamepad(GamepadState {
                left_trigger: 900,
                ..GamepadState::default()
            }),
        )
        .unwrap();
    host.publish_reading(
        mouse,
        250,
        InputState::Mouse(MouseState {
            x: 5,
            y: -2,
            buttons: MOUSE_BUTTON_LEFT,
            ..MouseState::default()
        }),
    )
    .unwrap();

    let current = host
        .current_reading(DeviceFilter::Kind(DeviceKind::Gamepad))
        .unwrap()
        .unwrap();
    assert_eq!(current.sequence, third);
    assert_eq!(current.timestamp_us, 300);
    assert!(matches!(current.state, InputState::Gamepad(state) if state.left_trigger == 900));
    assert_eq!(
        host.next_reading(first, DeviceFilter::Device(pad))
            .unwrap()
            .unwrap()
            .sequence,
        third
    );
    assert_eq!(
        host.previous_reading(third, DeviceFilter::Device(pad))
            .unwrap()
            .unwrap()
            .sequence,
        first
    );
    assert_eq!(
        host.temporal_reading(150, DeviceFilter::Any)
            .unwrap()
            .unwrap()
            .sequence,
        first
    );
    let at250 = host
        .temporal_reading(250, DeviceFilter::Any)
        .unwrap()
        .unwrap();
    assert_eq!(at250.timestamp_us, 250);
    assert!(
        matches!(at250.state, InputState::Mouse(state) if state.buttons & MOUSE_BUTTON_LEFT != 0)
    );
}

#[test]
fn malformed_devices_states_and_timestamps_fail_before_mutation() {
    let host = GameInputHost::new();
    for bad in ["", "bad\nname", "nonascii-é"] {
        assert!(matches!(
            host.connect_device(descriptor(DeviceKind::Gamepad, bad)),
            Err(InputError::InvalidDescriptor(_))
        ));
    }
    let long = "x".repeat(129);
    assert!(matches!(
        host.connect_device(descriptor(DeviceKind::Gamepad, &long)),
        Err(InputError::InvalidDescriptor(_))
    ));

    let pad = gamepad(&host, "pad");
    assert_eq!(
        host.publish_reading(pad, 1, InputState::Keyboard(KeyboardState::default()))
            .unwrap_err(),
        InputError::StateKindMismatch
    );
    assert_eq!(
        host.publish_reading(pad, 0, InputState::Gamepad(GamepadState::default()))
            .unwrap_err(),
        InputError::InvalidTimestamp
    );
    host.publish_reading(pad, 20, InputState::Gamepad(GamepadState::default()))
        .unwrap();
    assert_eq!(
        host.publish_reading(pad, 19, InputState::Gamepad(GamepadState::default()))
            .unwrap_err(),
        InputError::TimestampRegression
    );
    assert_eq!(
        host.current_reading(DeviceFilter::Any)
            .unwrap()
            .unwrap()
            .timestamp_us,
        20
    );
    host.disconnect_device(pad).unwrap();
    assert_eq!(
        host.publish_reading(pad, 21, InputState::Gamepad(GamepadState::default()))
            .unwrap_err(),
        InputError::DeviceNotFound
    );
    assert_eq!(
        host.disconnect_device(pad).unwrap_err(),
        InputError::DeviceNotFound
    );
}

#[test]
fn device_table_and_lifecycle_bounds_are_explicit() {
    let host = GameInputHost::new();
    let mut ids = Vec::new();
    for index in 0..MAX_DEVICES {
        ids.push(gamepad(&host, &format!("pad{index}")));
    }
    assert_eq!(
        host.connect_device(descriptor(DeviceKind::Gamepad, "overflow"))
            .unwrap_err(),
        InputError::DeviceLimit
    );
    host.disconnect_device(ids[0]).unwrap();
    let replacement = gamepad(&host, "replacement");
    assert!(host.find_device(replacement).unwrap().unwrap().connected);
    assert!(!host.find_device(ids[0]).unwrap().unwrap().connected);
    host.close();
    assert_eq!(host.devices().unwrap_err(), InputError::Closed);
    assert_eq!(
        host.connect_device(descriptor(DeviceKind::Gamepad, "closed"))
            .unwrap_err(),
        InputError::Closed
    );
}

#[test]
fn callback_dispatch_preserves_fifo_order_and_stop_unregister_semantics() {
    let host = GameInputHost::new();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&observed);
    let token = host
        .register_device_callback(move |event| {
            sink.lock().unwrap().push((event.sequence, event.kind))
        })
        .unwrap();
    let first = gamepad(&host, "first");
    let second = gamepad(&host, "second");
    host.disconnect_device(first).unwrap();
    assert_eq!(host.dispatch_device_callbacks().unwrap(), 3);
    assert_eq!(
        *observed.lock().unwrap(),
        [
            (1, DeviceEventKind::Connected),
            (2, DeviceEventKind::Connected),
            (3, DeviceEventKind::Disconnected),
        ]
    );

    assert!(host.stop_callback(token).unwrap());
    gamepad(&host, "third");
    assert_eq!(host.dispatch_device_callbacks().unwrap(), 0);
    assert!(host.unregister_callback(token).unwrap());
    assert!(!host.unregister_callback(token).unwrap());
    assert!(!host.stop_callback(token).unwrap());
    let _ = second;
}

#[test]
fn callback_backpressure_is_atomic_and_bounded() {
    let host = GameInputHost::new();
    let token = host.register_device_callback(|_| {}).unwrap();
    for index in 0..(MAX_EVENTS_PER_CALLBACK / 2) {
        let id = gamepad(&host, &format!("churn{index}"));
        host.disconnect_device(id).unwrap();
    }
    assert_eq!(
        host.connect_device(descriptor(DeviceKind::Mouse, "overflow"))
            .unwrap_err(),
        InputError::CallbackQueueFull
    );
    assert!(
        host.devices()
            .unwrap()
            .iter()
            .all(|device| device.name != "overflow")
    );
    assert_eq!(
        host.dispatch_device_callbacks().unwrap(),
        MAX_EVENTS_PER_CALLBACK
    );
    assert!(host.unregister_callback(token).unwrap());
}

#[test]
fn retained_history_is_bounded_without_losing_newest_readings() {
    let host = GameInputHost::new();
    let pad = gamepad(&host, "pad");
    let mut first = ReadingSequence(0);
    for timestamp in 1..=(MAX_READINGS as u64 + 10) {
        let sequence = host
            .publish_reading(pad, timestamp, InputState::Gamepad(GamepadState::default()))
            .unwrap();
        if timestamp == 1 {
            first = sequence;
        }
    }
    assert_eq!(
        host.previous_reading(first, DeviceFilter::Any).unwrap(),
        None
    );
    assert!(
        host.next_reading(first, DeviceFilter::Any)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        host.current_reading(DeviceFilter::Any)
            .unwrap()
            .unwrap()
            .timestamp_us,
        MAX_READINGS as u64 + 10
    );
}

#[test]
fn concurrent_independent_device_publication_preserves_every_reading() {
    let host = Arc::new(GameInputHost::new());
    let mut devices = Vec::new();
    for index in 0..4 {
        devices.push(gamepad(&host, &format!("pad{index}")));
    }
    let mut threads = Vec::new();
    for (lane, device) in devices.into_iter().enumerate() {
        let host = Arc::clone(&host);
        threads.push(std::thread::spawn(move || {
            for iteration in 1..=25u64 {
                host.publish_reading(
                    device,
                    iteration,
                    InputState::Gamepad(GamepadState {
                        buttons: 1 << lane,
                        left_trigger: iteration as u16,
                        ..GamepadState::default()
                    }),
                )
                .unwrap();
            }
            device
        }));
    }
    let mut published_devices = Vec::new();
    for thread in threads {
        published_devices.push(thread.join().unwrap());
    }
    for device in published_devices {
        let mut cursor = ReadingSequence(0);
        let mut count = 0usize;
        let mut last_timestamp = 0u64;
        while let Some(reading) = host
            .next_reading(cursor, DeviceFilter::Device(device))
            .unwrap()
        {
            assert_eq!(reading.device, device);
            assert!(reading.timestamp_us > last_timestamp);
            last_timestamp = reading.timestamp_us;
            cursor = reading.sequence;
            count += 1;
        }
        assert_eq!(count, 25);
        assert_eq!(last_timestamp, 25);
    }
    assert_eq!(
        host.temporal_reading(25, DeviceFilter::Any)
            .unwrap()
            .unwrap()
            .timestamp_us,
        25
    );
}

#[test]
fn ten_thousand_deterministic_device_and_reading_cycles_leave_reusable_state() {
    let host = GameInputHost::new();
    for cycle in 1..=10_000u64 {
        let id = gamepad(&host, "churn");
        host.publish_reading(
            id,
            cycle,
            InputState::Gamepad(GamepadState {
                buttons: (cycle as u32) & 0x3fff,
                ..GamepadState::default()
            }),
        )
        .unwrap();
        host.disconnect_device(id).unwrap();
    }
    let live = gamepad(&host, "live");
    assert!(host.find_device(live).unwrap().unwrap().connected);
    assert_eq!(
        host.current_reading(DeviceFilter::Any)
            .unwrap()
            .unwrap()
            .timestamp_us,
        10_000
    );
}
