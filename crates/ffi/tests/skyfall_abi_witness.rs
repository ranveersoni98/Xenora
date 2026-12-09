// SPDX-License-Identifier: GPL-3.0-or-later
//! SKYFALL V73 independent C layout witness for `include/xenora.h`.
//!
//! A small original C program is compiled with the host C compiler and
//! prints `sizeof`/`offsetof` for every public wire struct. The Rust side
//! compares those numbers with the `#[repr(C)]` definitions actually linked
//! into the library, so header/Rust drift fails as a value mismatch rather
//! than as corrupted marshalling on a device. This witness covers the host
//! C ABI only; it makes no claim about any guest calling convention.

use std::collections::HashMap;
use std::process::Command;
use xenora_ffi::{
    xenora_controller_input, xenora_controller_raw, xenora_input_state, xenora_xinput_battery,
    xenora_xinput_state, xenora_xinput_vibration,
};

const C_SOURCE: &str = r#"
#include <stddef.h>
#include <stdio.h>
#include "xenora.h"
#define P(s, f) printf("%s.%s %zu\n", #s, #f, offsetof(s, f))
#define S(s) printf("%s.size %zu\n", #s, sizeof(s))
int main(void) {
    S(xenora_input_state);
    P(xenora_input_state, buttons); P(xenora_input_state, stick_x);
    P(xenora_input_state, stick_y); P(xenora_input_state, mouse_dx);
    P(xenora_input_state, mouse_dy); P(xenora_input_state, mouse_buttons);
    P(xenora_input_state, connected); P(xenora_input_state, reserved);
    S(xenora_controller_input);
    P(xenora_controller_input, state);
    P(xenora_controller_input, left_trigger);
    P(xenora_controller_input, right_trigger);
    S(xenora_xinput_state);
    P(xenora_xinput_state, buttons); P(xenora_xinput_state, left_trigger);
    P(xenora_xinput_state, right_trigger); P(xenora_xinput_state, left_x);
    P(xenora_xinput_state, left_y); P(xenora_xinput_state, right_x);
    P(xenora_xinput_state, right_y); P(xenora_xinput_state, connected);
    P(xenora_xinput_state, features); P(xenora_xinput_state, reserved);
    S(xenora_xinput_battery);
    P(xenora_xinput_battery, present); P(xenora_xinput_battery, state);
    P(xenora_xinput_battery, level); P(xenora_xinput_battery, reserved);
    S(xenora_xinput_vibration);
    P(xenora_xinput_vibration, sequence); P(xenora_xinput_vibration, left_motor);
    P(xenora_xinput_vibration, right_motor); P(xenora_xinput_vibration, connected);
    P(xenora_xinput_vibration, enabled); P(xenora_xinput_vibration, reserved);
    S(xenora_controller_raw);
    P(xenora_controller_raw, elements); P(xenora_controller_raw, left_x);
    P(xenora_controller_raw, left_y); P(xenora_controller_raw, right_x);
    P(xenora_controller_raw, right_y); P(xenora_controller_raw, left_trigger);
    P(xenora_controller_raw, right_trigger); P(xenora_controller_raw, features);
    P(xenora_controller_raw, reserved);
    return 0;
}
"#;

