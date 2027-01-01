// SPDX-License-Identifier: GPL-3.0-or-later
use sha2::{Digest, Sha256};
use xenora_shader::{
    Architecture::Gfx1030,
    air::{Error, Target},
    compile,
};

const ADD: &[u8] = include_bytes!("../../../fixtures/rdna2/add.bin");
const SHIFTS: &[u8] = include_bytes!("../../../fixtures/rdna2/shifts.bin");
const INTEGER: &[u8] = include_bytes!("../../../fixtures/rdna2/vop3-integer.bin");
const TERNARY: &[u8] = include_bytes!("../../../fixtures/rdna2/vop3-int-ternary.bin");
const HALF: &[u8] = include_bytes!("../../../fixtures/rdna2/vop3-half-conversion.bin");
// Synthetic policy inputs only. No Metal device is involved.
const TARGET: Target = Target {
    apple_family: 9,
    air27_compute_probe_passed: true,
    half_conversion_probe_passed: false,
};

#[test]
fn probe_is_required_even_before_cache_lookup() {
    assert_eq!(
        xenora_shader::air::probe_library().unwrap(),
        TARGET.compile(Gfx1030, ADD).unwrap().metallib
    );
    let mut target = TARGET;
    target.air27_compute_probe_passed = false;
    assert!(matches!(
        target.cache_key(Gfx1030, ADD),
        Err(Error::UnprobedTarget)
    ));
    target = TARGET;
    target.apple_family = 10;
    assert_ne!(
        target.cache_key(Gfx1030, ADD).unwrap(),
        TARGET.cache_key(Gfx1030, ADD).unwrap()
    );
    assert_ne!(
        TARGET.cache_key(Gfx1030, ADD).unwrap(),
        TARGET.cache_key(Gfx1030, SHIFTS).unwrap()
    );
}

#[test]
fn half_conversions_have_a_separate_probe_and_cache_identity() {
    use xenora_shader::air::half::{ProbeError, verify};
    let target = Target {
        half_conversion_probe_passed: true,
        ..TARGET
    };
    assert_ne!(
        TARGET.cache_key(Gfx1030, HALF).unwrap(),
        target.cache_key(Gfx1030, HALF).unwrap()
    );
    assert!(matches!(
        TARGET.compile(Gfx1030, HALF),
        Err(Error::UnprobedHalf { .. })
    ));
    for code in [
        HALF,
        include_bytes!("../../../fixtures/rdna2/vop1-f16-conversions.bin"),
    ] {
        assert_eq!(
            target.compile(Gfx1030, code).unwrap().reference.msl,
            compile(Gfx1030, code).unwrap().msl
        );
    }
    assert!(matches!(
        verify(|_, _| Ok::<_, ()>(Vec::new())),
        Err(ProbeError::Count { actual: 0 })
    ));
    assert!(matches!(
        verify(|_, xs| Ok::<_, ()>(vec![0; xs.len()])),
        Err(ProbeError::Mismatch { input: 1, .. })
    ));
}

#[test]
fn prebuild_orders_misses_and_keeps_the_earliest_duplicate() {
    use xenora_shader::air::prebuild::{Failure, Program, run};
    let mut file = std::io::Cursor::new(vec![0u8; (1 << 20) + 4096]);
    let mut place = |offset: usize, bytes: &[u8], early| {
        file.get_mut()[offset..offset + bytes.len()].copy_from_slice(bytes);
        Program {
            offset: offset as u64,
            length: bytes.len(),
            early,
        }
    };
    let later = place(0, ADD, false);
    let first = place(128, ADD, true);
    let heavy = place(512, TERNARY, true);
    let hit = place(1024, INTEGER, true);
    let crossing = place(128 + (1 << 20) - 4, SHIFTS, true);
    let invalid = place(2048, &[0, 0, 0, 0], false);
    let mut got = Vec::new();
    let cached = TARGET.cache_key(Gfx1030, INTEGER).unwrap();
    run(
        &mut file,
        Gfx1030,
        TARGET,
        &[later, hit, crossing, heavy, invalid, first, first],
        |key| key == &cached,
        |p, k| got.push((p, k.is_ok())),
    )
    .unwrap();
    assert_eq!(
        got,
        [
            (heavy, true),
            (first, true),
            (crossing, true),
            (invalid, false)
        ]
    );
    let bad = Program {
        offset: u64::MAX,
        ..later
    };
    assert!(matches!(
        run(
            &mut file,
            Gfx1030,
            TARGET,
            &[bad],
            |_| false,
            |_, _| panic!()
        ),
        Err(Failure::InvalidSpan(_))
    ));
}

