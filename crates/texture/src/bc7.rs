// SPDX-License-Identifier: GPL-3.0-or-later
//! CPU block decoder for BC7 (BPTC RGBA, unsigned normalized).
//!
//! Source (public): Khronos Data Format Specification 1.3, section 20.1
//! "BC7": Table 109 (mode parameters), Table 111 (bit layout), the endpoint
//! P-bit and bit-replication text, Tables 114-118 (partitions and anchor
//! indices), the index-offset formula, Equation 2 with Table 119 (weights)
//! and Table 120 (rotation). Microsoft's "BC7 Format" pages describe the same
//! format. The partition and anchor tables below were extracted mechanically
//! from the Khronos HTML and checked for consistency (every anchor lies in its
//! subset).
//!
//! All eight modes are decoded. A block whose low byte is zero has no mode;
//! the specification says decoders return 0 for every channel of every texel,
//! and [`decode_bc7`] does so. [`bc7_mode`] tells such blocks apart.
//!
//! Output is the 8-bit value of each channel, row-major, texel 0 at the
//! top-left. The sRGB variant uses the same bytes with a different transfer
//! function, which is outside this decoder.

use super::TextureError;

/// Modes this decoder implements (Khronos/Microsoft numbering).
pub const BC7_SUPPORTED_MODES: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];

/// Table 109, one row per mode.
struct Mode {
    subsets: usize,
    partition_bits: u32,
    rotation_bits: u32,
    index_selection_bits: u32,
    color_bits: u32,
    alpha_bits: u32,
    endpoint_pbits: bool,
    shared_pbits: bool,
    index_bits: u32,
    index2_bits: u32,
}

#[rustfmt::skip]
const MODES: [Mode; 8] = [
    Mode { subsets: 3, partition_bits: 4, rotation_bits: 0, index_selection_bits: 0, color_bits: 4, alpha_bits: 0, endpoint_pbits: true,  shared_pbits: false, index_bits: 3, index2_bits: 0 },
    Mode { subsets: 2, partition_bits: 6, rotation_bits: 0, index_selection_bits: 0, color_bits: 6, alpha_bits: 0, endpoint_pbits: false, shared_pbits: true,  index_bits: 3, index2_bits: 0 },
    Mode { subsets: 3, partition_bits: 6, rotation_bits: 0, index_selection_bits: 0, color_bits: 5, alpha_bits: 0, endpoint_pbits: false, shared_pbits: false, index_bits: 2, index2_bits: 0 },
    Mode { subsets: 2, partition_bits: 6, rotation_bits: 0, index_selection_bits: 0, color_bits: 7, alpha_bits: 0, endpoint_pbits: true,  shared_pbits: false, index_bits: 2, index2_bits: 0 },
    Mode { subsets: 1, partition_bits: 0, rotation_bits: 2, index_selection_bits: 1, color_bits: 5, alpha_bits: 6, endpoint_pbits: false, shared_pbits: false, index_bits: 2, index2_bits: 3 },
    Mode { subsets: 1, partition_bits: 0, rotation_bits: 2, index_selection_bits: 0, color_bits: 7, alpha_bits: 8, endpoint_pbits: false, shared_pbits: false, index_bits: 2, index2_bits: 2 },
    Mode { subsets: 1, partition_bits: 0, rotation_bits: 0, index_selection_bits: 0, color_bits: 7, alpha_bits: 7, endpoint_pbits: true,  shared_pbits: false, index_bits: 4, index2_bits: 0 },
    Mode { subsets: 2, partition_bits: 6, rotation_bits: 0, index_selection_bits: 0, color_bits: 5, alpha_bits: 5, endpoint_pbits: true,  shared_pbits: false, index_bits: 2, index2_bits: 0 },
];

/// Table 119 weights for 2-, 3- and 4-bit indices.
const WEIGHTS2: [u16; 4] = [0, 21, 43, 64];
const WEIGHTS3: [u16; 8] = [0, 9, 18, 27, 37, 46, 55, 64];
const WEIGHTS4: [u16; 16] = [0, 4, 9, 13, 17, 21, 26, 30, 34, 38, 43, 47, 51, 55, 60, 64];

