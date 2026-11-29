// SPDX-License-Identifier: GPL-3.0-or-later
//
// The original V3 guest. Each scenario records counts and sums that the
// contract fixes whatever the interleaving; the host computes them itself.
// Built with DEADLOCK, two threads take two locks in opposite order instead.

#include "guest.h"

#define REPORT_WORDS 40
static u64 report[REPORT_WORDS];
static u32 report_count;
static u32 errors;

static void emit(u64 value) {
    if (report_count < REPORT_WORDS) report[report_count++] = value;
}
static void expect_true(int holds) { errors += !holds; }

// 1. Bounded queue: three producers, two consumers, condition variables.
#define CAPACITY 4
#define PER_PRODUCER 40
static struct critical_section queue_lock;
static struct condition not_full, not_empty;
static u32 ring[CAPACITY], head, depth, max_depth, popped;
static u64 popped_sum, popped_xor;

static void push(u32 value) {
    EnterCriticalSection(&queue_lock);
    while (depth == CAPACITY) SleepConditionVariableCS(&not_full, &queue_lock, INFINITE);
    ring[(head + depth++) % CAPACITY] = value;
    if (depth > max_depth) max_depth = depth;
    WakeConditionVariable(&not_empty);
    LeaveCriticalSection(&queue_lock);
}

static u32 producer(void *parameter) {
    const u32 base = (u32)(u64)parameter * 1000;
    for (u32 i = 0; i < PER_PRODUCER; ++i) push(base + i);
    return 0;
}

static u32 consumer(void *parameter) {
    (void)parameter;
    for (;;) {
        EnterCriticalSection(&queue_lock);
        while (depth == 0) SleepConditionVariableCS(&not_empty, &queue_lock, INFINITE);
        const u32 value = ring[head];
        head = (head + 1) % CAPACITY;
        --depth;
        WakeConditionVariable(&not_full);
        LeaveCriticalSection(&queue_lock);
        if (value == ~0u) return 0;
        EnterCriticalSection(&queue_lock);
        ++popped;
        popped_sum += value;
        popped_xor ^= (u64)value * 0x9e3779b97f4a7c15ull;
        LeaveCriticalSection(&queue_lock);
    }
}

static void bounded_queue(void) {
    InitializeCriticalSection(&queue_lock);
    InitializeConditionVariable(&not_full);
    InitializeConditionVariable(&not_empty);
    u64 consumers[2], producers[3];
    for (u32 i = 0; i < 2; ++i) consumers[i] = CreateThread(0, 0, consumer, 0, 0, 0);
    for (u64 i = 0; i < 3; ++i) producers[i] = CreateThread(0, 0, producer, (void *)(i + 1), 0, 0);
    for (u32 i = 0; i < 3; ++i) expect_true(join(producers[i]) == 0);
    for (u32 i = 0; i < 2; ++i) push(~0u);
    for (u32 i = 0; i < 2; ++i) expect_true(join(consumers[i]) == 0);
    DeleteCriticalSection(&queue_lock);
    emit(popped);
    emit(popped_sum);
    emit(popped_xor);
    expect_true(max_depth >= 1 && max_depth <= CAPACITY);
}

// 2. A read, yield, write counter with and without a mutex.
static u64 counter_mutex;
static volatile u32 counter;

static u32 incrementer(void *parameter) {
    for (u32 i = 0; i < 50; ++i) {
        if (parameter) expect_true(WaitForSingleObject(counter_mutex, INFINITE) == WAIT_OBJECT_0);
        const u32 seen = counter;
        SwitchToThread();
        counter = seen + 1;
        if (parameter) expect_true(ReleaseMutex(counter_mutex));
    }
    return 0;
}

static u32 count_with(int locked) {
    u64 threads[4];
    counter = 0;
    for (u32 i = 0; i < 4; ++i)
        threads[i] = CreateThread(0, 0, incrementer, (void *)(u64)locked, 0, 0);
    for (u32 i = 0; i < 4; ++i) expect_true(join(threads[i]) == 0);
    return counter;
}

static u32 abandon(void *parameter) {
    (void)parameter;
    expect_true(WaitForSingleObject(counter_mutex, INFINITE) == WAIT_OBJECT_0);
    return 0;
}

static void mutexes(void) {
    counter_mutex = CreateMutexW(0, 0, 0);
    emit(count_with(1));
    // Without the mutex the same yields lose updates. This shows the threads
    // really interleave, so the locked total means something.
    expect_true(count_with(0) < 200);
    expect_true(join(CreateThread(0, 0, abandon, 0, 0, 0)) == 0);
    emit(WaitForSingleObject(counter_mutex, 1000));
    expect_true(ReleaseMutex(counter_mutex));
    expect_true(CloseHandle(counter_mutex));
}

// 3. A semaphore admits two of six threads at a time.
static u64 gate;
static volatile u32 inside, most_inside, admitted;

