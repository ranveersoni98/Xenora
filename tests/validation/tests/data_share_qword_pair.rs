// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "../independent_ref.rs"]
mod independent_ref;
use xenora_shader::{Architecture, ENTRY_POINT, compile};

const READ: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-read2-b64-copy.bin");
const READ_ST64: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-read2st64-b64-copy.bin");
const WRITE: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-write2-b64-copy.bin");
const WRITE_ST64: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-write2st64-b64-copy.bin");
const READ_MASKS: [u32; 4] = [0, 0x55, 0xaa, 0x33];
const WRITE_MASKS: [u32; 4] = [0, 0x1357_9bdf, 0x2468_ace0, 0xdead_beef];
const FIXTURES: [(&[u8], [u32; 4]); 4] = [
    (READ, READ_MASKS),
    (READ_ST64, READ_MASKS),
    (WRITE, WRITE_MASKS),
    (WRITE_ST64, WRITE_MASKS),
];
const SIZES: [usize; 12] = [1, 7, 31, 32, 33, 63, 64, 65, 123, 257, 1024, 4096];

#[derive(Clone, Copy, Debug)]
enum Layout {
    Both,
    Duplicate,
    FirstOnly,
    Reversed,
}

fn input(count: usize, pattern: usize) -> Vec<u32> {
    (0..count)
        .map(|index| {
            let raw = match pattern {
                0 => 0,
                1 => u32::MAX,
                2 => [0, u32::MAX, 0x8000_0000, 0x7654_3210][index % 4],
                3 => (index as u32).wrapping_mul(0x61c8_8647),
                _ => unreachable!("unknown qword-pair test pattern"),
            };
            // Bits 18..22 choose distinct eight-byte positions within Wave32.
            (raw & !0x007c_0000) | (((index as u32) & 31) << 18)
        })
        .collect()
}

fn expected(masks: [u32; 4], layout: Layout, input: &[u32]) -> Vec<u32> {
    input
        .iter()
        .map(|&word| {
            let [a, b, c, d] = masks.map(|mask| word ^ mask);
            let [first, second, third, fourth] = match layout {
                Layout::Both => [a, b, c, d],
                Layout::Duplicate => [a, b, a, b],
                Layout::FirstOnly => [a, b, 0, 0],
                Layout::Reversed => [c, d, a, b],
            };
            (first << 5) ^ (second << 11) ^ (third << 17) ^ fourth
        })
        .collect()
}

fn cases() -> impl Iterator<Item = (usize, usize)> {
    SIZES
        .into_iter()
        .flat_map(|count| (0..4).map(move |pattern| (count, pattern)))
}

fn ds_at(code: &[u8], opcode: u32) -> usize {
    code.as_chunks::<4>()
        .0
        .iter()
        .position(|word| {
            let first = u32::from_le_bytes(*word);
            first >> 26 == 0x36 && (first >> 18) & 0xff == opcode
        })
        .unwrap()
        * 4
}

fn with_offsets(source: &[u8], opcode: u32, offsets: [u8; 2]) -> Vec<u8> {
    let mut code = source.to_vec();
    let ds = ds_at(source, opcode);
    code[ds..ds + 2].copy_from_slice(&offsets);
    code
}

fn equal_write_ignores_data1(source: &[u8], opcode: u32) -> Vec<u8> {
    let mut code = with_offsets(source, opcode, [0, 0]);
    // DATA1 would wrap past v255 if it were read. Both offsets select DATA0.
    code[ds_at(source, opcode) + 6] = 255;
    code
}

fn read_with_v255_destination() -> Vec<u8> {
    let mut code = READ_ST64.to_vec();
    let ds = ds_at(READ_ST64, 120);
    code[ds + 7] = 252;
    let wait = ds + 8;
    assert_eq!(&code[wait..wait + 4], &[0x7f, 0xc0, 0x8c, 0xbf]);
    // Move v[252:255] to v[10:13] after lgkmcnt(0), using LLVM-checked words.
    code.splice(
        wait + 4..wait + 4,
        [
            0xfc, 0x03, 0x14, 0x7e, 0xfd, 0x03, 0x16, 0x7e, 0xfe, 0x03, 0x18, 0x7e, 0xff, 0x03,
            0x1a, 0x7e,
        ],
    );
    code
}

fn read_at_end_of_lds() -> Vec<u8> {
    let mut code = with_offsets(READ, 119, [0, 96]);
    // Put the second seed at 768. Lane 31's base of 248 then reaches byte 1023.
    let seed = ds_at(READ, 77) + 8;
    assert_eq!(&READ[seed..seed + 4], &[0x00, 0x01, 0x34, 0xd9]);
    code[seed..seed + 2].copy_from_slice(&768_u16.to_le_bytes());
    code
}

fn compare_cpu(code: &[u8], payload: &[u32], wanted: &[u32]) {
    assert_eq!(xenora_ref::execute(code, payload).unwrap(), wanted);
    assert_eq!(independent_ref::execute(code, payload).unwrap(), wanted);
}

#[test]
fn translated_qword_pairs_match_both_cpu_interpreters() {
    for (code, masks) in FIXTURES {
        for (count, pattern) in cases() {
            let payload = input(count, pattern);
            compare_cpu(code, &payload, &expected(masks, Layout::Both, &payload));
        }
    }
}

