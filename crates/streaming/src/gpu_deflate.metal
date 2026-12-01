// SPDX-License-Identifier: GPL-3.0-or-later
//
// Original bounded RFC 1951 decoder for one independent chunk, optionally
// wrapped with the RFC 1950 header and Adler-32 trailer. The caller gives
// each invocation its own word-aligned output region.

struct DeflateBits {
    uint base;
    uint bytes;
    uint position;
};

struct DeflateTree {
    ushort counts[16];
    ushort symbols[288];
    uint used;
};

constant uint deflate_length_base[29] = {
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31,
    35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258
};

constant uint deflate_length_extra[29] = {
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2,
    3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0
};

constant uint deflate_distance_base[30] = {
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129,
    193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097,
    6145, 8193, 12289, 16385, 24577
};

constant uint deflate_distance_extra[30] = {
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6,
    6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13
};

constant uint deflate_code_length_order[19] = {
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15
};

// Numeric fields are serialized least significant bit first. A Huffman
// decoder instead accumulates the individually read bits in code order.
inline bool deflate_read_bits(device const uint* input, thread DeflateBits& bits,
                              uint count, thread uint& value) {
    uint limit = bits.bytes * 8u;
    if (bits.position > limit || count > limit - bits.position || count > 16u)
        return false;
    value = 0;
    for (uint index = 0; index < count; ++index) {
        uint pos = bits.position++;
        uint byte = archive_input_byte(input, bits.base + (pos >> 3));
        value |= ((byte >> (pos & 7u)) & 1u) << index;
    }
    return true;
}

// Construct the canonical codebook from symbol lengths. Complete trees use
// every available prefix. DEFLATE also permits a single one-bit code, and an
// unused distance alphabet for a block containing only literal symbols.
inline bool deflate_build_tree(thread DeflateTree& tree, thread const uchar* lengths,
                               uint size, bool allow_single, bool allow_empty) {
    if (size == 0 || size > 288u)
        return false;
    tree.used = 0;
    for (uint length = 0; length <= 15u; ++length)
        tree.counts[length] = 0;
    for (uint symbol = 0; symbol < size; ++symbol) {
        uint length = lengths[symbol];
        if (length > 15u)
            return false;
        if (length != 0) {
            ++tree.counts[length];
            ++tree.used;
        }
    }
    if (tree.used == 0)
        return allow_empty;

    int remaining = 1;
    for (uint length = 1; length <= 15u; ++length) {
        remaining = remaining * 2 - int(tree.counts[length]);
        if (remaining < 0)
            return false;
    }
    if (remaining != 0 && !(allow_single && tree.used == 1 && tree.counts[1] == 1))
        return false;

    uint next[16];
    uint position = 0;
    for (uint length = 1; length <= 15u; ++length) {
        next[length] = position;
        position += tree.counts[length];
    }
    for (uint symbol = 0; symbol < size; ++symbol) {
        uint length = lengths[symbol];
        if (length != 0)
            tree.symbols[next[length]++] = ushort(symbol);
    }
    return true;
}

// Canonical codes for a given width form a contiguous numeric interval.
// The symbol table is ordered by width then ascending symbol number.
inline bool deflate_read_symbol(device const uint* input, thread DeflateBits& bits,
                                thread const DeflateTree& tree, thread uint& symbol) {
    if (tree.used == 0)
        return false;
    uint first_code = 0;
    uint symbol_base = 0;
    uint code = 0;
    for (uint length = 1; length <= 15u; ++length) {
        uint bit;
        if (!deflate_read_bits(input, bits, 1, bit))
            return false;
        code = (code << 1) | bit;
        uint count = tree.counts[length];
        if (code >= first_code && code - first_code < count) {
            uint index = symbol_base + code - first_code;
            if (index >= tree.used)
                return false;
            symbol = tree.symbols[index];
            return true;
        }
        symbol_base += count;
        first_code = (first_code + count) << 1;
    }
    return false;
}

