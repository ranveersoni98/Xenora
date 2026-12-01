// SPDX-License-Identifier: GPL-3.0-or-later
#include <metal_stdlib>
using namespace metal;

// Host-generated descriptors own disjoint output word ranges. The codec
// checks relative indices against its descriptor before accessing them.
inline uint archive_input_byte(device const uint* input, uint byte_offset) {
    return (input[byte_offset >> 2] >> ((byte_offset & 3u) * 8u)) & 255u;
}

inline uint archive_output_byte(device const uint* output, uint word_base, uint offset) {
    return (output[word_base + (offset >> 2)] >> ((offset & 3u) * 8u)) & 255u;
}

inline void archive_write_byte(device uint* output, uint word_base, uint offset, uint value) {
    uint word = word_base + (offset >> 2);
    uint shift = (offset & 3u) * 8u;
    uint mask = 255u << shift;
    output[word] = (output[word] & ~mask) | ((value & 255u) << shift);
}