#[test]
#[ignore = "requires native Metal validation"]
fn translated_qword_pairs_match_metal() {
    let metal = xenora_metal::NativeCompute::new().expect("native Metal");
    let mut launches = 0;
    let mut words = 0;
    let mut verify = |msl: &str, masks, layout, count, pattern| {
        let payload = input(count, pattern);
        let actual = metal.run_words(msl, ENTRY_POINT, &payload).unwrap();
        assert_eq!(
            actual,
            expected(masks, layout, &payload),
            "{layout:?}, count={count}, pattern={pattern}"
        );
        launches += 1;
        words += actual.len();
    };
    for (code, masks) in FIXTURES {
        let compiled = compile(Architecture::Gfx1030, code).unwrap();
        for (count, pattern) in cases() {
            verify(&compiled.msl, masks, Layout::Both, count, pattern);
        }
    }
    for (code, masks, layout) in [
        (
            with_offsets(READ, 119, [0, 0]),
            READ_MASKS,
            Layout::Duplicate,
        ),
        (
            with_offsets(READ_ST64, 120, [0, 0]),
            READ_MASKS,
            Layout::Duplicate,
        ),
        (
            equal_write_ignores_data1(WRITE, 78),
            WRITE_MASKS,
            Layout::FirstOnly,
        ),
        (
            equal_write_ignores_data1(WRITE_ST64, 79),
            WRITE_MASKS,
            Layout::FirstOnly,
        ),
        (
            with_offsets(READ_ST64, 120, [1, 0]),
            READ_MASKS,
            Layout::Reversed,
        ),
        (read_with_v255_destination(), READ_MASKS, Layout::Both),
        (read_at_end_of_lds(), READ_MASKS, Layout::Both),
    ] {
        let compiled = compile(Architecture::Gfx1030, &code).unwrap();
        verify(&compiled.msl, masks, layout, 65, 3);
    }
    println!("{launches} translated qword-pair LDS launches, {words} words compared");
}

#[test]
fn equal_offsets_reuse_one_read_and_skip_the_unused_pair_on_writes() {
    let payload = input(65, 3);
    for (source, opcode) in [(READ, 119), (READ_ST64, 120)] {
        let code = with_offsets(source, opcode, [0, 0]);
        let compiled = compile(Architecture::Gfx1030, &code).unwrap();
        assert_eq!(compiled.msl.matches("atomic_load_explicit").count(), 2);
        compare_cpu(
            &code,
            &payload,
            &expected(READ_MASKS, Layout::Duplicate, &payload),
        );
    }
    for (source, opcode) in [(WRITE, 78), (WRITE_ST64, 79)] {
        let code = equal_write_ignores_data1(source, opcode);
        assert!(compile(Architecture::Gfx1030, &code).is_ok());
        compare_cpu(
            &code,
            &payload,
            &expected(WRITE_MASKS, Layout::FirstOnly, &payload),
        );
    }
}

#[test]
fn qword_proof_covers_both_ends_and_preserves_full_width_offsets() {
    let payload = input(65, 2);
    let last = read_at_end_of_lds();
    assert!(compile(Architecture::Gfx1030, &last).is_ok());
    compare_cpu(
        &last,
        &payload,
        &expected(READ_MASKS, Layout::Both, &payload),
    );
    for (source, opcode, masks) in [(READ_ST64, 120, READ_MASKS), (WRITE_ST64, 79, WRITE_MASKS)] {
        // 128 * 512 is 65536. Truncating to u16 would wrap to the first qword.
        let code = with_offsets(source, opcode, [0, 128]);
        assert!(compile(Architecture::Gfx1030, &code).is_err());
        compare_cpu(
            &code,
            &payload,
            &expected(masks, Layout::FirstOnly, &payload),
        );
    }
    let reverse = with_offsets(READ_ST64, 120, [1, 0]);
    assert!(compile(Architecture::Gfx1030, &reverse).is_ok());
    compare_cpu(
        &reverse,
        &payload,
        &expected(READ_MASKS, Layout::Reversed, &payload),
    );
}

#[test]
fn qword_pairs_require_a_valid_register_span_and_wait_for_all_four_words() {
    let payload = input(32, 3);
    let upper = read_with_v255_destination();
    assert!(compile(Architecture::Gfx1030, &upper).is_ok());
    compare_cpu(
        &upper,
        &payload,
        &expected(READ_MASKS, Layout::Both, &payload),
    );
    let reject = |code: &[u8]| {
        assert!(compile(Architecture::Gfx1030, code).is_err());
        assert!(xenora_ref::execute(code, &payload).is_err());
        assert!(independent_ref::execute(code, &payload).is_err());
    };
    for (source, opcode, invalid) in [
        (READ_ST64, 120, [(5, 1), (6, 1), (7, 253), (7, 0)]),
        (
            WRITE_ST64,
            79,
            [
                (5, 255),
                (6, 255),
                (7, 1),
                (2, WRITE_ST64[ds_at(WRITE_ST64, 79) + 2] | 2),
            ],
        ),
    ] {
        for (field, byte) in invalid {
            let mut code = source.to_vec();
            code[ds_at(source, opcode) + field] = byte;
            reject(&code);
        }
    }
    let wait = ds_at(READ_ST64, 120) + 8;
    let mut clobber_high = READ_ST64.to_vec();
    // v_mov_b32_e32 v13, v5 attempts to clobber the fourth pending destination.
    clobber_high.splice(wait..wait, [0x05, 0x03, 0x1a, 0x7e]);
    reject(&clobber_high);
    let mut missing_wait = READ_ST64.to_vec();
    missing_wait.drain(wait..wait + 4);
    reject(&missing_wait);
}