/// Table 114: subset of each texel (row-major) for the 64 two-subset partitions.
const PARTITION2: [[u8; 16]; 64] = [
    [0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1], // 0
    [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1], // 1
    [0, 1, 1, 1, 0, 1, 1, 1, 0, 1, 1, 1, 0, 1, 1, 1], // 2
    [0, 0, 0, 1, 0, 0, 1, 1, 0, 0, 1, 1, 0, 1, 1, 1], // 3
    [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 1, 1], // 4
    [0, 0, 1, 1, 0, 1, 1, 1, 0, 1, 1, 1, 1, 1, 1, 1], // 5
    [0, 0, 0, 1, 0, 0, 1, 1, 0, 1, 1, 1, 1, 1, 1, 1], // 6
    [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 1, 0, 1, 1, 1], // 7
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 1], // 8
    [0, 0, 1, 1, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1], // 9
    [0, 0, 0, 0, 0, 0, 0, 1, 0, 1, 1, 1, 1, 1, 1, 1], // 10
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1, 1, 1], // 11
    [0, 0, 0, 1, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1], // 12
    [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1], // 13
    [0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1], // 14
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1], // 15
    [0, 0, 0, 0, 1, 0, 0, 0, 1, 1, 1, 0, 1, 1, 1, 1], // 16
    [0, 1, 1, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0], // 17
    [0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 1, 1, 0], // 18
    [0, 1, 1, 1, 0, 0, 1, 1, 0, 0, 0, 1, 0, 0, 0, 0], // 19
    [0, 0, 1, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0], // 20
    [0, 0, 0, 0, 1, 0, 0, 0, 1, 1, 0, 0, 1, 1, 1, 0], // 21
    [0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 1, 0, 0], // 22
    [0, 1, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 0, 1], // 23
    [0, 0, 1, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0], // 24
    [0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 1, 0, 0], // 25
    [0, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1, 0], // 26
    [0, 0, 1, 1, 0, 1, 1, 0, 0, 1, 1, 0, 1, 1, 0, 0], // 27
    [0, 0, 0, 1, 0, 1, 1, 1, 1, 1, 1, 0, 1, 0, 0, 0], // 28
    [0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0], // 29
    [0, 1, 1, 1, 0, 0, 0, 1, 1, 0, 0, 0, 1, 1, 1, 0], // 30
    [0, 0, 1, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1, 1, 0, 0], // 31
    [0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1], // 32
    [0, 0, 0, 0, 1, 1, 1, 1, 0, 0, 0, 0, 1, 1, 1, 1], // 33
    [0, 1, 0, 1, 1, 0, 1, 0, 0, 1, 0, 1, 1, 0, 1, 0], // 34
    [0, 0, 1, 1, 0, 0, 1, 1, 1, 1, 0, 0, 1, 1, 0, 0], // 35
    [0, 0, 1, 1, 1, 1, 0, 0, 0, 0, 1, 1, 1, 1, 0, 0], // 36
    [0, 1, 0, 1, 0, 1, 0, 1, 1, 0, 1, 0, 1, 0, 1, 0], // 37
    [0, 1, 1, 0, 1, 0, 0, 1, 0, 1, 1, 0, 1, 0, 0, 1], // 38
    [0, 1, 0, 1, 1, 0, 1, 0, 1, 0, 1, 0, 0, 1, 0, 1], // 39
    [0, 1, 1, 1, 0, 0, 1, 1, 1, 1, 0, 0, 1, 1, 1, 0], // 40
    [0, 0, 0, 1, 0, 0, 1, 1, 1, 1, 0, 0, 1, 0, 0, 0], // 41
    [0, 0, 1, 1, 0, 0, 1, 0, 0, 1, 0, 0, 1, 1, 0, 0], // 42
    [0, 0, 1, 1, 1, 0, 1, 1, 1, 1, 0, 1, 1, 1, 0, 0], // 43
    [0, 1, 1, 0, 1, 0, 0, 1, 1, 0, 0, 1, 0, 1, 1, 0], // 44
    [0, 0, 1, 1, 1, 1, 0, 0, 1, 1, 0, 0, 0, 0, 1, 1], // 45
    [0, 1, 1, 0, 0, 1, 1, 0, 1, 0, 0, 1, 1, 0, 0, 1], // 46
    [0, 0, 0, 0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 0, 0, 0], // 47
    [0, 1, 0, 0, 1, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0], // 48
    [0, 0, 1, 0, 0, 1, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0], // 49
    [0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 1, 1, 0, 0, 1, 0], // 50
    [0, 0, 0, 0, 0, 1, 0, 0, 1, 1, 1, 0, 0, 1, 0, 0], // 51
    [0, 1, 1, 0, 1, 1, 0, 0, 1, 0, 0, 1, 0, 0, 1, 1], // 52
    [0, 0, 1, 1, 0, 1, 1, 0, 1, 1, 0, 0, 1, 0, 0, 1], // 53
    [0, 1, 1, 0, 0, 0, 1, 1, 1, 0, 0, 1, 1, 1, 0, 0], // 54
    [0, 0, 1, 1, 1, 0, 0, 1, 1, 1, 0, 0, 0, 1, 1, 0], // 55
    [0, 1, 1, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1, 0, 0, 1], // 56
    [0, 1, 1, 0, 0, 0, 1, 1, 0, 0, 1, 1, 1, 0, 0, 1], // 57
    [0, 1, 1, 1, 1, 1, 1, 0, 1, 0, 0, 0, 0, 0, 0, 1], // 58
    [0, 0, 0, 1, 1, 0, 0, 0, 1, 1, 1, 0, 0, 1, 1, 1], // 59
    [0, 0, 0, 0, 1, 1, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1], // 60
    [0, 0, 1, 1, 0, 0, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0], // 61
    [0, 0, 1, 0, 0, 0, 1, 0, 1, 1, 1, 0, 1, 1, 1, 0], // 62
    [0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 1, 1, 0, 1, 1, 1], // 63
];

