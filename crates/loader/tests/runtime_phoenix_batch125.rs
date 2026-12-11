// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH, routine};
const P: &str = "api-ms-win-crt-private-l1-1-0.dll";
const IMPORTS: &[(&str, &str)] = &[
    (P, "_o___stdio_common_vsprintf"),
    (P, "_o___stdio_common_vsprintf_s"),
    (P, "_o___stdio_common_vsnprintf_s"),
    (P, "_o___stdio_common_vswprintf"),
    (P, "_o___stdio_common_vswprintf_s"),
    (P, "_o__errno"),
    ("ucrtbase.dll", "_errno"),
    (P, "_o__initialize_onexit_table"),
    (P, "_o__register_onexit_function"),
    (P, "_o__execute_onexit_table"),
    (P, "_o__crt_atexit"),
    (P, "_o__cexit"),
    (P, "_o___std_exception_copy"),
    (P, "_o___std_exception_destroy"),
    (P, "_o__configure_narrow_argv"),
    (P, "_o__initialize_narrow_environment"),
];
#[test]
fn private_formats_and_errno() {
    let mut g = Guest::new(IMPORTS, &[]);
    let format = SCRATCH;
    let out = SCRATCH + 128;
    let va = SCRATCH + 256;
    let public = g.call("_errno", &[]);
    let private = g.call("_o__errno", &[]);
    g.memory.write_u32(public, 77).unwrap();
    g.memory.write_bytes(format, b"%d\0").unwrap();
    g.memory.write_u64(va, 12345).unwrap();
    assert_eq!(
        g.call("_o___stdio_common_vsprintf", &[2, out, 32, format, 0, va]),
        5
    );
    assert_eq!(g.memory.read_u8(out + 4).unwrap(), b'5');
    assert_eq!(
        g.call("_o___stdio_common_vsprintf_s", &[0, out, 32, format, 0, va]),
        5
    );
    assert_eq!(
        g.call(
            "_o___stdio_common_vsnprintf_s",
            &[0, out, 4, u64::MAX, format, 0, va]
        ) as i32,
        -1
    );
    assert_eq!(g.memory.read_u8(out + 2).unwrap(), b'3');
    assert_eq!(g.memory.read_u8(out + 3).unwrap(), 0);
    assert_eq!(
        g.call("_o___stdio_common_vsprintf_s", &[0, out, 2, format, 0, va]) as i32,
        -1
    );
    assert_eq!(g.memory.read_u32(private).unwrap(), 34);
    assert_eq!(g.memory.read_u32(public).unwrap(), 77);
    for (i, u) in "%d".encode_utf16().chain([0]).enumerate() {
        g.memory.write_u16(format + 2 * i as u64, u).unwrap();
    }
    assert_eq!(
        g.call("_o___stdio_common_vswprintf", &[0, out, 32, format, 0, va]),
        5
    );
    assert_eq!(g.memory.read_u16(out + 8).unwrap(), 53);
    assert_eq!(
        g.call(
            "_o___stdio_common_vswprintf_s",
            &[0, out, 32, format, 0, va]
        ),
        5
    );
}
fn digit_callback(address: u64, digit: u8) -> Vec<u8> {
    let mut code = vec![0x48, 0xb8];
    code.extend(address.to_le_bytes());
    // imul ecx,[rax],10; add ecx,digit; mov [rax],ecx; ret
    code.extend([0x6b, 0x08, 0x0a, 0x83, 0xc1, digit, 0x89, 0x08, 0xc3]);
    code
}
#[test]
fn private_cleanup_executes_lifo_once() {
    let counter = SCRATCH + 128;
    let mut g = Guest::new(
        IMPORTS,
        &[digit_callback(counter, 1), digit_callback(counter, 2)],
    );
    assert_eq!(g.call("_o__initialize_onexit_table", &[SCRATCH]), 0);
    for i in 0..2 {
        assert_eq!(
            g.call("_o__register_onexit_function", &[SCRATCH, routine(i)]),
            0
        );
    }
    assert_eq!(g.call("_o__execute_onexit_table", &[SCRATCH]), 0);
    assert_eq!(g.memory.read_u32(counter).unwrap(), 21);
    assert_eq!(g.memory.read_u64(SCRATCH).unwrap(), 0);
    assert_eq!(g.call("_o__execute_onexit_table", &[SCRATCH]), 0);
    assert_eq!(g.memory.read_u32(counter).unwrap(), 21);
    g.memory.write_u32(counter, 0).unwrap();
    for i in 0..2 {
        assert_eq!(g.call("_o__crt_atexit", &[routine(i)]), 0);
    }
    g.call("_o__cexit", &[]);
    assert_eq!(g.memory.read_u32(counter).unwrap(), 21);
    g.call("_o__cexit", &[]);
    assert_eq!(g.memory.read_u32(counter).unwrap(), 21);
}
#[test]
fn exception_record_and_private_startup() {
    let mut g = Guest::new(IMPORTS, &[]);
    let src = SCRATCH;
    let dst = SCRATCH + 32;
    let msg = SCRATCH + 128;
    g.memory.write_bytes(msg, b"error\0").unwrap();
    g.memory.write_u64(src, msg).unwrap();
    g.memory.write_u8(src + 8, 1).unwrap();
    g.call("_o___std_exception_copy", &[src, dst]);
    let copy = g.memory.read_u64(dst).unwrap();
    assert_ne!(copy, msg);
    assert_ne!(copy, 0);
    assert_eq!(g.memory.read_u8(copy).unwrap(), b'e');
    g.call("_o___std_exception_destroy", &[dst]);
    assert_eq!(g.memory.read_u64(dst).unwrap(), 0);
    assert!(g.memory.read_u8(copy).is_err());
    assert_eq!(g.call("_o__configure_narrow_argv", &[1]), 0);
    assert_eq!(g.call("_o__configure_narrow_argv", &[99]), 22);
    assert_eq!(g.call("_o__initialize_narrow_environment", &[]), 0);
    assert_eq!(g.call("_o__initialize_narrow_environment", &[]), 0);
}
const W: &[(&str, &str)] = &[
    ("user32.dll", "RegisterClassExA"),
    ("user32.dll", "CreateWindowExA"),
    ("user32.dll", "ShowWindow"),
    ("user32.dll", "DestroyWindow"),
    ("user32.dll", "GetWindow"),
    ("user32.dll", "SetForegroundWindow"),
    ("user32.dll", "GetForegroundWindow"),
    ("user32.dll", "CallWindowProcW"),
];
#[test]
fn synthetic_window_focus_z_order_and_dispatch() {
    // First routine accepts creation. Second returns its WParam argument.
    let mut g = Guest::new(
        W,
        &[vec![0xb8, 1, 0, 0, 0, 0xc3], vec![0x4c, 0x89, 0xc0, 0xc3]],
    );
    let class = SCRATCH;
    let name = SCRATCH + 128;
    g.memory.write_bytes(name, b"PhoenixTest\0").unwrap();
    g.memory.write_u32(class, 80).unwrap();
    g.memory.write_u64(class + 8, routine(0)).unwrap();
    g.memory.write_u64(class + 64, name).unwrap();
    let atom = g.call("RegisterClassExA", &[class]);
    assert_ne!(atom, 0);
    let a = g.call(
        "CreateWindowExA",
        &[0, atom, 0, 0, 0, 0, 100, 100, 0, 0, 0, 0],
    );
    let b = g.call(
        "CreateWindowExA",
        &[0, atom, 0, 0, 0, 0, 100, 100, 0, 0, 0, 0],
    );
    assert_ne!(a, 0);
    assert_ne!(b, 0);
    assert_ne!(a, b);
    assert_eq!(g.call("GetWindow", &[a, 0]), b);
    g.call("ShowWindow", &[a, 1]);
    g.call("ShowWindow", &[b, 1]);
    assert_eq!(g.call("GetForegroundWindow", &[]), b);
    assert_eq!(g.call("SetForegroundWindow", &[a]), 1);
    assert_eq!(g.call("GetForegroundWindow", &[]), a);
    assert_eq!(g.call("GetWindow", &[a, 2]), b);
    assert_eq!(
        g.call("CallWindowProcW", &[routine(1), a, 0x400, 77, 99]),
        77
    );
    g.call("DestroyWindow", &[a]);
    assert_eq!(g.call("GetForegroundWindow", &[]), 0);
    g.call("DestroyWindow", &[b]);
}
