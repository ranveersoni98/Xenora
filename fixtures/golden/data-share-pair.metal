#include <metal_stdlib>
using namespace metal;
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]],
    uint thread_index [[thread_index_in_threadgroup]]) {
    threadgroup uint xenora_lds[4096];
    const uint xenora_ds_wave_base = (thread_index >> 5u) * 256u;
    if ((thread_index & 31u) == 0u) {
        for (uint ds_slot = 0u; ds_slot < 256u; ds_slot += 1u) {
            xenora_lds[xenora_ds_wave_base + ds_slot] = 0u;
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint t0 = input[index];
    uint t1 = 0x000003f8u;
    uint t2 = t0 & t1;
    uint t3 = 0x00000001u;
    uint t4 = t0 + t3;
    uint t5 = 0x00000002u;
    uint t6 = t0 + t5;
    { uint ds_a0 = t2 + 0u; uint ds_a1 = t2 + 4u; xenora_lds[xenora_ds_wave_base + ((ds_a0) >> 2u)] = t4;
    if (ds_a0 != ds_a1) { xenora_lds[xenora_ds_wave_base + ((ds_a1) >> 2u)] = t6; } }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint t9 = xenora_lds[xenora_ds_wave_base + ((t2) >> 2u)];
    uint t10 = xenora_lds[xenora_ds_wave_base + (((t2 + 4u)) >> 2u)];
    uint t11 = t9 + t10;
    output[index] = t11;
}
