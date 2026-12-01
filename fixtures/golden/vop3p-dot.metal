#include <metal_stdlib>
using namespace metal;
static inline uint xenora_sext16(uint v) {
    return (v & 0xffffu) | (0xffff0000u * ((v >> 15u) & 1u));
}
static inline uint xenora_sext8(uint v) {
    return (v & 0xffu) | (0xffffff00u * ((v >> 7u) & 1u));
}
static inline uint xenora_sext4(uint v) {
    return (v & 0xfu) | (0xfffffff0u * ((v >> 3u) & 1u));
}
static inline uint xenora_dot2_i16(uint a, uint b, uint c) {
    return xenora_sext16(a) * xenora_sext16(b)
        + xenora_sext16(a >> 16u) * xenora_sext16(b >> 16u) + c;
}
static inline uint xenora_dot2_u16(uint a, uint b, uint c) {
    return (a & 0xffffu) * (b & 0xffffu) + (a >> 16u) * (b >> 16u) + c;
}
static inline uint xenora_dot4_i8(uint a, uint b, uint c) {
    return xenora_sext8(a) * xenora_sext8(b)
        + xenora_sext8(a >> 8u) * xenora_sext8(b >> 8u)
        + xenora_sext8(a >> 16u) * xenora_sext8(b >> 16u)
        + xenora_sext8(a >> 24u) * xenora_sext8(b >> 24u) + c;
}
static inline uint xenora_dot4_u8(uint a, uint b, uint c) {
    return (a & 0xffu) * (b & 0xffu)
        + ((a >> 8u) & 0xffu) * ((b >> 8u) & 0xffu)
        + ((a >> 16u) & 0xffu) * ((b >> 16u) & 0xffu)
        + ((a >> 24u) & 0xffu) * ((b >> 24u) & 0xffu) + c;
}
static inline uint xenora_dot8_i4(uint a, uint b, uint c) {
    return xenora_sext4(a) * xenora_sext4(b)
        + xenora_sext4(a >> 4u) * xenora_sext4(b >> 4u)
        + xenora_sext4(a >> 8u) * xenora_sext4(b >> 8u)
        + xenora_sext4(a >> 12u) * xenora_sext4(b >> 12u)
        + xenora_sext4(a >> 16u) * xenora_sext4(b >> 16u)
        + xenora_sext4(a >> 20u) * xenora_sext4(b >> 20u)
        + xenora_sext4(a >> 24u) * xenora_sext4(b >> 24u)
        + xenora_sext4(a >> 28u) * xenora_sext4(b >> 28u) + c;
}
static inline uint xenora_dot8_u4(uint a, uint b, uint c) {
    return (a & 0xfu) * (b & 0xfu)
        + ((a >> 4u) & 0xfu) * ((b >> 4u) & 0xfu)
        + ((a >> 8u) & 0xfu) * ((b >> 8u) & 0xfu)
        + ((a >> 12u) & 0xfu) * ((b >> 12u) & 0xfu)
        + ((a >> 16u) & 0xfu) * ((b >> 16u) & 0xfu)
        + ((a >> 20u) & 0xfu) * ((b >> 20u) & 0xfu)
        + ((a >> 24u) & 0xfu) * ((b >> 24u) & 0xfu)
        + ((a >> 28u) & 0xfu) * ((b >> 28u) & 0xfu) + c;
}
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = input[index];
    uint t1 = 0x3c01b2a1u;
    uint t2 = 0x80017fffu;
    uint t3 = xenora_dot2_i16(t0, t1, t2);
    uint t4 = xenora_dot2_u16(t3, t0, t1);
    uint t5 = xenora_dot4_i8(t4, t0, t2);
    uint t6 = xenora_dot4_u8(t5, t1, t0);
    uint t7 = xenora_dot8_i4(t6, t0, t2);
    uint t8 = xenora_dot8_u4(t7, t1, t0);
    uint t9 = t3 ^ t4;
    uint t10 = t5 ^ t9;
    uint t11 = t6 ^ t10;
    uint t12 = t7 ^ t11;
    uint t13 = t8 ^ t12;
    output[index] = t13;
}