static u32 limited(void *parameter) {
    (void)parameter;
    expect_true(WaitForSingleObject(gate, INFINITE) == WAIT_OBJECT_0);
    const u32 now = __atomic_add_fetch(&inside, 1, __ATOMIC_SEQ_CST);
    if (now > most_inside) most_inside = now;
    ++admitted;
    Sleep(5);
    __atomic_sub_fetch(&inside, 1, __ATOMIC_SEQ_CST);
    expect_true(ReleaseSemaphore(gate, 1, 0));
    return 0;
}

static void semaphores(void) {
    gate = CreateSemaphoreW(0, 2, 2, 0);
    u64 threads[6];
    for (u32 i = 0; i < 6; ++i) threads[i] = CreateThread(0, 0, limited, 0, 0, 0);
    for (u32 i = 0; i < 6; ++i) expect_true(join(threads[i]) == 0);
    expect_true(CloseHandle(gate));
    emit(admitted);
    emit(most_inside);
}

// 4. Manual reset releases every waiter; auto reset releases one per set.
static u64 broadcast, ticket;
static volatile u32 released, ticketed;

static u32 waiter(void *parameter) {
    (void)parameter;
    expect_true(WaitForSingleObject(broadcast, INFINITE) == WAIT_OBJECT_0);
    __atomic_add_fetch(&released, 1, __ATOMIC_SEQ_CST);
    expect_true(WaitForSingleObject(ticket, INFINITE) == WAIT_OBJECT_0);
    __atomic_add_fetch(&ticketed, 1, __ATOMIC_SEQ_CST);
    return 0;
}

static void events(void) {
    broadcast = CreateEventW(0, 1, 0, 0);
    ticket = CreateEventW(0, 0, 0, 0);
    u64 threads[4];
    for (u32 i = 0; i < 4; ++i) threads[i] = CreateThread(0, 0, waiter, 0, 0, 0);
    Sleep(5);
    expect_true(released == 0);
    SetEvent(broadcast);
    Sleep(5);
    emit(released);
    SetEvent(ticket);
    Sleep(5);
    emit(ticketed);
    for (u32 i = 0; i < 3; ++i) {
        SetEvent(ticket);
        Sleep(5);
    }
    for (u32 i = 0; i < 4; ++i) expect_true(join(threads[i]) == 0);
    emit(ticketed);
    expect_true(CloseHandle(broadcast) && CloseHandle(ticket));
}

// 5. Thread-local and fiber-local storage.
static u32 tls_index, fls_index;
static volatile u32 fls_calls;
static volatile u64 fls_sum;

static void fls_retired(void *value) {
    __atomic_add_fetch(&fls_calls, 1, __ATOMIC_SEQ_CST);
    __atomic_add_fetch(&fls_sum, (u64)value, __ATOMIC_SEQ_CST);
}

static u32 local_user(void *parameter) {
    expect_true(TlsGetValue(tls_index) == 0);
    TlsSetValue(tls_index, parameter);
    FlsSetValue(fls_index, parameter);
    for (u32 i = 0; i < 5; ++i) {
        SwitchToThread();
        expect_true(TlsGetValue(tls_index) == parameter);
    }
    return 0;
}

static u32 fresh_slot(void *parameter) {
    expect_true(TlsGetValue((u32)(u64)parameter) == 0);
    return 0;
}

static void locals(void) {
    tls_index = TlsAlloc();
    fls_index = FlsAlloc(fls_retired);
    TlsSetValue(tls_index, (void *)0x7777);
    u64 threads[4];
    for (u64 i = 0; i < 4; ++i)
        threads[i] = CreateThread(0, 0, local_user, (void *)(i + 11), 0, 0);
    for (u32 i = 0; i < 4; ++i) expect_true(join(threads[i]) == 0);
    emit(fls_calls);
    emit(fls_sum);
    emit((u64)TlsGetValue(tls_index));
    expect_true(TlsFree(tls_index) && FlsFree(fls_index));
    // A reallocated slot holds no value left over from before.
    const u32 again = TlsAlloc();
    expect_true(join(CreateThread(0, 0, fresh_slot, (void *)(u64)again, 0, 0)) == 0);
    expect_true(TlsGetValue(again) == 0 && TlsFree(again));
}

// 6. WaitOnAddress, woken by address.
static volatile u32 address_value;
static volatile u32 address_woken;

static u32 address_waiter(void *parameter) {
    (void)parameter;
    u32 compare = 0;
    while (address_value == 0) WaitOnAddress(&address_value, &compare, 4, INFINITE);
    __atomic_add_fetch(&address_woken, 1, __ATOMIC_SEQ_CST);
    return 0;
}

static void addresses(void) {
    u64 threads[3];
    for (u32 i = 0; i < 3; ++i) threads[i] = CreateThread(0, 0, address_waiter, 0, 0, 0);
    Sleep(5);
    expect_true(address_woken == 0);
    address_value = 9;
    WakeByAddressAll((void *)&address_value);
    for (u32 i = 0; i < 3; ++i) expect_true(join(threads[i]) == 0);
    emit(address_woken);
}