fn c_layouts() -> HashMap<String, usize> {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = std::env::temp_dir().join(format!("xenora-skyfall-abi-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("witness.c");
    let binary = dir.join("witness");
    std::fs::write(&source, C_SOURCE).unwrap();
    let compiled = Command::new("cc")
        .arg(&source)
        .arg("-I")
        .arg(manifest.join("include"))
        .arg("-o")
        .arg(&binary)
        .output()
        .expect("host C compiler (cc) must be available for the ABI witness");
    assert!(
        compiled.status.success(),
        "witness compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let ran = Command::new(&binary)
        .output()
        .expect("compiled ABI witness must run");
    assert!(ran.status.success());
    let _ = std::fs::remove_dir_all(&dir);
    String::from_utf8(ran.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            let (key, value) = line.rsplit_once(' ').expect("witness line shape");
            // The header uses the C spelling; normalize to it exactly.
            (
                key.to_owned(),
                value.parse::<usize>().expect("witness number"),
            )
        })
        .collect()
}

#[test]
fn c_header_layouts_match_rust_repr_c_definitions() {
    let c = c_layouts();
    macro_rules! check {
        ($key:expr, $rust:expr) => {
            assert_eq!(
                c.get($key).copied(),
                Some($rust),
                "C/Rust layout mismatch at {}",
                $key
            )
        };
    }
    check!(
        "xenora_input_state.size",
        std::mem::size_of::<xenora_input_state>()
    );
    check!(
        "xenora_input_state.buttons",
        std::mem::offset_of!(xenora_input_state, buttons)
    );
    check!(
        "xenora_input_state.stick_x",
        std::mem::offset_of!(xenora_input_state, stick_x)
    );
    check!(
        "xenora_input_state.stick_y",
        std::mem::offset_of!(xenora_input_state, stick_y)
    );
    check!(
        "xenora_input_state.mouse_dx",
        std::mem::offset_of!(xenora_input_state, mouse_dx)
    );
    check!(
        "xenora_input_state.mouse_dy",
        std::mem::offset_of!(xenora_input_state, mouse_dy)
    );
    check!(
        "xenora_input_state.mouse_buttons",
        std::mem::offset_of!(xenora_input_state, mouse_buttons)
    );
    check!(
        "xenora_input_state.connected",
        std::mem::offset_of!(xenora_input_state, connected)
    );
    check!(
        "xenora_input_state.reserved",
        std::mem::offset_of!(xenora_input_state, reserved)
    );

    check!(
        "xenora_controller_input.size",
        std::mem::size_of::<xenora_controller_input>()
    );
    check!(
        "xenora_controller_input.state",
        std::mem::offset_of!(xenora_controller_input, state)
    );
    check!(
        "xenora_controller_input.left_trigger",
        std::mem::offset_of!(xenora_controller_input, left_trigger)
    );
    check!(
        "xenora_controller_input.right_trigger",
        std::mem::offset_of!(xenora_controller_input, right_trigger)
    );

    check!(
        "xenora_xinput_state.size",
        std::mem::size_of::<xenora_xinput_state>()
    );
    check!(
        "xenora_xinput_state.buttons",
        std::mem::offset_of!(xenora_xinput_state, buttons)
    );
    check!(
        "xenora_xinput_state.left_trigger",
        std::mem::offset_of!(xenora_xinput_state, left_trigger)
    );
    check!(
        "xenora_xinput_state.right_trigger",
        std::mem::offset_of!(xenora_xinput_state, right_trigger)
    );
    check!(
        "xenora_xinput_state.left_x",
        std::mem::offset_of!(xenora_xinput_state, left_x)
    );
    check!(
        "xenora_xinput_state.left_y",
        std::mem::offset_of!(xenora_xinput_state, left_y)
    );
    check!(
        "xenora_xinput_state.right_x",
        std::mem::offset_of!(xenora_xinput_state, right_x)
    );
    check!(
        "xenora_xinput_state.right_y",
        std::mem::offset_of!(xenora_xinput_state, right_y)
    );
    check!(
        "xenora_xinput_state.connected",
        std::mem::offset_of!(xenora_xinput_state, connected)
    );
    check!(
        "xenora_xinput_state.features",
        std::mem::offset_of!(xenora_xinput_state, features)
    );
    check!(
        "xenora_xinput_state.reserved",
        std::mem::offset_of!(xenora_xinput_state, reserved)
    );

    check!(
        "xenora_xinput_battery.size",
        std::mem::size_of::<xenora_xinput_battery>()
    );
    check!(
        "xenora_xinput_battery.present",
        std::mem::offset_of!(xenora_xinput_battery, present)
    );
    check!(
        "xenora_xinput_battery.state",
        std::mem::offset_of!(xenora_xinput_battery, state)
    );
    check!(
        "xenora_xinput_battery.level",
        std::mem::offset_of!(xenora_xinput_battery, level)
    );
    check!(
        "xenora_xinput_battery.reserved",
        std::mem::offset_of!(xenora_xinput_battery, reserved)
    );

    check!(
        "xenora_xinput_vibration.size",
        std::mem::size_of::<xenora_xinput_vibration>()
    );
    check!(
        "xenora_xinput_vibration.sequence",
        std::mem::offset_of!(xenora_xinput_vibration, sequence)
    );
    check!(
        "xenora_xinput_vibration.left_motor",
        std::mem::offset_of!(xenora_xinput_vibration, left_motor)
    );
    check!(
        "xenora_xinput_vibration.right_motor",
        std::mem::offset_of!(xenora_xinput_vibration, right_motor)
    );
    check!(
        "xenora_xinput_vibration.connected",
        std::mem::offset_of!(xenora_xinput_vibration, connected)
    );
    check!(
        "xenora_xinput_vibration.enabled",
        std::mem::offset_of!(xenora_xinput_vibration, enabled)
    );
    check!(
        "xenora_xinput_vibration.reserved",
        std::mem::offset_of!(xenora_xinput_vibration, reserved)
    );

    check!(
        "xenora_controller_raw.size",
        std::mem::size_of::<xenora_controller_raw>()
    );
    check!(
        "xenora_controller_raw.elements",
        std::mem::offset_of!(xenora_controller_raw, elements)
    );
    check!(
        "xenora_controller_raw.left_x",
        std::mem::offset_of!(xenora_controller_raw, left_x)
    );
    check!(
        "xenora_controller_raw.left_y",
        std::mem::offset_of!(xenora_controller_raw, left_y)
    );
    check!(
        "xenora_controller_raw.right_x",
        std::mem::offset_of!(xenora_controller_raw, right_x)
    );
    check!(
        "xenora_controller_raw.right_y",
        std::mem::offset_of!(xenora_controller_raw, right_y)
    );
    check!(
        "xenora_controller_raw.left_trigger",
        std::mem::offset_of!(xenora_controller_raw, left_trigger)
    );
    check!(
        "xenora_controller_raw.right_trigger",
        std::mem::offset_of!(xenora_controller_raw, right_trigger)
    );
    check!(
        "xenora_controller_raw.features",
        std::mem::offset_of!(xenora_controller_raw, features)
    );
    check!(
        "xenora_controller_raw.reserved",
        std::mem::offset_of!(xenora_controller_raw, reserved)
    );
}