#[test]
fn unsupported_memory_and_invalid_code_never_return_a_library() {
    let ds = include_bytes!("../../../fixtures/rdna2/ds-add-f32-copy.bin");
    assert!(matches!(
        TARGET.compile(Gfx1030, ds),
        Err(Error::Unsupported { .. })
    ));
    assert!(matches!(
        TARGET.compile(Gfx1030, &[]),
        Err(Error::Frontend(_))
    ));
}

#[test]
fn word_kernels_preserve_reference_and_wrap_bitcode() {
    for code in [
        ADD,
        SHIFTS,
        include_bytes!("../../../fixtures/rdna2/ashr.bin"),
        include_bytes!("../../../fixtures/rdna2/bitwise-branch.bin"),
        include_bytes!("../../../fixtures/rdna2/vector-integer.bin"),
        INTEGER,
        TERNARY,
        include_bytes!("../../../fixtures/rdna2/vop3-mul32.bin"),
        include_bytes!("../../../fixtures/rdna2/float-exact.bin"),
        include_bytes!("../../../fixtures/rdna2/mubuf-subdword-load.bin"),
        include_bytes!("../../../fixtures/rdna2/mubuf-subdword-store.bin"),
    ] {
        let kernel = TARGET.compile(Gfx1030, code).unwrap();
        assert_eq!(kernel.reference.msl, compile(Gfx1030, code).unwrap().msl);
        let lib = kernel.metallib;
        let field = |i: usize| u64::from_le_bytes(lib[i..i + 8].try_into().unwrap()) as usize;
        assert_eq!(&lib[..4], b"MTLB");
        assert_eq!(field(16), lib.len());
        assert_eq!(field(24), 88);
        assert_eq!(field(40), 96 + field(32));
        assert_eq!(field(56), field(40) + 8);
        assert_eq!(field(72), field(56) + 8);
        let wrapped = &lib[field(72)..];
        assert_eq!(wrapped.len(), field(80));
        assert_eq!(wrapped.len() % 16, 0);
        assert_eq!(&wrapped[..4], &0x0b17_c0deu32.to_le_bytes());
        assert_eq!(&wrapped[20..24], b"BC\xc0\xde");
        let hash = lib.windows(6).position(|w| w == b"HASH\x20\0").unwrap() + 6;
        assert_eq!(&lib[hash..hash + 32], &Sha256::digest(wrapped)[..]);
        let size = u32::from_le_bytes(wrapped[12..16].try_into().unwrap()) as usize;
        assert!(wrapped[20 + size..].iter().all(|&b| b == 0));
    }
}

