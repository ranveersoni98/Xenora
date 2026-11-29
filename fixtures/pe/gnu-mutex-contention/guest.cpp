// SPDX-License-Identifier: GPL-3.0-or-later

#include <atomic>
#include <cstdint>
#include <cstdio>
#include <windows.h>

#if DIRECT_PTHREAD
#include <pthread.h>
static pthread_mutex_t mutex;
static void initialize_mutex() {
    if (pthread_mutex_init(&mutex, nullptr) != 0)
        ExitProcess(10);
}
static void lock() {
    if (pthread_mutex_lock(&mutex) != 0)
        ExitProcess(11);
}
static void unlock() {
    if (pthread_mutex_unlock(&mutex) != 0)
        ExitProcess(12);
}
static void destroy_mutex() {
    if (pthread_mutex_destroy(&mutex) != 0)
        ExitProcess(13);
}
#else
#include <mutex>
static std::mutex mutex;
static void initialize_mutex() {}
static void lock() { mutex.lock(); }
static void unlock() { mutex.unlock(); }
static void destroy_mutex() {}
#endif

static DWORD main_thread;
static unsigned main_initializations;
static std::atomic<unsigned> published{0};

#if CONTENDED
static unsigned worker_initializations;
static std::atomic<unsigned> worker_initial{0};
static std::atomic<unsigned> worker_final{0};
static std::atomic<std::uintptr_t> worker_address{0};
static std::atomic<unsigned> observed{99};
static HANDLE started, finished;
#endif

__attribute__((noinline)) static unsigned initial_value() {
#if CONTENDED
    if (GetCurrentThreadId() != main_thread) {
        ++worker_initializations;
        return 29;
    }
#endif
    ++main_initializations;
    return 17;
}

static thread_local unsigned value = initial_value();

__attribute__((noinline)) static unsigned *local_address() {
    return &value;
}

#if CONTENDED
static DWORD WINAPI worker(void *) {
    unsigned *const address = local_address();
    worker_initial.store(*address, std::memory_order_relaxed);
    worker_address.store(reinterpret_cast<std::uintptr_t>(address), std::memory_order_relaxed);
    *address = 202;
    if (!SetEvent(started))
        return 20;

    lock();
    observed.store(published.load(std::memory_order_relaxed), std::memory_order_relaxed);
    worker_final.store(value, std::memory_order_relaxed);
    const bool retained = local_address() == address && value == 202 && worker_initializations == 1;
    unlock();

    if (!SetEvent(finished))
        return 21;
    return retained ? 0 : 22;
}
#endif

int main() {
    main_thread = GetCurrentThreadId();
    unsigned *const main_address = local_address();
    const unsigned initial = *main_address;
    if (initial != 17 || main_initializations != 1)
        return 23;
    *main_address = 101;

    initialize_mutex();
    lock();
    published.store(17, std::memory_order_relaxed);
#if CONTENDED
    started = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    finished = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (!started || !finished)
        return 30;
    HANDLE thread = CreateThread(nullptr, 0, worker, nullptr, 0, nullptr);
    if (!thread || WaitForSingleObject(started, 50) != WAIT_OBJECT_0)
        return 31;

    // The owning main thread stays alive across release. A contender that
    // can enter early signals finished before main publishes 42.
    const DWORD before = WaitForSingleObject(finished, 40);
    const auto other_address = worker_address.load(std::memory_order_relaxed);
    const bool distinct = other_address != 0 &&
                          other_address != reinterpret_cast<std::uintptr_t>(main_address);
    published.store(42, std::memory_order_relaxed);
    unlock();
    const DWORD after = WaitForSingleObject(finished, 40);
    const unsigned received = observed.load(std::memory_order_relaxed);
    std::printf("mutex: before=%lu after=%lu observed=%u published=%u\n",
                static_cast<unsigned long>(before), static_cast<unsigned long>(after),
                received, published.load(std::memory_order_relaxed));
    if (before != WAIT_TIMEOUT)
        return 51;
    if (after != WAIT_OBJECT_0)
        return 52;
    DWORD status;
    if (WaitForSingleObject(thread, 40) != WAIT_OBJECT_0 ||
        !GetExitCodeThread(thread, &status) || status != 0 ||
        !CloseHandle(thread) || !CloseHandle(started) || !CloseHandle(finished))
        return 53;
    const unsigned worker_seed = worker_initial.load(std::memory_order_relaxed);
    const unsigned worker_retained = worker_final.load(std::memory_order_relaxed);
    if (received != 42 || !distinct || worker_seed != 29 || worker_retained != 202 ||
        worker_initializations != 1 || main_initializations != 1 ||
        local_address() != main_address || value != 101)
        return 54;
    std::printf("tls: main=%u->%u worker=%u->%u distinct=%u initializations=%u/%u\n",
                initial, value, worker_seed, worker_retained, static_cast<unsigned>(distinct),
                main_initializations, worker_initializations);
#else
    unlock();
    lock();
    const unsigned received = published.load(std::memory_order_relaxed);
    unlock();
    if (received != 17 || local_address() != main_address || value != 101 ||
        main_initializations != 1)
        return 40;
    std::printf("mutex: uncontended published=%u\n", received);
    std::printf("tls: main=%u->%u initializations=%u\n", initial, value, main_initializations);
#endif
    destroy_mutex();
    return 0;
}