/// Table 115: subset of each texel (row-major) for the 64 three-subset partitions.
const PARTITION3: [[u8; 16]; 64] = [
    [0, 0, 1, 1, 0, 0, 1, 1, 0, 2, 2, 1, 2, 2, 2, 2], // 0
    [0, 0, 0, 1, 0, 0, 1, 1, 2, 2, 1, 1, 2, 2, 2, 1], // 1
    [0, 0, 0, 0, 2, 0, 0, 1, 2, 2, 1, 1, 2, 2, 1, 1], // 2
    [0, 2, 2, 2, 0, 0, 2, 2, 0, 0, 1, 1, 0, 1, 1, 1], // 3
    [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 2, 2, 1, 1, 2, 2], // 4
    [0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 2, 2, 0, 0, 2, 2], // 5
    [0, 0, 2, 2, 0, 0, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1], // 6
    [0, 0, 1, 1, 0, 0, 1, 1, 2, 2, 1, 1, 2, 2, 1, 1], // 7
    [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2], // 8
    [0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2], // 9
    [0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2], // 10
    [0, 0, 1, 2, 0, 0, 1, 2, 0, 0, 1, 2, 0, 0, 1, 2], // 11
    [0, 1, 1, 2, 0, 1, 1, 2, 0, 1, 1, 2, 0, 1, 1, 2], // 12
    [0, 1, 2, 2, 0, 1, 2, 2, 0, 1, 2, 2, 0, 1, 2, 2], // 13
    [0, 0, 1, 1, 0, 1, 1, 2, 1, 1, 2, 2, 1, 2, 2, 2], // 14
    [0, 0, 1, 1, 2, 0, 0, 1, 2, 2, 0, 0, 2, 2, 2, 0], // 15
    [0, 0, 0, 1, 0, 0, 1, 1, 0, 1, 1, 2, 1, 1, 2, 2], // 16
    [0, 1, 1, 1, 0, 0, 1, 1, 2, 0, 0, 1, 2, 2, 0, 0], // 17
    [0, 0, 0, 0, 1, 1, 2, 2, 1, 1, 2, 2, 1, 1, 2, 2], // 18
    [0, 0, 2, 2, 0, 0, 2, 2, 0, 0, 2, 2, 1, 1, 1, 1], // 19
    [0, 1, 1, 1, 0, 1, 1, 1, 0, 2, 2, 2, 0, 2, 2, 2], // 20
    [0, 0, 0, 1, 0, 0, 0, 1, 2, 2, 2, 1, 2, 2, 2, 1], // 21
    [0, 0, 0, 0, 0, 0, 1, 1, 0, 1, 2, 2, 0, 1, 2, 2], // 22
    [0, 0, 0, 0, 1, 1, 0, 0, 2, 2, 1, 0, 2, 2, 1, 0], // 23
    [0, 1, 2, 2, 0, 1, 2, 2, 0, 0, 1, 1, 0, 0, 0, 0], // 24
    [0, 0, 1, 2, 0, 0, 1, 2, 1, 1, 2, 2, 2, 2, 2, 2], // 25
    [0, 1, 1, 0, 1, 2, 2, 1, 1, 2, 2, 1, 0, 1, 1, 0], // 26
    [0, 0, 0, 0, 0, 1, 1, 0, 1, 2, 2, 1, 1, 2, 2, 1], // 27
    [0, 0, 2, 2, 1, 1, 0, 2, 1, 1, 0, 2, 0, 0, 2, 2], // 28
    [0, 1, 1, 0, 0, 1, 1, 0, 2, 0, 0, 2, 2, 2, 2, 2], // 29
    [0, 0, 1, 1, 0, 1, 2, 2, 0, 1, 2, 2, 0, 0, 1, 1], // 30
    [0, 0, 0, 0, 2, 0, 0, 0, 2, 2, 1, 1, 2, 2, 2, 1], // 31
    [0, 0, 0, 0, 0, 0, 0, 2, 1, 1, 2, 2, 1, 2, 2, 2], // 32
    [0, 2, 2, 2, 0, 0, 2, 2, 0, 0, 1, 2, 0, 0, 1, 1], // 33
    [0, 0, 1, 1, 0, 0, 1, 2, 0, 0, 2, 2, 0, 2, 2, 2], // 34
    [0, 1, 2, 0, 0, 1, 2, 0, 0, 1, 2, 0, 0, 1, 2, 0], // 35
    [0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 0, 0, 0, 0], // 36
    [0, 1, 2, 0, 1, 2, 0, 1, 2, 0, 1, 2, 0, 1, 2, 0], // 37
    [0, 1, 2, 0, 2, 0, 1, 2, 1, 2, 0, 1, 0, 1, 2, 0], // 38
    [0, 0, 1, 1, 2, 2, 0, 0, 1, 1, 2, 2, 0, 0, 1, 1], // 39
    [0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 0, 0, 0, 0, 1, 1], // 40
    [0, 1, 0, 1, 0, 1, 0, 1, 2, 2, 2, 2, 2, 2, 2, 2], // 41
    [0, 0, 0, 0, 0, 0, 0, 0, 2, 1, 2, 1, 2, 1, 2, 1], // 42
    [0, 0, 2, 2, 1, 1, 2, 2, 0, 0, 2, 2, 1, 1, 2, 2], // 43
    [0, 0, 2, 2, 0, 0, 1, 1, 0, 0, 2, 2, 0, 0, 1, 1], // 44
    [0, 2, 2, 0, 1, 2, 2, 1, 0, 2, 2, 0, 1, 2, 2, 1], // 45
    [0, 1, 0, 1, 2, 2, 2, 2, 2, 2, 2, 2, 0, 1, 0, 1], // 46
    [0, 0, 0, 0, 2, 1, 2, 1, 2, 1, 2, 1, 2, 1, 2, 1], // 47
    [0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 2, 2, 2, 2], // 48
    [0, 2, 2, 2, 0, 1, 1, 1, 0, 2, 2, 2, 0, 1, 1, 1], // 49
    [0, 0, 0, 2, 1, 1, 1, 2, 0, 0, 0, 2, 1, 1, 1, 2], // 50
    [0, 0, 0, 0, 2, 1, 1, 2, 2, 1, 1, 2, 2, 1, 1, 2], // 51
    [0, 2, 2, 2, 0, 1, 1, 1, 0, 1, 1, 1, 0, 2, 2, 2], // 52
    [0, 0, 0, 2, 1, 1, 1, 2, 1, 1, 1, 2, 0, 0, 0, 2], // 53
    [0, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1, 0, 2, 2, 2, 2], // 54
    [0, 0, 0, 0, 0, 0, 0, 0, 2, 1, 1, 2, 2, 1, 1, 2], // 55
    [0, 1, 1, 0, 0, 1, 1, 0, 2, 2, 2, 2, 2, 2, 2, 2], // 56
    [0, 0, 2, 2, 0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 2, 2], // 57
    [0, 0, 2, 2, 1, 1, 2, 2, 1, 1, 2, 2, 0, 0, 2, 2], // 58
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 1, 1, 2], // 59
    [0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 1], // 60
    [0, 2, 2, 2, 1, 2, 2, 2, 0, 2, 2, 2, 1, 2, 2, 2], // 61
    [0, 1, 0, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2], // 62
    [0, 1, 1, 1, 2, 0, 1, 1, 2, 2, 0, 1, 2, 2, 2, 0], // 63
];