/// Only the target triple and layout are replaced for this CPU check. AIR
/// metadata, Metal acceptance and device execution need separate verification.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[test]
#[ignore = "requires llvm-dis and lli in LLVM_BIN; CPU semantics only"]
fn execute_emitted_word_kernels_on_arm64() {
    use std::fmt::Write as _;
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let bin = std::path::PathBuf::from(std::env::var_os("LLVM_BIN").unwrap());
    let run = |tool: &str, args: &[&str], data: &[u8]| {
        let mut child = Command::new(bin.join(tool))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(data).unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success(), "{tool}: {}", result.status);
        String::from_utf8(result.stdout).unwrap()
    };
    let inputs = [
        0u32, 1, 7, 8, 31, 32, 0x80000001, 0xfffffffe, 0xffffffff, 0xdeadbeef, 0x12345678,
    ];
    // The two multi-operation vectors come from the independent integer_one
    // and ternary_one oracles in tests/acceptance/tests/v9_vop3_arithmetic_fixtures.rs.
    for (code, expected) in [
        (
            include_bytes!("../../../fixtures/rdna2/vector-convert.bin").as_slice(),
            std::array::from_fn(|i| {
                let x = inputs[i];
                let bytes = x.to_le_bytes();
                (x as i32 as f32).to_bits()
                    ^ (x as f32).to_bits()
                    ^ (bytes[0] as f32).to_bits()
                    ^ (bytes[1] as f32).to_bits()
                    ^ (bytes[3 - i % 2] as f32).to_bits()
                    ^ (16777217u32 as f32).to_bits()
                    ^ (-16f32).to_bits()
            }),
        ),
        (
            include_bytes!("../../../fixtures/rdna2/vop3-unary-integer.bin").as_slice(),
            inputs.map(|x| {
                let a = !x;
                let b = a.reverse_bits();
                let c = if b == 0 { u32::MAX } else { b.leading_zeros() };
                let d = if c == 0 { u32::MAX } else { c.trailing_zeros() };
                let e = if d == 0 || d == u32::MAX {
                    u32::MAX
                } else {
                    d.leading_zeros()
                };
                a ^ b ^ c ^ d ^ e
            }),
        ),
        // IEEE binary16 round trips (Python struct 'e'), canonical positive
        // quiet NaNs and saturating signed/unsigned integer conversions.
        (
            HALF,
            [
                0, 0, 0, 0, 0, 0, 0x80000000, 0x7fc00001, 0x7fc00000, 0xff800010, 0,
            ],
        ),
        (
            INTEGER,
            [
                0xffffffff, 0xfffffffe, 0xfffaa2b4, 0xfffffd87, 0xfffe5a50, 0xfffffc1f, 0x7ffffffe,
                0xf801000e, 0xff010000, 0xc7310241, 0x236288aa,
            ],
        ),
        (
            TERNARY,
            [
                0, 0x103, 0x385, 0x808, 0x8000001d, 0, 0xc0000103, 0x7ffffff8, 0x7ffffffd,
                0x0873b874, 0xb23260ca,
            ],
        ),
        (ADD, inputs.map(|x| x.wrapping_add(0x12345678))),
        (
            SHIFTS,
            inputs.map(|x| 0x80000001u32.wrapping_shr(x) ^ 0x80000003u32.wrapping_shl(x)),
        ),
        (
            include_bytes!("../../../fixtures/rdna2/mubuf-subdword-store.bin").as_slice(),
            inputs.map(|x| 0xabcd0000 | (x & 65535)),
        ),
        (
            include_bytes!("../../../fixtures/rdna2/mubuf-subdword-load.bin").as_slice(),
            inputs.map(|x| 0xabcd1200 | (x.wrapping_mul(4) & 255)),
        ),
        (
            include_bytes!("../../../fixtures/rdna2/float-exact.bin").as_slice(),
            inputs.map(|x| {
                if x & 0x400000 == 0 {
                    8.75f32.to_bits()
                } else {
                    10.0f32.to_bits()
                }
            }),
        ),
    ] {
        let target = Target {
            half_conversion_probe_passed: code == HALF,
            ..TARGET
        };
        let lib = target.compile(Gfx1030, code).unwrap().metallib;
        let start = u64::from_le_bytes(lib[72..80].try_into().unwrap()) as usize;
        let ir = run("llvm-dis", &["-", "-o", "-"], &lib[start..]);
        assert!(ir.contains("air64_v27-apple-macosx15.0.0"));
        assert!(ir.contains("!air.kernel"));
        let mut host = ir
            .lines()
            .filter(|line| !line.starts_with("target "))
            .collect::<Vec<_>>()
            .join("\n");
        host.push_str("\n@src = addrspace(1) global [11 x i32] zeroinitializer\n@dst = addrspace(1) global [11 x i32] zeroinitializer\ndefine i32 @main() {\n");
        for (i, (x, y)) in inputs.into_iter().zip(expected).enumerate() {
            writeln!(host, "
              %s{i} = getelementptr i32, ptr addrspace(1) @src, i32 {i}
              %d{i} = getelementptr i32, ptr addrspace(1) @dst, i32 {i}
              store i32 {x}, ptr addrspace(1) %s{i}
              store i32 {}, ptr addrspace(1) %d{i}
              call void @xenora_compute(ptr addrspace(1) @src, ptr addrspace(1) @dst, <3 x i32> <i32 {i}, i32 0, i32 0>)
              %got{i} = load i32, ptr addrspace(1) %d{i}
              %ok{i} = icmp eq i32 %got{i}, {y}
              br i1 %ok{i}, label %next{i}, label %bad{i}
             bad{i}: ret i32 {}
             next{i}:",0xabcd1234u32,i+1).unwrap();
        }
        host.push_str("ret i32 0\n}\n");
        run("lli", &["-"], host.as_bytes());
    }
}
