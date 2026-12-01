#include <metal_stdlib>
using namespace metal;
static inline uint xenora_f32_to_f16_rtz(uint bits) {
    uint sign = bits >> 31u;
    uint e = (bits >> 23u) & 0xffu;
    uint f = bits & 0x7fffffu;
    if (e == 255u) {
        if (f != 0u) { return 0x7e00u; }
        return (sign << 15u) | 0x7c00u;
    }
    if (e == 0u) { return sign << 15u; }
    int eu = int(e) - 127;
    if (eu > 15) { return (sign << 15u) | 0x7c00u; }
    uint sig = f | 0x800000u;
    if (eu >= -14) {
        uint e16 = uint(eu + 15);
        uint mant = (sig >> 13u) & 0x3ffu;
        return (sign << 15u) | (e16 << 10u) | mant;
    }
    int shift = -eu - 1;
    uint value = shift >= 32 ? 0u : (sig >> uint(shift));
    return (sign << 15u) | (value & 0xffffu);
}
static inline uint xenora_pkrtz_f16(uint first, uint second) {
    return xenora_f32_to_f16_rtz(first) | (xenora_f32_to_f16_rtz(second) << 16u);
}
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = input[index];
    uint t1 = 0x3f800000u;
    uint t2 = xenora_pkrtz_f16(t0, t1);
    uint t3 = 0x477ff000u;
    uint t4 = xenora_pkrtz_f16(t3, t1);
    uint t5 = t2 ^ t4;
    output[index] = t5;
}