/// Table 118: anchor index of subset 1, two-subset partitions.
const ANCHOR2: [u8; 64] = [
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 2, 8, 2, 2, 8, 8, 15, 2, 8,
    2, 2, 8, 8, 2, 2, 15, 15, 6, 8, 2, 8, 15, 15, 2, 8, 2, 2, 2, 15, 15, 6, 6, 2, 6, 8, 15, 15, 2,
    2, 15, 15, 15, 15, 15, 2, 2, 15,
];

/// Table 116: anchor index of subset 1, three-subset partitions.
const ANCHOR3_2: [u8; 64] = [
    3, 3, 15, 15, 8, 3, 15, 15, 8, 8, 6, 6, 6, 5, 3, 3, 3, 3, 8, 15, 3, 3, 6, 10, 5, 8, 8, 6, 8, 5,
    15, 15, 8, 15, 3, 5, 6, 10, 8, 15, 15, 3, 15, 5, 15, 15, 15, 15, 3, 15, 5, 5, 5, 8, 5, 10, 5,
    10, 8, 13, 15, 12, 3, 3,
];

/// Table 117: anchor index of subset 2, three-subset partitions.
const ANCHOR3_3: [u8; 64] = [
    15, 8, 8, 3, 15, 15, 3, 8, 15, 15, 15, 15, 15, 15, 15, 8, 15, 8, 15, 3, 15, 8, 15, 8, 3, 15, 6,
    10, 15, 15, 10, 8, 15, 3, 15, 10, 10, 8, 9, 10, 6, 15, 8, 15, 3, 6, 6, 8, 15, 3, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 3, 15, 15, 8,
];