// 7. Handles created by one thread and closed by another.
static u64 shared_from_worker, shared_from_main;

static u32 exchange(void *parameter) {
    (void)parameter;
    shared_from_worker = CreateEventW(0, 1, 0, 0);
    expect_true(SetEvent(shared_from_worker));
    expect_true(CloseHandle(shared_from_main));
    return 0;
}

static void ownership(void) {
    const u64 semaphore = CreateSemaphoreW(0, 1, 1, 0);
    expect_true(DuplicateHandle(GetCurrentProcess(), semaphore, GetCurrentProcess(),
                                &shared_from_main, 0, 0, 2));
    expect_true(join(CreateThread(0, 0, exchange, 0, 0, 0)) == 0);
    // The duplicate was closed by the worker; the original still works.
    emit(WaitForSingleObject(semaphore, 0));
    emit(WaitForSingleObject(shared_from_worker, 0));
    expect_true(CloseHandle(semaphore) && CloseHandle(shared_from_worker));
    emit(WaitForSingleObject(semaphore, 0)); // WAIT_FAILED
    emit(GetLastError());                    // ERROR_INVALID_HANDLE
}

// 8. Task-queue work, completion, cancellation by termination.
static volatile u32 ran, canceled, terminated, pooled;

static void work(void *context, _Bool is_canceled) {
    if (is_canceled) {
        ++canceled;
    } else {
        ran += (u32)(u64)context;
    }
}
static void on_terminated(void *context) {
    (void)context;
    ++terminated;
}
static void pool_work(void *context, _Bool is_canceled) {
    (void)context;
    if (!is_canceled) __atomic_add_fetch(&pooled, 1, __ATOMIC_SEQ_CST);
}

static void tasks(void) {
    expect_true(XGameRuntimeInitialize() == 0);
    void *queue = 0;
    expect_true(XTaskQueueCreate(0, 0, &queue) == 0);
    for (u64 i = 1; i <= 3; ++i)
        expect_true(XTaskQueueSubmitCallback(queue, 0, (void *)i, work) == 0);
    expect_true(XTaskQueueDispatch(queue, 0, 0));
    expect_true(XTaskQueueDispatch(queue, 0, 0));
    expect_true(XTaskQueueTerminate(queue, 0, 0, on_terminated) == 0);
    emit(XTaskQueueSubmitCallback(queue, 0, 0, work) == (int)0x80004004); // E_ABORT
    while (XTaskQueueDispatch(queue, 0, 0)) {}
    while (XTaskQueueDispatch(queue, 1, 0)) {}
    emit(ran);
    emit(canceled);
    emit(terminated);
    XTaskQueueCloseHandle(queue);
    const u32 before = ran + canceled + terminated;
    Sleep(5);
    expect_true(ran + canceled + terminated == before);

    // ThreadPool work runs on runtime-owned guest threads.
    void *pool = 0;
    expect_true(XTaskQueueCreate(1, 0, &pool) == 0);
    for (u32 i = 0; i < 4; ++i)
        expect_true(XTaskQueueSubmitCallback(pool, 0, 0, pool_work) == 0);
    for (u32 i = 0; i < 100 && pooled < 4; ++i) Sleep(1);
    emit(pooled);
    expect_true(XTaskQueueTerminate(pool, 0, 0, 0) == 0);
    while (XTaskQueueDispatch(pool, 1, 0)) {}
    XTaskQueueCloseHandle(pool);
    XGameRuntimeUninitialize();
}

#ifdef DEADLOCK
static struct critical_section left, right;
static u32 crossed(void *parameter) {
    struct critical_section *first = parameter ? &left : &right;
    struct critical_section *second = parameter ? &right : &left;
    EnterCriticalSection(first);
    SwitchToThread();
    EnterCriticalSection(second);
    return 0;
}
static void run(void) {
    InitializeCriticalSection(&left);
    InitializeCriticalSection(&right);
    const u64 one = CreateThread(0, 0, crossed, (void *)1, 0, 0);
    const u64 two = CreateThread(0, 0, crossed, 0, 0, 0);
    join(one);
    join(two);
}
#else
static void run(void) {
    bounded_queue();
    mutexes();
    semaphores();
    events();
    locals();
    addresses();
    ownership();
    tasks();
}
#endif

void entry(void) {
    run();
    emit(errors);
    static const u16 path[] = {'C', ':', '\\', 'v', '3', '.', 'b', 'i', 'n', 0};
    const u64 file = CreateFileW(path, 0x40000000u, 0, 0, 2, 0, 0);
    u32 written = 0;
    if (file == ~0ull || !WriteFile(file, report, report_count * 8, &written, 0) ||
        !CloseHandle(file)) {
        ExitProcess(2);
    }
    ExitProcess(errors != 0);
}
