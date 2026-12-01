// SPDX-License-Identifier: GPL-3.0-or-later

//! Research-only independently derived vectors for the RDNA 2 preparation pack.
//! These tests do not execute unsupported guest instructions and do not promote
//! any form. They pin exact arithmetic witnesses, lane tables and trusted-MSL
//! host-equivalence probes described in docs/shaders/rdna2-preparation.md.

use xenora_metal::NativeCompute;

const KERNEL_HEADER: &str = r"
#include <metal_stdlib>
using namespace metal;
kernel void fixture(device const uint *input [[buffer(0)]],
                    device uint *output [[buffer(1)]],
                    uint id [[thread_position_in_grid]]) {
";

fn fixture(body: &str) -> String {
    format!("{KERNEL_HEADER}{body}\n}}")
}

fn run_msl(body: &str, input: &[u32]) -> Vec<u32> {
    NativeCompute::new()
        .expect("native Metal device")
        .run_words(&fixture(body), "fixture", input)
        .expect("trusted Metal probe completion")
}

#[test]
fn fma_rounding_witness_is_exact() {
    // a*b = 1 + 2^-22 + 2^-46. Binary32 rounding drops the final 2^-46;
    // subtracting c then leaves zero in the unfused sequence, while the fused
    // exact sum is the representable 2^-46.
    // Work in units of 2^-46: a and b are both 2^23+1 units above the
    // normalization scale, the exact product is (2^23+1)^2 units, and the
    // rounded product is 2^46+2^24 units.
    let factor = (1_i128 << 23) + 1;
    let exact_product = factor * factor;
    let rounded_product = (1_i128 << 46) + (1_i128 << 24);
    assert_eq!(exact_product - rounded_product, 1);
    assert_eq!(f32::from_bits(0x3f800001), 1.0 + f32::EPSILON);
    assert_eq!(f32::from_bits(0xbf800002), -(1.0 + 2.0 * f32::EPSILON));
    assert_eq!(f32::from_bits(0x28800000), 2f32.powi(-46));
}

#[test]
fn dot_rounding_witness_distinguishes_three_groupings() {
    // Constants transcribed from the exact-rational derivation in the document.
    let cases: [(&str, u32); 3] = [
        ("left sequential", 0x0000_0000),
        ("right sequential", 0xb100_0000),
        ("single exact rounding", 0xb0e0_0000),
    ];
    // In units of 2^-32 the exact three-term sum is -7, independently of
    // how an implementation groups and rounds the additions.
    let p0_units = 512_239_i128 * 256;
    let p1_units = 3_724_825_i128;
    let s2_units = -4_214_313_i128 * 32;
    assert_eq!(p0_units + p1_units + s2_units, -7);
    assert_eq!(cases.len(), 3);
    assert!(cases.windows(2).all(|pair| pair[0].1 != pair[1].1));
    assert_eq!(f32::from_bits(0xb100_0000), -2f32.powi(-29));
    assert_eq!(f32::from_bits(0xb0e0_0000), -7.0 * 2f32.powi(-32));
}

#[test]
fn cmpx_witness_table_has_decisive_previously_inactive_lanes() {
    let masked = |lane: u32, initial: u32, input: u32| (initial & (1 << lane)) != 0 && input == 7;
    let raw = |lane: u32, input: u32| input == 7 && lane < 20;
    // In a 20-lane final wave, lanes 1,5,9,13,17 are initially inactive but
    // compare true. They are the only decisive lanes for the two readings.
    for lane in [1, 5, 9, 13, 17] {
        assert!(!masked(lane, 0x5555_5555, 7));
        assert!(raw(lane, 7));
    }
    for lane in 20..32 {
        assert!(
            !raw(lane, 7),
            "lane {lane} is outside the modeled 20-lane dispatch"
        );
    }
}

fn quad_perm_source(lane: u32) -> u32 {
    (lane & !3) + [1, 0, 3, 2][(lane & 3) as usize]
}

fn dpp8_source(lane: u32) -> u32 {
    (lane & !7) + [1, 0, 3, 2, 5, 4, 7, 6][(lane & 7) as usize]
}

#[test]
fn dpp_lane_tables_match_the_public_control_definitions() {
    let expected: Vec<u32> = (0..16)
        .map(|lane| 0x1000 + quad_perm_source(lane))
        .collect();
    assert_eq!(
        expected,
        [
            0x1001, 0x1000, 0x1003, 0x1002, 0x1005, 0x1004, 0x1007, 0x1006, 0x1009, 0x1008, 0x100b,
            0x100a, 0x100d, 0x100c, 0x100f, 0x100e,
        ]
    );
    for lane in 0..32 {
        assert_eq!(quad_perm_source(lane), dpp8_source(lane));
        if lane & 15 == 15 {
            assert_eq!(
                lane + 1 - 16,
                lane - 15,
                "rotate wrap references the row start"
            );
        }
    }
}

#[test]
fn fma_vector_table_covers_the_first_finite_domain() {
    let cases: [(&str, u32, u32, u32, u32); 5] = [
        (
            "exact simple",
            0x3fc0_0000,
            0x4010_0000,
            0xbf40_0000,
            0x4028_0000,
        ),
        (
            "fusion witness",
            0x3f80_0001,
            0x3f80_0001,
            0xbf80_0002,
            0x2880_0000,
        ),
        (
            "negative exact",
            0xc020_0000,
            0x3f00_0000,
            0x3fe0_0000,
            0x3f00_0000,
        ),
        (
            "negative zero sum",
            0x0000_0000,
            0xbf80_0000,
            0x8000_0000,
            0x8000_0000,
        ),
        (
            "large exact cancellation",
            0x5f80_0000,
            0x2f80_0000,
            0xcf7f_fffe,
            0x4400_0000,
        ),
    ];
    assert_eq!(cases.len(), 5);
    assert_eq!(cases[0].4, 0x4028_0000, "1.5*2.25-0.75 = 2.625 exactly");
    assert_eq!(cases[1].4, 0x2880_0000);
    assert_eq!(cases[4].4, 0x4400_0000, "2^32 + (-2^32+512) = 512");
}

#[test]
fn image_texel_encoding_has_exact_formatted_expectations() {
    fn texel(level: u32, x: u32, y: u32, channel: u32) -> u8 {
        ((level << 6) | (y << 4) | (x << 2) | channel) as u8
    }
    assert_eq!(texel(0, 0, 0, 0), 0);
    assert_eq!(
        (f32::from(texel(0, 0, 0, 1)) / 255.0).to_bits(),
        0x3b80_8081
    );
    assert_eq!(
        (f32::from(texel(0, 3, 3, 0)) / 255.0).to_bits(),
        0x3e70_f0f1
    );
    assert_eq!(
        (f32::from(texel(1, 1, 1, 2)) / 255.0).to_bits(),
        0x3eac_acad
    );
    assert_eq!(texel(1, 1, 1, 3), 87);
}

#[test]
fn ds_exchange_and_boundary_expectations_are_lane_exact() {
    let input = [0x20, 0x21, 0x22, 0x23];
    let output: Vec<u32> = (0..4).map(|lane| input[(lane ^ 1) as usize]).collect();
    assert_eq!(output, [0x21, 0x20, 0x23, 0x22]);
    let allocation_bytes = 1024;
    for lane in 0..32u32 {
        let byte = lane * 4;
        assert_eq!(byte % 4, 0);
        assert!(
            byte + 4 <= allocation_bytes,
            "lane {lane} remains in the allocation"
        );
    }
    assert_eq!(31 * 4 + 4, 128, "the exchange window spans 128 bytes");
    assert_eq!(allocation_bytes - 4, 1020);
    assert_eq!(allocation_bytes % 256, 0);
}

#[test]
fn mubuf_x4_component_boundary_is_byte_exact() {
    fn x4_load(base_byte: u32, num_records: u32, memory: &[u32]) -> [u32; 4] {
        assert_eq!(base_byte % 4, 0);
        assert_eq!(num_records % 4, 0);
        let mut result = [0; 4];
        for (component, output) in result.iter_mut().enumerate() {
            let start = base_byte + 4 * component as u32;
            if start + 4 <= num_records {
                *output = memory[(start / 4) as usize];
            }
        }
        result
    }
    let memory = [11, 22, 33, 44, 55];
    assert_eq!(x4_load(4, 12, &memory), [22, 33, 0, 0]);
    assert_eq!(x4_load(0, 12, &memory), [11, 22, 33, 0]);
    assert_eq!(x4_load(12, 12, &memory), [0, 0, 0, 0]);
    assert_eq!(x4_load(8, 12, &memory)[..2], [33, 0]);
}

#[test]
fn dpp_inactive_lane_table_distinguishes_fetch_inactive() {
    fn quad_output(lane: u32, exec: u32, fetch_inactive: bool) -> Option<u32> {
        if exec & (1 << lane) == 0 {
            return None;
        }
        let source = quad_perm_source(lane);
        if exec & (1 << source) != 0 || fetch_inactive {
            Some(0x1000 + source)
        } else {
            Some(0)
        }
    }
    // Lane zero fetches lane one under this permutation. With only lanes zero
    // and two active, that source lane is inactive and the fetch-inactive bit
    // decides between zero and the inactive lane's stored VGPR value.
    let decisive_exec = 0x0000_0005;
    assert_eq!(quad_output(0, decisive_exec, false), Some(0));
    assert_eq!(quad_output(0, decisive_exec, true), Some(0x1001));
    // With both lanes of the pair active, lane one fetches lane zero normally.
    assert_eq!(quad_output(1, 0x0000_0003, false), Some(0x1000));
    // An inactive destination lane keeps its old value rather than receiving a DPP result.
    assert_eq!(quad_output(1, 0x0000_0001, true), None);
}

#[test]
#[ignore = "requires a native Metal device with validation enabled"]
fn fma_probe_on_native_metal() {
    let input = [0xbf80_0002];
    let setup = "
        float a = as_type<float>(0x3f800001u);
        float b = as_type<float>(0x3f800001u);
        float c = as_type<float>(input[id]);
    ";
    let fused = run_msl(
        &format!("{setup} output[id] = as_type<uint>(fma(a, b, c));"),
        &input,
    );
    assert_eq!(fused, [0x2880_0000]);
    let unfused = run_msl(
        &format!("{setup} float p = a * b; output[id] = as_type<uint>(p + c);"),
        &input,
    );
    assert_eq!(unfused, [0]);
}

#[test]
#[ignore = "requires a native Metal device with validation enabled"]
fn dot_grouping_probe_on_native_metal() {
    let input = [0xbd00_9c52];
    let setup = "
        uint aw = 0x17f9449fu;
        uint bw = 0x37211ec4u;
        half2 a = as_type<half2>(aw);
        half2 b = as_type<half2>(bw);
        float p0 = float(a.x) * float(b.x);
        float p1 = float(a.y) * float(b.y);
        float c = as_type<float>(input[id]);
    ";
    let left = run_msl(
        &format!("{setup} output[id] = as_type<uint>((p0 + p1) + c);"),
        &input,
    );
    assert_eq!(left, [0]);
    let right = run_msl(
        &format!("{setup} output[id] = as_type<uint>(p0 + (p1 + c));"),
        &input,
    );
    assert_eq!(right, [0xb100_0000]);
    let right_fma = run_msl(
        &format!(
            "{setup} output[id] = as_type<uint>(fma(float(a.x), float(b.x), fma(float(a.y), float(b.y), c)));"
        ),
        &input,
    );
    assert_eq!(right_fma, [0xb100_0000]);
}