/// Reads the block's bits in increasing order, starting at bit 0 of byte 0.
struct Bits {
    value: u128,
    pos: u32,
}

impl Bits {
    fn read(&mut self, n: u32) -> u32 {
        let v = if n == 0 {
            0
        } else {
            ((self.value >> self.pos) & ((1u128 << n) - 1)) as u32
        };
        self.pos += n;
        v
    }
}

/// Returns the block's mode (the position of the lowest set bit of byte 0),
/// or `None` when byte 0 is zero, which the specification reserves.
pub fn bc7_mode(block: &[u8; 16]) -> Option<u8> {
    (block[0] != 0).then(|| block[0].trailing_zeros() as u8)
}

/// Weight table of an index width, padded to sixteen entries so an index
/// never needs a bounds check against the table length. Only entries below
/// the width's index count are ever read.
const fn weights(bits: u32) -> [u8; 16] {
    let source: &[u16] = match bits {
        2 => &WEIGHTS2,
        3 => &WEIGHTS3,
        _ => &WEIGHTS4,
    };
    let mut out = [0u8; 16];
    let mut i = 0;
    while i < source.len() {
        out[i] = source[i] as u8;
        i += 1;
    }
    out
}

/// Equation 2.
fn interpolate_channel(e0: u8, e1: u8, weight: u16) -> u8 {
    (((64 - weight) * u16::from(e0) + weight * u16::from(e1) + 32) >> 6) as u8
}

/// Field-parsed block: endpoint colours, per-texel subset and indices, and the
/// weight tables the indices select from. Splitting parsing from the per-texel
/// interpolation lets the interpolation be vectorized and differentially
/// tested against its scalar reference.
struct Parsed {
    colors: [[u8; 4]; 6],
    partition: &'static [u8; 16],
    color_index: [u8; 16],
    alpha_index: [u8; 16],
    color_weights: [u8; 16],
    alpha_weights: [u8; 16],
    rotation: u8,
}

/// Reads the index field of one index set, one bit-width less at the anchor
/// texels. `anchors` marks those texels once for both index sets.
fn read_indices(bits: &mut Bits, width: u32, anchors: &[u8; 16]) -> [u8; 16] {
    let mut out = [0u8; 16];
    if width == 0 {
        return out;
    }
    for (texel, index) in out.iter_mut().enumerate() {
        *index = bits.read(width - u32::from(anchors[texel])) as u8;
    }
    out
}

