// SPDX-License-Identifier: GPL-3.0-or-later
// Original freestanding PE fixture: atomic one-time heap initialization.
typedef unsigned char u8;
typedef unsigned int u32;
typedef unsigned long long u64;
typedef int i32;

#define IMPORT __declspec(dllimport)
IMPORT i32 D3D12CreateDevice(void *adapter, u32 level, const u8 *iid, void **out);
IMPORT __declspec(noreturn) void ExitProcess(u32 code);

static const u8 DEVICE_IID[16] = {
    0xf1, 0x19, 0x98, 0x18, 0xb6, 0x1d, 0x57, 0x4b,
    0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7,
};
static const u8 HEAP_IID[16] = {
    0x1d, 0x47, 0xfb, 0x8e, 0x6c, 0x61, 0x49, 0x4f,
    0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51,
};
typedef struct {
    u32 heap_type;
    u32 descriptor_count;
    u32 flags;
    u32 node_mask;
    u64 requested_address;
    u64 byte_span;
} ExtendedHeapDesc;

typedef i32 (*CreateHeap)(void *, const ExtendedHeapDesc *, const u8 *, void **);
typedef u32 (*Increment)(void *, u32);
typedef u32 (*Release)(void *);
typedef struct { u64 ptr; } CpuHandle;
typedef CpuHandle (*CpuStart)(void *);
typedef CpuHandle (*GpuStart)(void *);

static u32 initialization_state;
static void *heap_object;

static u32 initialize_once(void *device) {
    u32 expected = 0;
    if (__atomic_compare_exchange_n(&initialization_state, &expected, 1, 0,
                                    __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST)) {
        ExtendedHeapDesc desc = {1, 128, 1, 1, 0, 4096};
        void **table = *(void ***)device;
        if (((Increment)table[15])(device, 1) != 32) return 11;
        if (((CreateHeap)table[14])(device, &desc, HEAP_IID, &heap_object) != 0)
            return 12;
        if (heap_object == 0) return 13;
        CpuHandle cpu = ((CpuStart)(*(void ***)heap_object)[9])(heap_object);
        if (cpu.ptr == 0 || (cpu.ptr & 31) != 0) return 18;
        CpuHandle gpu = ((GpuStart)(*(void ***)heap_object)[10])(heap_object);
        if ((gpu.ptr & (1ull << 63)) == 0 || cpu.ptr == gpu.ptr) return 20;
        *(volatile u32 *)(cpu.ptr) = 0x11223344u;
        *(volatile u32 *)(cpu.ptr + 127u * 32u) = 0xaabbccddu;
        if (*(volatile u32 *)(cpu.ptr) != 0x11223344u ||
            *(volatile u32 *)(cpu.ptr + 127u * 32u) != 0xaabbccddu) return 19;
        __atomic_store_n(&initialization_state, 2, __ATOMIC_SEQ_CST);
    }
    return __atomic_load_n(&initialization_state, __ATOMIC_SEQ_CST) == 2 ? 0 : 14;
}

void entry(void) {
    void *device = 0;
    if (D3D12CreateDevice(0, 0xb000, DEVICE_IID, &device) != 0 || device == 0)
        ExitProcess(10);
    u32 result = initialize_once(device);
    if (result != 0) ExitProcess(result);
    result = initialize_once(device);
    if (result != 0 || initialization_state != 2) ExitProcess(15);
    if (((Release)(*(void ***)heap_object)[2])(heap_object) != 0) ExitProcess(16);
    if (((Release)(*(void ***)device)[2])(device) != 0) ExitProcess(17);
    ExitProcess(0);
}
