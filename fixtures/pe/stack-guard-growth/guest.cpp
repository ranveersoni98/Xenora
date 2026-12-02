// SPDX-License-Identifier: GPL-3.0-or-later

// Freestanding AMD64 guest using the public Win64 thread and memory-query ABI.
#include <stdint.h>
#include <stddef.h>

using Handle = void *;
using ThreadStart = uint32_t (*)(void *);

struct MemoryInfo {
    const void *base;
    const void *allocation_base;
    uint32_t allocation_protect;
    uint16_t partition_id;
    uint64_t region_size;
    uint32_t state;
    uint32_t protect;
    uint32_t type;
};
static_assert(sizeof(MemoryInfo) == 48);
static_assert(offsetof(MemoryInfo, region_size) == 24);
static_assert(offsetof(MemoryInfo, state) == 32);
static_assert(offsetof(MemoryInfo, protect) == 36);
static_assert(offsetof(MemoryInfo, type) == 40);

extern "C" {
__declspec(dllimport) uint64_t VirtualQuery(const void *, MemoryInfo *, uint64_t);
__declspec(dllimport) Handle CreateThread(void *, uint64_t, ThreadStart, void *, uint32_t, uint32_t *);
__declspec(dllimport) uint32_t WaitForSingleObject(Handle, uint32_t);
__declspec(dllimport) int GetExitCodeThread(Handle, uint32_t *);
__declspec(dllimport) int CloseHandle(Handle);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(uint32_t);
}

enum Word {
    InitialAddress = 0,
    DeepestAddress = 1,
    Depth = 2,
    Checksum = 3,
    WorkerExit = 4,
    WaitResult = 5,
    ExitCodeResult = 6,
    CloseResult = 7,
    ThreadId = 8,
    InitialCurrent = 9,
    InitialPredecessor = 17,
    DeepestCurrent = 25,
    DeepestPredecessor = 33,
    OldPredecessor = 41,
    InitialBelowPredecessor = 49,
    DeepestBelowPredecessor = 57,
    UnwoundCurrent = 65,
    UnwoundPredecessor = 73,
    UnwoundBelowPredecessor = 81,
    ReportWords = 89
};

// Each query occupies eight words: requested address, return length,
// BaseAddress, AllocationBase, RegionSize, State, Protect, and Type.
// A failed query records zeroes in the six output words.
#pragma section(".gate", read, write)
__declspec(allocate(".gate")) static volatile uint64_t report[ReportWords] = {};

static constexpr uint64_t PageSize = 4096;
static constexpr uint64_t FrameCount = 200;
static constexpr uint64_t ExpectedChecksum = 81800;

static __declspec(noinline) uint64_t query(Word start, uint64_t address) {
    MemoryInfo info;
    report[start] = address;
    const uint64_t length = VirtualQuery(reinterpret_cast<const void *>(address), &info, sizeof(info));
    report[start + 1] = length;
    if (length == sizeof(info)) {
        report[start + 2] = reinterpret_cast<uint64_t>(info.base);
        report[start + 3] = reinterpret_cast<uint64_t>(info.allocation_base);
        report[start + 4] = info.region_size;
        report[start + 5] = info.state;
        report[start + 6] = info.protect;
        report[start + 7] = info.type;
    } else {
        for (unsigned i = 2; i < 8; ++i)
            report[start + i] = 0;
    }
    return length;
}

// VirtualQuery may report the run beginning on the page queried. Walk down
// to the lowest contiguous writable page, then across the adjacent guard run.
// The declared 256 KiB reserve bounds both walks. No guard byte is read here.
static bool matches(Word result, Word current, uint64_t protect) {
    return report[result + 1] == sizeof(MemoryInfo) &&
           report[result + 3] == report[current + 3] &&
           report[result + 5] == 0x1000 && // MEM_COMMIT
           report[result + 6] == protect;
}

static void copy_query(Word destination, Word source) {
    for (unsigned i = 0; i < 8; ++i)
        report[destination + i] = report[source + i];
}