/// Parses one block with the mode known at compile time, so every field
/// width and bit offset in the endpoint section folds to a constant.
fn parse<const MODE: usize>(block: &[u8; 16]) -> Parsed {
    let mode = &MODES[MODE];
    let mut bits = Bits {
        value: u128::from_le_bytes(*block),
        pos: MODE as u32 + 1,
    };
    let partition = bits.read(mode.partition_bits) as usize;
    let rotation = bits.read(mode.rotation_bits) as u8;
    let index_selection = bits.read(mode.index_selection_bits);

    // Endpoint fields: channel-major, then subset, then endpoint.
    let endpoints = 2 * mode.subsets;
    let mut raw = [[0u32; 4]; 6];
    for channel in 0..3 {
        for e in raw.iter_mut().take(endpoints) {
            e[channel] = bits.read(mode.color_bits);
        }
    }
    for e in raw.iter_mut().take(endpoints) {
        e[3] = bits.read(mode.alpha_bits);
    }
    let mut pbits = [None; 6];
    if mode.endpoint_pbits {
        for p in pbits.iter_mut().take(endpoints) {
            *p = Some(bits.read(1));
        }
    }
    if mode.shared_pbits {
        for subset in 0..mode.subsets {
            let p = bits.read(1);
            pbits[2 * subset] = Some(p);
            pbits[2 * subset + 1] = Some(p);
        }
    }
    // The P-bit is appended once per endpoint, so its presence and value are
    // resolved before the four channel expansions instead of inside each.
    let mut colors = [[0u8; 4]; 6];
    for (e, color) in colors.iter_mut().enumerate().take(endpoints) {
        let (pbit, extra) = match pbits[e] {
            Some(p) => (p, 1u32),
            None => (0, 0),
        };
        let width = mode.color_bits + extra;
        for channel in 0..3 {
            let v = (raw[e][channel] << extra) | pbit;
            let high = v << (8 - width);
            color[channel] = (high | (high >> width)) as u8;
        }
        color[3] = if mode.alpha_bits == 0 {
            255
        } else {
            let width = mode.alpha_bits + extra;
            let v = (raw[e][3] << extra) | pbit;
            let high = v << (8 - width);
            (high | (high >> width)) as u8
        };
    }

    // Partition row and anchor texels are selected once per block, not
    // re-matched against the subset count for every texel and index read.
    // A sentinel anchor of `usize::MAX` never matches a texel index, which
    // keeps the single-subset modes on the same code path as the partitioned
    // ones.
    let partition_row: &[u8; 16] = match mode.subsets {
        2 => &PARTITION2[partition],
        3 => &PARTITION3[partition],
        _ => &[0; 16],
    };
    let (anchor1, anchor2) = match mode.subsets {
        2 => (usize::from(ANCHOR2[partition]), usize::MAX),
        3 => (
            usize::from(ANCHOR3_2[partition]),
            usize::from(ANCHOR3_3[partition]),
        ),
        _ => (usize::MAX, usize::MAX),
    };
    let mut anchors = [0u8; 16];
    anchors[0] = 1;
    if anchor1 < 16 {
        anchors[anchor1] = 1;
    }
    if anchor2 < 16 {
        anchors[anchor2] = 1;
    }
    let primary = read_indices(&mut bits, mode.index_bits, &anchors);
    let secondary = read_indices(&mut bits, mode.index2_bits, &anchors);

    // Index selection: colour from the secondary indices when the bit is one;
    // alpha from the secondary indices when they exist and the bit is zero.
    let (color_index, color_bits, alpha_index, alpha_bits) = if mode.index2_bits == 0 {
        (primary, mode.index_bits, primary, mode.index_bits)
    } else if index_selection == 1 {
        (secondary, mode.index2_bits, primary, mode.index_bits)
    } else {
        (primary, mode.index_bits, secondary, mode.index2_bits)
    };

    Parsed {
        colors,
        partition: partition_row,
        color_index,
        alpha_index,
        color_weights: weights(color_bits),
        alpha_weights: weights(alpha_bits),
        rotation,
    }
}

/// Scalar reference of the per-texel interpolation and rotation.
#[cfg_attr(all(target_arch = "aarch64", not(test)), allow(dead_code))]
fn interpolate_scalar(parsed: &Parsed) -> [[u8; 4]; 16] {
    let mut out = [[0u8; 4]; 16];
    for (texel, px) in out.iter_mut().enumerate() {
        let subset = usize::from(parsed.partition[texel]);
        let (e0, e1) = (parsed.colors[2 * subset], parsed.colors[2 * subset + 1]);
        let wc = u16::from(parsed.color_weights[usize::from(parsed.color_index[texel])]);
        let wa = u16::from(parsed.alpha_weights[usize::from(parsed.alpha_index[texel])]);
        for channel in 0..3 {
            px[channel] = interpolate_channel(e0[channel], e1[channel], wc);
        }
        px[3] = interpolate_channel(e0[3], e1[3], wa);
        // Table 120.
        if parsed.rotation > 0 {
            px.swap(3, usize::from(parsed.rotation) - 1);
        }
    }
    out
}

/// Dispatches to the mode-specialized parser.
fn parse_mode(block: &[u8; 16], mode_number: u8) -> Parsed {
    match mode_number {
        0 => parse::<0>(block),
        1 => parse::<1>(block),
        2 => parse::<2>(block),
        3 => parse::<3>(block),
        4 => parse::<4>(block),
        5 => parse::<5>(block),
        6 => parse::<6>(block),
        _ => parse::<7>(block),
    }
}

/// Decodes one BC7 block to sixteen RGBA8 texels, row-major.
pub fn decode_bc7(block: [u8; 16]) -> [[u8; 4]; 16] {
    let Some(mode_number) = bc7_mode(&block) else {
        return [[0; 4]; 16];
    };
    interpolate(&parse_mode(&block, mode_number))
}

/// Scalar reference decode, kept for differential tests against the NEON path.
#[cfg_attr(not(test), allow(dead_code))]
fn decode_bc7_scalar(block: [u8; 16]) -> [[u8; 4]; 16] {
    let Some(mode_number) = bc7_mode(&block) else {
        return [[0; 4]; 16];
    };
    interpolate_scalar(&parse_mode(&block, mode_number))
}

