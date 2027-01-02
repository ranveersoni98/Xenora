// SPDX-License-Identifier: GPL-3.0-or-later
#include <metal_stdlib>
using namespace metal;

// One SIMD group for prefix reduction. One lane for ordered budget and
// ring reservations, so earlier records always win under pressure.
kernel void clamp_batch(device const uint *src [[buffer(0)]],
                        device uint *dst [[buffer(1)]],
                        device uint *state [[buffer(2)]],
                        constant uint *p [[buffer(3)]],
                        uint lane [[thread_index_in_threadgroup]],
                        uint width [[threads_per_simdgroup]]) {
    uint n = p[0], kind = p[1], limit = p[2];
    uint prefix = 0;
    if (kind == 5) {
        for (uint i = lane; i < n; i += width)
            if (src[i]) prefix = i + 1;
        prefix = simd_max(prefix);
        n = 1;
    }
    if (lane != 0) return;
    if (p[4]) {
        state[0] = 1u << 27;
        state[1] = state[16] = state[17] = 0;
    }
    uint budget = state[0], cursor = state[1];
    for (uint i = 0; i < n; ++i) {
        device const uint *a = src + 16 * i;
        device uint *b = dst + 16 * i;
        for (uint j = 0; j < 16; ++j) b[j] = 0;
        bool changed = false;
        if (kind <= 1) {
            uint start = min(a[2], limit);
            uint count = min(a[0], min(1u << 24, limit - start));
            uint instances = min(a[1], min(budget, 1u << 26) / max(count, 1u));
            uint base = a[3 + kind];
            instances = min(instances, 0xffffffffu - base);
            b[0] = count; b[1] = instances; b[2] = start;
            b[3] = a[3];
            if (kind == 1) b[4] = base;
            budget -= count * instances;
            changed = count != a[0] || instances != a[1] || start != a[2];
        } else if (kind == 4) {
            uint vertices = min(a[0], min(budget, 1u << 24));
            uint available = (p[3] - cursor) / limit;
            if (vertices > available) { vertices = 0; ++state[17]; }
            b[0] = (vertices + 63) / 64; b[1] = b[2] = 1;
            b[4] = vertices; b[5] = 1; b[8] = cursor;
            cursor += (vertices * limit + 63) & ~63u;
            budget -= vertices;
            changed = vertices != a[0];
        } else {
            uint cap = min(budget, 1u << 20);
            uint x = kind == 5 ? prefix : a[0];
            uint y = kind == 5 ? 1 : a[1];
            uint z = kind == 5 ? 1 : a[2];
            if (kind == 3) {
                cap = min(cap, 65535u);
                if (!y || !z) cap = 0;
            }
            b[0] = min(x, cap);
            b[1] = kind == 3 ? 1 : min(y, cap / max(b[0], 1u));
            b[2] = kind == 3 ? 1 : min(z, cap / max(b[0] * b[1], 1u));
            budget -= b[0] * b[1] * b[2];
            changed = x != b[0] || y != b[1] || z != b[2];
        }
        if (changed) ++state[16];
    }
    state[0] = budget;
    state[1] = cursor;
}
