#include <metal_stdlib>
using namespace metal;
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = input[index];
    uint t1 = (t0 & 0x80000000u) | (((t0 & 0x80000000u) != 0u ? 0u - t0 : t0) == 0u ? 0u : ((t0 & 0x80000000u) != 0u ? 0u - t0 : t0) < 0x01000000u ? ((((31u - clz(((t0 & 0x80000000u) != 0u ? 0u - t0 : t0))) + 126u) << 23u) + (((t0 & 0x80000000u) != 0u ? 0u - t0 : t0) << ((23u - (31u - clz(((t0 & 0x80000000u) != 0u ? 0u - t0 : t0)))) & 31u))) : ((((31u - clz(((t0 & 0x80000000u) != 0u ? 0u - t0 : t0))) + 126u) << 23u) + (((t0 & 0x80000000u) != 0u ? 0u - t0 : t0) >> (((31u - clz(((t0 & 0x80000000u) != 0u ? 0u - t0 : t0))) - 23u) & 31u)) + (((((t0 & 0x80000000u) != 0u ? 0u - t0 : t0) & ((1u << (((31u - clz(((t0 & 0x80000000u) != 0u ? 0u - t0 : t0))) - 23u) & 31u)) - 1u)) > (1u << (((((31u - clz(((t0 & 0x80000000u) != 0u ? 0u - t0 : t0))) - 23u) & 31u) - 1u) & 31u)) || ((((t0 & 0x80000000u) != 0u ? 0u - t0 : t0) & ((1u << (((31u - clz(((t0 & 0x80000000u) != 0u ? 0u - t0 : t0))) - 23u) & 31u)) - 1u)) == (1u << (((((31u - clz(((t0 & 0x80000000u) != 0u ? 0u - t0 : t0))) - 23u) & 31u) - 1u) & 31u)) && ((((t0 & 0x80000000u) != 0u ? 0u - t0 : t0) >> (((31u - clz(((t0 & 0x80000000u) != 0u ? 0u - t0 : t0))) - 23u) & 31u)) & 1u) != 0u)) ? 1u : 0u)));
    uint t2 = (t0 == 0u ? 0u : t0 < 0x01000000u ? ((((31u - clz(t0)) + 126u) << 23u) + (t0 << ((23u - (31u - clz(t0))) & 31u))) : ((((31u - clz(t0)) + 126u) << 23u) + (t0 >> (((31u - clz(t0)) - 23u) & 31u)) + (((t0 & ((1u << (((31u - clz(t0)) - 23u) & 31u)) - 1u)) > (1u << (((((31u - clz(t0)) - 23u) & 31u) - 1u) & 31u)) || ((t0 & ((1u << (((31u - clz(t0)) - 23u) & 31u)) - 1u)) == (1u << (((((31u - clz(t0)) - 23u) & 31u) - 1u) & 31u)) && ((t0 >> (((31u - clz(t0)) - 23u) & 31u)) & 1u) != 0u)) ? 1u : 0u)));
    uint t3 = ((t0 & 0xffu) == 0u ? 0u : ((((31u - clz((t0 & 0xffu))) + 126u) << 23u) + ((t0 & 0xffu) << ((23u - (31u - clz((t0 & 0xffu)))) & 31u))));
    uint t4 = (((t0 >> 8u) & 0xffu) == 0u ? 0u : ((((31u - clz(((t0 >> 8u) & 0xffu))) + 126u) << 23u) + (((t0 >> 8u) & 0xffu) << ((23u - (31u - clz(((t0 >> 8u) & 0xffu)))) & 31u))));
    uint t5 = (((t0 >> 16u) & 0xffu) == 0u ? 0u : ((((31u - clz(((t0 >> 16u) & 0xffu))) + 126u) << 23u) + (((t0 >> 16u) & 0xffu) << ((23u - (31u - clz(((t0 >> 16u) & 0xffu)))) & 31u))));
    uint t6 = ((t0 >> 24u) == 0u ? 0u : ((((31u - clz((t0 >> 24u))) + 126u) << 23u) + ((t0 >> 24u) << ((23u - (31u - clz((t0 >> 24u)))) & 31u))));
    uint t7 = t1 ^ t2;
    uint t8 = t3 ^ t7;
    uint t9 = t4 ^ t8;
    uint t10 = t5 ^ t9;
    uint t11 = t6 ^ t10;
    output[index] = t11;
}