inline bool deflate_fixed_trees(thread DeflateTree& literals, thread DeflateTree& distances) {
    uchar lengths[288];
    for (uint symbol = 0; symbol < 288u; ++symbol) {
        if (symbol < 144u)
            lengths[symbol] = 8;
        else if (symbol < 256u)
            lengths[symbol] = 9;
        else if (symbol < 280u)
            lengths[symbol] = 7;
        else
            lengths[symbol] = 8;
    }
    if (!deflate_build_tree(literals, lengths, 288, false, false))
        return false;
    for (uint symbol = 0; symbol < 32u; ++symbol)
        lengths[symbol] = 5;
    return deflate_build_tree(distances, lengths, 32, false, false);
}

inline bool deflate_dynamic_trees(device const uint* input, thread DeflateBits& bits,
                                  thread DeflateTree& literals, thread DeflateTree& distances) {
    uint literal_count, distance_count, code_count;
    if (!deflate_read_bits(input, bits, 5, literal_count) ||
        !deflate_read_bits(input, bits, 5, distance_count) ||
        !deflate_read_bits(input, bits, 4, code_count))
        return false;
    literal_count += 257;
    distance_count += 1;
    code_count += 4;
    // System zlib rejects declared alphabets containing reserved distance
    // symbols 30 and 31, including unused ones. Match that host contract.
    if (literal_count > 286u || distance_count > 30u || code_count > 19u)
        return false;

    uchar code_lengths[19];
    for (uint index = 0; index < 19u; ++index)
        code_lengths[index] = 0;
    for (uint index = 0; index < code_count; ++index) {
        uint length;
        if (!deflate_read_bits(input, bits, 3, length))
            return false;
        code_lengths[deflate_code_length_order[index]] = uchar(length);
    }
    DeflateTree length_codes;
    if (!deflate_build_tree(length_codes, code_lengths, 19, false, false))
        return false;

    uchar lengths[318];
    uint needed = literal_count + distance_count;
    uint written = 0;
    while (written < needed) {
        uint symbol;
        if (!deflate_read_symbol(input, bits, length_codes, symbol))
            return false;
        if (symbol <= 15u) {
            lengths[written++] = uchar(symbol);
            continue;
        }

        uint extra;
        uint repeat;
        uchar value = 0;
        if (symbol == 16u) {
            if (written == 0 || !deflate_read_bits(input, bits, 2, extra))
                return false;
            repeat = 3u + extra;
            value = lengths[written - 1u];
        } else if (symbol == 17u) {
            if (!deflate_read_bits(input, bits, 3, extra))
                return false;
            repeat = 3u + extra;
        } else if (symbol == 18u) {
            if (!deflate_read_bits(input, bits, 7, extra))
                return false;
            repeat = 11u + extra;
        } else {
            return false;
        }
        if (repeat > needed - written)
            return false;
        for (uint index = 0; index < repeat; ++index)
            lengths[written++] = value;
    }

    // Every compressed block requires an end-of-block code. Distance symbols
    // may be absent but can never be read from an empty distance alphabet.
    return lengths[256] != 0 &&
           deflate_build_tree(literals, lengths, literal_count, true, false) &&
           deflate_build_tree(distances, lengths + literal_count, distance_count, true, true);
}

inline bool deflate_stored_block(device const uint* input, thread DeflateBits& bits,
                                device uint* output, uint output_base, uint decoded_len,
                                thread uint& written) {
    bits.position = (bits.position + 7u) & ~7u;
    uint length, complement;
    if (!deflate_read_bits(input, bits, 16, length) ||
        !deflate_read_bits(input, bits, 16, complement) ||
        (length ^ complement) != 0xffffu ||
        length > decoded_len - written ||
        length > bits.bytes - (bits.position >> 3))
        return false;
    uint source = bits.base + (bits.position >> 3);
    for (uint index = 0; index < length; ++index) {
        uint value = archive_input_byte(input, source + index);
        archive_write_byte(output, output_base, written++, value);
    }
    bits.position += length * 8u;
    return true;
}

