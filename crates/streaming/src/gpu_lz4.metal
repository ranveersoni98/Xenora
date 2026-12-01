// SPDX-License-Identifier: GPL-3.0-or-later

// Decode an independent raw LZ4 block using the public block format:
// https://github.com/lz4/lz4/blob/dev/doc/lz4_Block_format.md
// The archive dispatcher validates buffer placement and size before calling.

inline bool lz4_gpu_read_length(device const uint* input,
                                uint input_base,
                                uint encoded_len,
                                thread uint& consumed,
                                uint initial,
                                uint available,
                                thread uint& length) {
    length = initial;
    if (length > available) {
        return false;
    }
    if (initial != 15u) {
        return true;
    }

    // Every extension consumes an input byte. The relative output budget
    // is checked before adding, including a terminating extension of zero.
    while (consumed < encoded_len) {
        uint extra = archive_input_byte(input, input_base + consumed);
        ++consumed;
        if (extra > available - length) {
            return false;
        }
        length += extra;
        if (extra != 255u) {
            return true;
        }
    }
    return false;
}

inline bool decode_lz4_gpu(device const uint* input,
                           uint input_base,
                           uint encoded_len,
                           device uint* output,
                           uint output_base,
                           uint decoded_len) {
    uint consumed = 0u;
    uint produced = 0u;
    bool matched = false;
    uint last_match_start = 0u;

    while (consumed < encoded_len) {
        uint token = archive_input_byte(input, input_base + consumed);
        ++consumed;

        uint literals = 0u;
        if (!lz4_gpu_read_length(input, input_base, encoded_len, consumed,
                                 token >> 4u, decoded_len - produced, literals) ||
            literals > encoded_len - consumed) {
            return false;
        }

        for (uint i = 0u; i < literals; ++i) {
            uint byte_value = archive_input_byte(input, input_base + consumed + i);
            archive_write_byte(output, output_base, produced + i, byte_value);
        }
        consumed += literals;
        produced += literals;

        // A block finishes on a literal-only sequence. A block containing
        // matches must end with at least five literal bytes, and its last
        // match must begin at least twelve bytes before the block end.
        if (consumed == encoded_len) {
            return produced == decoded_len &&
                   (!matched || (literals >= 5u && decoded_len - last_match_start >= 12u));
        }

        if (encoded_len - consumed < 2u || decoded_len - produced < 4u) {
            return false;
        }
        uint low = archive_input_byte(input, input_base + consumed);
        uint high = archive_input_byte(input, input_base + consumed + 1u);
        consumed += 2u;
        uint distance = low | (high << 8u);
        if (distance == 0u || distance > produced) {
            return false;
        }

        uint match_extra = 0u;
        if (!lz4_gpu_read_length(input, input_base, encoded_len, consumed,
                                 token & 15u, decoded_len - produced - 4u,
                                 match_extra)) {
            return false;
        }
        uint match_length = match_extra + 4u;
        last_match_start = produced;
        matched = true;

        // Read the evolving destination one byte at a time. Unlike an
        // ordinary copy, an LZ4 match can refer to bytes produced earlier
        // in that same match.
        for (uint i = 0u; i < match_length; ++i) {
            uint byte_value = archive_output_byte(output, output_base,
                                                  produced - distance + i);
            archive_write_byte(output, output_base, produced + i, byte_value);
        }
        produced += match_length;
    }

    // Finishing immediately after a match omits the required last sequence.
    return false;
}
