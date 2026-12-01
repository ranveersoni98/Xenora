#include <metal_stdlib>
using namespace metal;
[[max_total_threads_per_threadgroup(512)]]
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]],
    uint thread_index [[thread_index_in_threadgroup]]) {
    threadgroup atomic_uint xenora_lds[4096];
    const uint xenora_ds_wave_base = (thread_index >> 5u) * 256u;
    if ((thread_index & 31u) == 0u) {
        for (uint ds_slot = 0u; ds_slot < 256u; ds_slot += 1u) {
            atomic_store_explicit(&xenora_lds[xenora_ds_wave_base + ds_slot], 0u, memory_order_relaxed);
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint t0 = 0x00000000u;
    uint t1 = 0x00000001u;
    atomic_fetch_add_explicit(&xenora_lds[xenora_ds_wave_base + ((t0) >> 2u)], t1, memory_order_relaxed);
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint t4 = atomic_fetch_add_explicit(&xenora_lds[xenora_ds_wave_base + ((t0) >> 2u)], t1, memory_order_relaxed);
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint t6 = atomic_load_explicit(&xenora_lds[xenora_ds_wave_base + ((t0) >> 2u)], memory_order_relaxed);
    output[index] = t6;
}