inline bool deflate_huffman_block(device const uint* input, thread DeflateBits& bits,
                                 device uint* output, uint output_base, uint decoded_len,
                                 uint window, thread uint& written, bool fixed) {
    DeflateTree literals, distances;
    if (fixed) {
        if (!deflate_fixed_trees(literals, distances))
            return false;
    } else if (!deflate_dynamic_trees(input, bits, literals, distances)) {
        return false;
    }

    // Each nonterminal successful iteration writes at least one output byte,
    // so declared decoded length bounds the symbol and copy work.
    while (true) {
        uint symbol;
        if (!deflate_read_symbol(input, bits, literals, symbol))
            return false;
        if (symbol < 256u) {
            if (written == decoded_len)
                return false;
            archive_write_byte(output, output_base, written++, symbol);
            continue;
        }
        if (symbol == 256u)
            return true;
        if (symbol > 285u)
            return false;

        uint index = symbol - 257u;
        uint extra;
        if (!deflate_read_bits(input, bits, deflate_length_extra[index], extra))
            return false;
        // The system zlib decoder also accepts code 284 plus the largest
        // five-bit extra value as length 258. Preserve that compatible read.
        uint length = deflate_length_base[index] + extra;
        uint distance_code;
        if (!deflate_read_symbol(input, bits, distances, distance_code) || distance_code >= 30u)
            return false;
        if (!deflate_read_bits(input, bits, deflate_distance_extra[distance_code], extra))
            return false;
        uint distance = deflate_distance_base[distance_code] + extra;
        if (distance > window || distance > written || length > decoded_len - written)
            return false;

        // Forward copying also implements repeated matches where the source
        // extends into the bytes generated by this very match.
        for (uint copied = 0; copied < length; ++copied) {
            uint value = archive_output_byte(output, output_base, written - distance);
            archive_write_byte(output, output_base, written++, value);
        }
    }
}

inline bool deflate_adler_matches(device const uint* input, uint trailer,
                                  device uint* output, uint output_base, uint decoded_len) {
    uint a = 1;
    uint b = 0;
    for (uint index = 0; index < decoded_len; ++index) {
        a = (a + archive_output_byte(output, output_base, index)) % 65521u;
        b = (b + a) % 65521u;
    }
    uint saved = 0;
    for (uint index = 0; index < 4u; ++index)
        saved = (saved << 8) | archive_input_byte(input, trailer + index);
    return ((b << 16) | a) == saved;
}

inline bool decode_deflate_gpu(device const uint* input, uint input_base, uint encoded_len,
                               device uint* output, uint output_base, uint decoded_len,
                               bool wrapped) {
    if (encoded_len == 0 || encoded_len > 512u * 1024u ||
        decoded_len == 0 || decoded_len > 256u * 1024u ||
        input_base > 0xffffffffu - encoded_len ||
        output_base > 0xffffffffu - ((decoded_len - 1u) >> 2))
        return false;

    DeflateBits bits = {input_base, encoded_len, 0};
    uint window = 32768u;
    if (wrapped) {
        if (encoded_len < 6u)
            return false;
        uint cmf = archive_input_byte(input, input_base);
        uint flg = archive_input_byte(input, input_base + 1u);
        uint info = cmf >> 4;
        if ((cmf & 15u) != 8u || info > 7u ||
            (((cmf << 8) | flg) % 31u) != 0 || (flg & 32u) != 0)
            return false;
        window = 1u << (8u + info);
        bits.base += 2u;
        bits.bytes -= 6u;
    }

    uint written = 0;
    // Bound empty-block processing independently of the decoded-size cap.
    for (uint block = 0; block < 4096u; ++block) {
        uint header;
        if (!deflate_read_bits(input, bits, 3, header))
            return false;
        uint type = header >> 1;
        bool valid;
        if (type == 0u) {
            valid = deflate_stored_block(input, bits, output, output_base, decoded_len, written);
        } else if (type == 1u || type == 2u) {
            valid = deflate_huffman_block(input, bits, output, output_base, decoded_len,
                                          window, written, type == 1u);
        } else {
            return false;
        }
        if (!valid)
            return false;
        if ((header & 1u) != 0) {
            // Final Huffman codes can end within a byte. No additional
            // complete byte (including another raw stream) is accepted.
            if (written != decoded_len || (bits.position + 7u) / 8u != bits.bytes)
                return false;
            return !wrapped || deflate_adler_matches(input, input_base + encoded_len - 4u,
                                                    output, output_base, decoded_len);
        }
    }
    return false;
}
