// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave32 MUBUF sub-dword load/store encodings under the lane-isolated
//! synthetic memory ABI. AMD RDNA 2 ISA guide §§3.6.2, 7.2, 7.5 and 13.3.2:
//! the lane address is lane*4, so these narrowed forms access the low byte or
//! halfword of that lane's own word. Loads zero- or sign-extend into the whole
//! destination dword. Byte and halfword stores leave the other bytes of the
//! lane output word unchanged; the synthetic output word starts at the host
//! poison pattern. Expectations here are derived from the guide and ABI, not
//! from the production decoder.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, Rejection, words};
use xenora_shader::{Architecture, compile};

const WAIT_READ: u32 = 0xbf8c_3f70;
const WAIT_WRITE: u32 = 0xbbfd_0000;
const END: u32 = 0xbf81_0000;
const POISON: u32 = 0xa5a5_a5a5;

type LoadCase = (u32, &'static str, fn(u32) -> u32);
type StoreCase = (u32, &'static str, fn(u32, u32) -> u32);

const LOADS: [LoadCase; 5] = [
    (0xe020_2000, "buffer_load_ubyte", |x| x & 0xff),
    (0xe024_2000, "buffer_load_sbyte", |x| {
        let low = x & 0xff;
        if low & 0x80 != 0 {
            low | 0xffff_ff00
        } else {
            low
        }
    }),
    (0xe028_2000, "buffer_load_ushort", |x| x & 0xffff),
    (0xe02c_2000, "buffer_load_sshort", |x| {
        let low = x & 0xffff;
        if low & 0x8000 != 0 {
            low | 0xffff_0000
        } else {
            low
        }
    }),
    (0xe030_2000, "buffer_load_dword", |x| x),
];
const STORES: [StoreCase; 3] = [
    (0xe060_2000, "buffer_store_byte", |old, x| {
        (old & 0xffff_ff00) | (x & 0xff)
    }),
    (0xe068_2000, "buffer_store_short", |old, x| {
        (old & 0xffff_0000) | (x & 0xffff)
    }),
    (0xe070_2000, "buffer_store_dword", |_, x| x),
];

fn input(seed: u32) -> Vec<u32> {
    (0..64)
        .map(|lane| {
            let base = match lane % 8 {
                0 => 0,
                1 => 1,
                2 => 0x7f,
                3 => 0x80,
                4 => 0xff,
                5 => 0x8000,
                6 => 0xffff,
                _ => 0x1234_5678,
            };
            base ^ seed.wrapping_mul(0x0101_0101) ^ (lane as u32 / 8) << 24
        })
        .collect()
}

fn load_program(first: u32) -> Vec<u8> {
    words(&[
        first,
        0x8000_0100, // v1, v0, s[0:3]
        WAIT_READ,
        0xe070_2000,
        0x8001_0100, // store v1 through s[4:7]
        WAIT_WRITE,
        END,
    ])
}

fn store_program(first: u32) -> Vec<u8> {
    words(&[
        0xe030_2000,
        0x8000_0100, // load the source dword
        WAIT_READ,
        first,
        0x8001_0100, // store v1 through s[4:7]
        WAIT_WRITE,
        END,
    ])
}

fn positive_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (first, name, extend) in LOADS {
        for (seed, len) in [(0, 64), (0x12, 64), (0x80, 64), (0xa5, 64), (0, 7), (0, 35)] {
            let mut data = input(seed);
            data.truncate(len);
            cases.push(Case {
                form: name,
                family: "load",
                label: format!("{name} seed {seed:#x} len {len}"),
                code: load_program(first),
                expected: data.iter().copied().map(extend).collect(),
                input: data,
            });
        }
    }
    for (first, name, merge) in STORES {
        for (seed, len) in [(0, 64), (0x80, 64), (0xa5, 64), (0, 7), (0, 35)] {
            let mut data = input(seed);
            data.truncate(len);
            cases.push(Case {
                form: name,
                family: "store",
                label: format!("{name} seed {seed:#x} len {len}"),
                code: store_program(first),
                expected: data.iter().copied().map(|x| merge(POISON, x)).collect(),
                input: data,
            });
        }
    }
    // The two checked-in fixtures also execute as programs. The load fixture
    // combines all four sub-dword extensions before one byte store; the store
    // fixture checks the halfword read-modify-write path.
    for seed in [0, 0x80] {
        let data = input(seed);
        let expected = data
            .iter()
            .copied()
            .map(|word| {
                let sum = LOADS[..4]
                    .iter()
                    .map(|(_, _, extend)| extend(word))
                    .fold(0u32, u32::wrapping_add);
                (POISON & 0xffff_ff00) | (sum & 0xff)
            })
            .collect();
        cases.push(Case {
            form: "mubuf-subdword-load fixture",
            family: "fixture",
            label: format!("combined load fixture seed {seed:#x}"),
            code: include_bytes!("../../../fixtures/rdna2/mubuf-subdword-load.bin").to_vec(),
            input: data.clone(),
            expected,
        });
        cases.push(Case {
            form: "mubuf-subdword-store fixture",
            family: "fixture",
            label: format!("halfword store fixture seed {seed:#x}"),
            code: include_bytes!("../../../fixtures/rdna2/mubuf-subdword-store.bin").to_vec(),
            expected: data
                .iter()
                .copied()
                .map(|word| (POISON & 0xffff_0000) | (word & 0xffff))
                .collect(),
            input: data,
        });
    }
    cases
}

#[test]
fn mubuf_subdword_matches_the_guide() {
    let cases = positive_cases();
    assert_eq!(cases.len(), 49);
    let len_7 = cases.iter().filter(|case| case.input.len() == 7).count();
    let len_35 = cases.iter().filter(|case| case.input.len() == 35).count();
    assert_eq!(len_7, 8);
    assert_eq!(len_35, 8);
    for case in &cases {
        compile(Architecture::Gfx1030, &case.code)
            .unwrap_or_else(|error| panic!("compiler rejected {}: {error:?}", case.label));
        assert_eq!(
            xenora_ref::execute(&case.code, &case.input).unwrap(),
            case.expected,
            "reference: {}",
            case.label
        );
        assert_eq!(
            independent_ref::execute(&case.code, &case.input).unwrap(),
            case.expected,
            "independent: {}",
            case.label
        );
    }
    eprintln!("mubuf_subdword: {} cases per CPU interpreter", cases.len());
}

fn rejections() -> Vec<Rejection> {
    let mut out = Vec::new();
    let canonicals = LOADS
        .iter()
        .map(|&(first, name, _)| (first, name, load_program(first)))
        .chain(
            STORES
                .iter()
                .map(|&(first, name, _)| (first, name, store_program(first))),
        );
    for (first, name, code) in canonicals {
        // OFFSET, OFFEN, IDXEN, GLC, DLC, LDS and the reserved mode bit are
        // exact: only IDXEN is set in the narrowed ABI.
        for bit in 0..18 {
            let mut mutated = code.clone();
            let word = first ^ (1 << bit);
            mutated[0..4].copy_from_slice(&word.to_le_bytes());
            out.push(Rejection {
                family: "mubuf",
                truncated: false,
                label: format!("{name} address-mode bit {bit}"),
                code: mutated,
                offset: 0,
            });
        }
        let second = u32::from_le_bytes(code[4..8].try_into().unwrap());
        // TFE, SLC, the reserved high operand bits and nonzero SOFFSET are
        // refused. Bit 31 is the required inline-zero SOFFSET selector.
        for bit in 21..32 {
            let mut mutated = code.clone();
            mutated[4..8].copy_from_slice(&(second ^ (1 << bit)).to_le_bytes());
            out.push(Rejection {
                family: "mubuf",
                truncated: false,
                label: format!("{name} second-word high bit {bit}"),
                code: mutated,
                offset: 0,
            });
        }
        for (value, label) in [
            ((second & !0xff) | 1, "nonzero index"),
            (
                (second & !(0x1f << 16)) | 26 << 16,
                "out-of-range descriptor",
            ),
        ] {
            let mut mutated = code.clone();
            mutated[4..8].copy_from_slice(&value.to_le_bytes());
            out.push(Rejection {
                family: "mubuf",
                truncated: false,
                label: format!("{name} {label}"),
                code: mutated,
                offset: 0,
            });
        }
        for prefix in 4..5 {
            out.push(Rejection {
                family: "mubuf",
                truncated: true,
                label: format!("{name} prefix {prefix}"),
                code: code[..prefix].to_vec(),
                offset: 0,
            });
        }
    }
    // D16 high-part forms, multi-word forms and atomics remain outside this
    // batch even when their operand words are otherwise canonical.
    for (first, name) in [
        (0xe064_2000, "buffer_store_byte_d16_hi"),
        (0xe06c_2000, "buffer_store_short_d16_hi"),
        (0xe034_2000, "buffer_load_dwordx2"),
        (0xe038_2000, "buffer_load_dwordx4"),
        (0xe074_2000, "buffer_store_dwordx2"),
        (0xe078_2000, "buffer_store_dwordx4"),
        (0xe0c0_2000, "buffer_atomic_swap"),
    ] {
        out.push(Rejection {
            family: "mubuf",
            truncated: false,
            label: format!("{name} unsupported neighbouring form"),
            code: load_program(first),
            offset: 0,
        });
    }
    out
}

#[test]
fn mubuf_subdword_rejects_excluded_modes_and_neighbours() {
    let rejections = rejections();
    assert_eq!(rejections.len(), 8 * (18 + 11 + 2 + 1) + 7);
    let failures = harness::check_rejected(&rejections);
    failures.assert_none("excluded MUBUF encodings were accepted");
    eprintln!(
        "mubuf_subdword: {} rejections per CPU interpreter/compiler",
        rejections.len()
    );
}

#[test]
fn mubuf_subdword_requires_full_wave32_exec() {
    let mut code = vec![0xbefe_0381]; // s_mov_b32 exec_lo, 1
    code.extend([
        0xe020_2000,
        0x8000_0100,
        WAIT_READ,
        0xe070_2000,
        0x8001_0100,
        WAIT_WRITE,
        END,
    ]);
    let code = words(&code);
    assert!(compile(Architecture::Gfx1030, &code).is_err());
    assert!(xenora_ref::execute(&code, &input(0)).is_err());
    assert!(independent_ref::execute(&code, &input(0)).is_err());
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn mubuf_subdword_matches_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = positive_cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the guide");
    eprintln!(
        "mubuf_subdword: {} Metal cases in {programs} programs",
        cases.len()
    );
}