/// NEON interpolation of all sixteen texels at once. NEON is mandatory on
/// AArch64, so no runtime feature check is needed. Each channel is computed
/// as a plane of sixteen bytes and the four planes are interleaved at the end.
#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code)]
mod neon {
    use super::Parsed;
    use std::arch::aarch64::{
        uint8x16_t, vaddq_u16, vcombine_u8, vdupq_n_u8, vdupq_n_u16, vget_high_u8, vget_low_u8,
        vld1q_u8, vmull_u8, vqtbl1q_u8, vreinterpretq_u8_u16, vreinterpretq_u16_u8, vshrn_n_u16,
        vst1q_u8, vsubq_u8, vzip1q_u8, vzip1q_u16, vzip2q_u8, vzip2q_u16,
    };

    /// Equation 2 for sixteen texels: `((64 - w) * e0 + w * e1 + 32) >> 6`.
    /// Every product and sum stays below 2^16 (64 * 255 + 32 = 16352).
    fn interpolate_texels(e0: uint8x16_t, e1: uint8x16_t, w: uint8x16_t) -> uint8x16_t {
        // SAFETY: NEON is baseline on AArch64; all values are vectors.
        unsafe {
            let inv = vsubq_u8(vdupq_n_u8(64), w);
            let rounding = vdupq_n_u16(32);
            let lo = vaddq_u16(
                vaddq_u16(
                    vmull_u8(vget_low_u8(inv), vget_low_u8(e0)),
                    vmull_u8(vget_low_u8(w), vget_low_u8(e1)),
                ),
                rounding,
            );
            let hi = vaddq_u16(
                vaddq_u16(
                    vmull_u8(vget_high_u8(inv), vget_high_u8(e0)),
                    vmull_u8(vget_high_u8(w), vget_high_u8(e1)),
                ),
                rounding,
            );
            vcombine_u8(vshrn_n_u16::<6>(lo), vshrn_n_u16::<6>(hi))
        }
    }

    /// Per-texel endpoint byte for one channel, gathered from the block's
    /// endpoint table by the texel's subset.
    fn gather_endpoints(
        colors: &[[u8; 4]; 6],
        partition: uint8x16_t,
        channel: usize,
        second: bool,
    ) -> uint8x16_t {
        let mut table = [0u8; 16];
        for subset in 0..3 {
            table[subset] = colors[2 * subset + usize::from(second)][channel];
        }
        // SAFETY: the tables are 16-byte arrays and NEON is baseline.
        unsafe { vqtbl1q_u8(vld1q_u8(table.as_ptr()), partition) }
    }

    pub(super) fn interpolate(parsed: &Parsed) -> [[u8; 4]; 16] {
        // SAFETY: NEON is baseline on AArch64. Every load reads exactly one
        // 16-byte array (partition, weight and index tables) or a vector of
        // `Parsed` channel tables, and every store writes within `out`.
        unsafe {
            let partition = vld1q_u8(parsed.partition.as_ptr());
            let color_w = vqtbl1q_u8(
                vld1q_u8(parsed.color_weights.as_ptr()),
                vld1q_u8(parsed.color_index.as_ptr()),
            );
            let alpha_w = vqtbl1q_u8(
                vld1q_u8(parsed.alpha_weights.as_ptr()),
                vld1q_u8(parsed.alpha_index.as_ptr()),
            );
            let mut channels = [vdupq_n_u8(0); 4];
            for (channel, plane) in channels.iter_mut().enumerate() {
                let e0 = gather_endpoints(&parsed.colors, partition, channel, false);
                let e1 = gather_endpoints(&parsed.colors, partition, channel, true);
                let w = if channel == 3 { alpha_w } else { color_w };
                *plane = interpolate_texels(e0, e1, w);
            }
            // Table 120: rotation swaps alpha with R, G or B.
            if parsed.rotation > 0 {
                channels.swap(3, usize::from(parsed.rotation) - 1);
            }
            // Interleave the four channel planes into row-major RGBA texels:
            // zip 8-bit pairs, then zip the 16-bit pairs into four texel quads.
            let rg_lo = vzip1q_u8(channels[0], channels[1]);
            let rg_hi = vzip2q_u8(channels[0], channels[1]);
            let ba_lo = vzip1q_u8(channels[2], channels[3]);
            let ba_hi = vzip2q_u8(channels[2], channels[3]);
            let quads = [
                vzip1q_u16(vreinterpretq_u16_u8(rg_lo), vreinterpretq_u16_u8(ba_lo)),
                vzip2q_u16(vreinterpretq_u16_u8(rg_lo), vreinterpretq_u16_u8(ba_lo)),
                vzip1q_u16(vreinterpretq_u16_u8(rg_hi), vreinterpretq_u16_u8(ba_hi)),
                vzip2q_u16(vreinterpretq_u16_u8(rg_hi), vreinterpretq_u16_u8(ba_hi)),
            ];
            let mut out = [[0u8; 4]; 16];
            let dst = out.as_mut_ptr().cast::<u8>();
            for (i, quad) in quads.iter().enumerate() {
                vst1q_u8(dst.add(i * 16), vreinterpretq_u8_u16(*quad));
            }
            out
        }
    }
}

