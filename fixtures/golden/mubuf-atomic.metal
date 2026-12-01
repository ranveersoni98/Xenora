#include <metal_stdlib>
using namespace metal;
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device atomic_uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]],
    uint grid [[threads_per_grid]]) {
    uint t0 = index;
    uint t1 = 0x00000002u;
    uint t2 = t0 << (t1 & 31u);
    uint t3 = 0x00000001u;
    uint t4 = t2 + t3;
    uint t5 = 0x00000001u;
    uint t6 = 0u; if (t4 < grid) { t6 = atomic_fetch_add_explicit(&output[t4], t5, memory_order_relaxed); }
    uint t7 = 0x00000002u;
    uint t8 = t2 + t7;
    uint t9 = t0 + t3;
    uint t10 = 0x00000000u;
    uint t11 = 0u; if (t8 < grid) { uint expected = atomic_load_explicit(&output[t8], memory_order_relaxed); while (expected == t10) { if (atomic_compare_exchange_weak_explicit(&output[t8], &expected, t9, memory_order_relaxed, memory_order_relaxed)) { break; } } t11 = expected; }
    if ((ulong(t2) + 0ul) < grid) { atomic_store_explicit(&output[(ulong(t2) + 0ul)], t11, memory_order_relaxed); }
}
