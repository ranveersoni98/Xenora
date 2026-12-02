// SPDX-License-Identifier: GPL-3.0-or-later
// Original freestanding Win64 guest. Every run evaluates the same input domain.
using u32 = unsigned int;
using u64 = unsigned long long;

#define IMPORT extern "C" __declspec(dllimport)
IMPORT u64 CreateThread(void *, u64, u32 (*)(void *), void *, u32, u32 *);
IMPORT u64 CreateEventW(void *, int, int, const unsigned short *);
IMPORT int SetEvent(u64);
IMPORT u32 WaitForSingleObject(u64, u32);
IMPORT int GetExitCodeThread(u64, u32 *);
IMPORT u32 GetCurrentThreadId();
IMPORT int CloseHandle(u64);
IMPORT __declspec(noreturn) void ExitProcess(u32);
IMPORT u32 XenoraWorkloadWorkers();
IMPORT u32 XenoraWorkloadWorker(u32, u32, u64, u32);
IMPORT u32 XenoraWorkloadTotal(u32, u64, u32);

constexpr u32 item_count = 65536;
constexpr u32 wait_ms = 30000;
constexpr u32 max_workers = 8;

struct Job {
    u64 ready;
    u32 index;
    u32 begin;
    u32 end;
    u32 count;
    u64 sum;
};

static Job jobs[max_workers];
static u64 start;

static u32 worker(void *argument) {
    auto &job = *static_cast<Job *>(argument);
    if (!SetEvent(job.ready) || WaitForSingleObject(start, wait_ms) != 0)
        return 1;

    // Volatile accumulation keeps the scalar loop and its memory traffic live.
    // Each worker touches only its own result and local accumulator.
    volatile u64 sum = 0;
    u32 count = 0;
    for (u32 value = job.begin; value < job.end; ++value) {
        const u64 term = static_cast<u64>(value) * value;
        sum = sum + term;
        ++count;
    }
    job.sum = sum;
    job.count = count;
    return XenoraWorkloadWorker(job.index, job.count, job.sum, GetCurrentThreadId()) ? 0 : 2;
}

extern "C" void entry() {
    const u32 workers = XenoraWorkloadWorkers();
    if (workers != 1 && workers != 2 && workers != 4 && workers != 8)
        ExitProcess(10);
    start = CreateEventW(nullptr, 1, 0, nullptr);
    if (!start) ExitProcess(11);

    u64 threads[max_workers];
    u32 width = item_count / workers;
    for (u32 index = 0; index < workers; ++index) {
        Job &job = jobs[index];
        job.index = index;
        job.begin = index * width + 1;
        job.end = job.begin + width;
        job.ready = CreateEventW(nullptr, 1, 0, nullptr);
        if (!job.ready) ExitProcess(12);
        threads[index] = CreateThread(nullptr, 0, worker, &job, 0, nullptr);
        if (!threads[index]) ExitProcess(13);
    }
    // Every ready event signals arrival at the gate, not necessarily that its
    // worker has parked. No worker starts CPU work before all have arrived.
    for (u32 index = 0; index < workers; ++index) {
        if (WaitForSingleObject(jobs[index].ready, wait_ms) != 0)
            ExitProcess(14);
    }
    if (!SetEvent(start)) ExitProcess(15);

    u64 sum = 0;
    u32 count = 0;
    for (u32 index = 0; index < workers; ++index) {
        u32 status = 1;
        if (WaitForSingleObject(threads[index], wait_ms) != 0 ||
            !GetExitCodeThread(threads[index], &status) || status != 0)
            ExitProcess(16);
        if (!CloseHandle(threads[index]) || !CloseHandle(jobs[index].ready))
            ExitProcess(17);
        sum += jobs[index].sum;
        count += jobs[index].count;
    }
    if (!CloseHandle(start)) ExitProcess(18);
    if (!XenoraWorkloadTotal(count, sum, GetCurrentThreadId())) ExitProcess(19);
    ExitProcess(0);
}
