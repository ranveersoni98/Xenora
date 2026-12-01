// SPDX-License-Identifier: GPL-3.0-or-later

// Five words per descriptor, followed by the packed compressed bytes.
// One invocation processes one independent chunk. Status words precede the
// page-backed output. The host never exposes output unless all statuses are 1.
kernel void decode_archive_chunks(device const uint* input [[buffer(0)]],
                                  device uint* output [[buffer(1)]],
                                  uint chunk [[thread_position_in_grid]]) {
    uint descriptor = chunk * 5u;
    uint codec = input[descriptor];
    uint input_base = input[descriptor + 1u];
    uint encoded_len = input[descriptor + 2u];
    uint output_base = input[descriptor + 3u];
    uint decoded_len = input[descriptor + 4u];

    bool valid = false;
    if (codec == 0u && encoded_len == decoded_len) {
        for (uint offset = 0u; offset < decoded_len; ++offset) {
            archive_write_byte(output, output_base, offset,
                               archive_input_byte(input, input_base + offset));
        }
        valid = true;
    } else if (codec == 1u || codec == 2u) {
        valid = decode_deflate_gpu(input, input_base, encoded_len, output,
                                   output_base, decoded_len, codec == 1u);
    } else if (codec == 3u) {
        valid = decode_lz4_gpu(input, input_base, encoded_len, output,
                               output_base, decoded_len);
    }
    output[chunk] = valid ? 1u : 2u;
}