#[cfg(target_arch = "aarch64")]
fn interpolate(parsed: &Parsed) -> [[u8; 4]; 16] {
    neon::interpolate(parsed)
}

#[cfg(not(target_arch = "aarch64"))]
fn interpolate(parsed: &Parsed) -> [[u8; 4]; 16] {
    interpolate_scalar(parsed)
}

/// Expands one tightly packed BC7 level (DXGI_FORMAT_BC7_UNORM, 98) to
/// row-major RGBA8 texels. Partial edge blocks are clipped to
/// `width` × `height`; the byte count must match the packed block grid.
pub fn decode_bc7_rgba8(
    bytes: &[u8],
    width: usize,
    height: usize,
) -> Result<Vec<u8>, TextureError> {
    super::expand_blocks_to_rgba8(bytes, width, height, decode_bc7)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hint::black_box;
    use std::time::Instant;

    /// Deterministic xorshift64 stream, so randomized checks repeat exactly.
    struct XorShift(u64);

    impl XorShift {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
    }

    fn random_blocks(count: usize) -> Vec<[u8; 16]> {
        let mut rng = XorShift(0x9e37_79b9_7f4a_7c15);
        (0..count)
            .map(|_| {
                let mut block = [0u8; 16];
                for chunk in block.chunks_mut(8) {
                    chunk.copy_from_slice(&rng.next().to_le_bytes()[..chunk.len()]);
                }
                // Byte zero selects the mode; zero is the reserved no-mode
                // encoding, so keep the random stream inside the valid range.
                if block[0] == 0 {
                    block[0] = 0x5a;
                }
                block
            })
            .collect()
    }

    fn best_ns(mut f: impl FnMut()) -> f64 {
        for _ in 0..3 {
            f();
        }
        let mut best = f64::INFINITY;
        for _ in 0..5 {
            let start = Instant::now();
            let mut calls = 0u64;
            while start.elapsed().as_secs_f64() < 0.1 {
                f();
                calls += 1;
            }
            best = best.min(start.elapsed().as_secs_f64() / calls as f64);
        }
        best * 1e9
    }

    #[test]
    #[ignore = "microbenchmark; run with --release --ignored --nocapture"]
    fn bc7_stage_timing() {
        let blocks = random_blocks(4096);
        let parsed: Vec<Parsed> = blocks
            .iter()
            .map(|block| parse_mode(block, bc7_mode(block).unwrap()))
            .collect();
        let n = blocks.len() as f64;
        let parse_ns = best_ns(|| {
            for block in &blocks {
                black_box(parse_mode(block, bc7_mode(block).unwrap()));
            }
        }) / n;
        let interp_ns = best_ns(|| {
            for p in &parsed {
                black_box(interpolate_scalar(black_box(p)));
            }
        }) / n;
        let scalar_ns = best_ns(|| {
            for block in &blocks {
                black_box(decode_bc7_scalar(black_box(*block)));
            }
        }) / n;
        let full_ns = best_ns(|| {
            for block in &blocks {
                black_box(decode_bc7(black_box(*block)));
            }
        }) / n;
        println!(
            "BC7 stage: parse {parse_ns:.2} ns  interpolate {interp_ns:.2} ns  \
             scalar {scalar_ns:.2} ns  vectorized {full_ns:.2} ns per block  \
             speedup {:.2}x",
            scalar_ns / full_ns
        );
    }

    /// The NEON path is a decoder fast path, not an approximation: it must
    /// reproduce the scalar reference bit for bit, for every mode (including
    /// every partition, anchor, rotation and index-selection combination that
    /// random payloads reach) and for plain random blocks.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn neon_decode_matches_scalar_reference() {
        let mut blocks = random_blocks(8192);
        // Half the blocks are forced into a specific mode, cycling all eight:
        // clear the bits below the mode bit, then set it, so the low byte
        // selects exactly that mode whatever the rest of the payload holds.
        for (i, block) in blocks.iter_mut().take(4096).enumerate() {
            let mode = (i % 8) as u32;
            block[0] &= !((1u8 << mode) - 1);
            block[0] |= 1 << mode;
        }
        for (i, block) in blocks.iter().enumerate() {
            assert_eq!(
                decode_bc7(*block),
                decode_bc7_scalar(*block),
                "block {i} {block:02x?}"
            );
        }
    }
}