static __declspec(noinline) bool snapshot(Word current, Word predecessor, Word reserve,
                                         uint64_t address) {
    if (query(current, address) != sizeof(MemoryInfo))
        return false;
    for (unsigned page = 0; page < 64; ++page) {
        query(predecessor, report[current + 2] - PageSize);
        if (!matches(predecessor, current, 4)) // PAGE_READWRITE
            break;
        if (report[predecessor + 2] >= report[current + 2])
            return false;
        copy_query(current, predecessor);
        if (page == 63)
            return false;
    }
    for (unsigned page = 0; page < 64; ++page) {
        // If a query failed, its result fields are zero but its requested
        // address remains available for this bounded observation.
        const uint64_t base = report[predecessor + 1] == sizeof(MemoryInfo)
                                  ? report[predecessor + 2]
                                  : report[predecessor];
        query(reserve, base - PageSize);
        if (!matches(predecessor, current, 0x104)) // PAGE_READWRITE | PAGE_GUARD
            return true;
        if (!matches(reserve, current, 0x104)) {
            // Re-query from the allocation base to see the complete reserved
            // run. Allow an inaccessible committed terminal page below it.
            const uint64_t allocation = report[current + 3];
            query(reserve, allocation);
            if (matches(reserve, current, 1)) { // PAGE_NOACCESS
                const uint64_t end = report[reserve + 2] + report[reserve + 4];
                if (end > allocation && end < report[predecessor + 2])
                    query(reserve, end);
            }
            return true;
        }
        if (report[reserve + 2] >= report[predecessor + 2])
            return false;
        copy_query(predecessor, reserve);
    }
    return false;
}

static __declspec(noinline) uint64_t descend(uint64_t depth) {
    volatile uint64_t frame[64];
    report[Depth] += 1;
    for (uint64_t i = 0; i < 64; ++i)
        frame[i] = depth + i;
    frame[63] = depth * 3 + 7;

    uint64_t inner = 0;
    if (depth == FrameCount) {
        const uint64_t address = reinterpret_cast<uint64_t>(&frame[0]);
        report[DeepestAddress] = address;
        if (snapshot(DeepestCurrent, DeepestPredecessor, DeepestBelowPredecessor, address)) {
            query(OldPredecessor, report[InitialPredecessor]);
        } else {
            report[Depth] = 0;
        }
    } else {
        inner = descend(depth + 1);
    }

    // Read after the recursive call so every frame remains live at the bottom.
    return inner + frame[0] + frame[63];
}

static uint32_t worker(void *) {
    volatile uint64_t marker = 0;
    const uint64_t address = reinterpret_cast<uint64_t>(&marker);
    report[InitialAddress] = address;
    if (!snapshot(InitialCurrent, InitialPredecessor, InitialBelowPredecessor, address))
        return 11;
    const uint64_t checksum = descend(1);
    report[Checksum] = checksum;
    if (!snapshot(UnwoundCurrent, UnwoundPredecessor, UnwoundBelowPredecessor, address))
        return 14;

    // The host asserts the guard-specific query outcomes separately, so a
    // fully committed implementation can establish the recursion/control baseline.
    if (report[DeepestCurrent + 1] != sizeof(MemoryInfo))
        return 12;
    if (checksum != ExpectedChecksum || report[Depth] != FrameCount ||
        report[InitialAddress] <= report[DeepestAddress])
        return 13;
    return 0;
}

extern "C" void entry() {
    uint32_t thread_id = 0;
    Handle thread = CreateThread(nullptr, PageSize, worker, nullptr, 0, &thread_id);
    report[ThreadId] = thread_id;
    if (!thread || !thread_id)
        ExitProcess(21);

    const uint32_t waited = WaitForSingleObject(thread, UINT32_MAX);
    report[WaitResult] = waited;
    uint32_t exit_code = UINT32_MAX;
    const int got_exit = GetExitCodeThread(thread, &exit_code);
    report[ExitCodeResult] = static_cast<uint32_t>(got_exit);
    report[WorkerExit] = exit_code;
    const int closed = CloseHandle(thread);
    report[CloseResult] = static_cast<uint32_t>(closed);
    ExitProcess(waited == 0 && got_exit && exit_code == 0 && closed ? 0 : 22);
}
