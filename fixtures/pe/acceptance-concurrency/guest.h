// SPDX-License-Identifier: GPL-3.0-or-later
//
// Imports and shared helpers of the original V3 concurrency guest.

#ifndef XENORA_ACCEPTANCE_CONCURRENCY_H
#define XENORA_ACCEPTANCE_CONCURRENCY_H

typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;

#define IMPORT __declspec(dllimport)

struct critical_section {
    u64 opaque[5];
};
struct condition {
    u64 opaque;
};

IMPORT u64 CreateThread(void *security, u64 stack, u32 (*entry)(void *), void *parameter,
                        u32 flags, u32 *id);
IMPORT u32 WaitForSingleObject(u64 handle, u32 milliseconds);
IMPORT int GetExitCodeThread(u64 thread, u32 *status);
IMPORT u64 CreateEventW(void *security, int manual_reset, int initial, const u16 *name);
IMPORT int SetEvent(u64 event);
IMPORT u64 CreateMutexW(void *security, int owned, const u16 *name);
IMPORT int ReleaseMutex(u64 mutex);
IMPORT u64 CreateSemaphoreW(void *security, int initial, int maximum, const u16 *name);
IMPORT int ReleaseSemaphore(u64 semaphore, int count, int *previous);
IMPORT int DuplicateHandle(u64 source_process, u64 source, u64 target_process, u64 *target,
                           u32 access, int inherit, u32 options);
IMPORT u64 GetCurrentProcess(void);
IMPORT int CloseHandle(u64 handle);
IMPORT u32 GetLastError(void);
IMPORT void Sleep(u32 milliseconds);
IMPORT int SwitchToThread(void);
IMPORT void InitializeCriticalSection(struct critical_section *section);
IMPORT void EnterCriticalSection(struct critical_section *section);
IMPORT void LeaveCriticalSection(struct critical_section *section);
IMPORT void DeleteCriticalSection(struct critical_section *section);
IMPORT void InitializeConditionVariable(struct condition *condition);
IMPORT int SleepConditionVariableCS(struct condition *condition, struct critical_section *section,
                                    u32 milliseconds);
IMPORT void WakeConditionVariable(struct condition *condition);
IMPORT void WakeAllConditionVariable(struct condition *condition);
IMPORT u32 TlsAlloc(void);
IMPORT int TlsSetValue(u32 index, void *value);
IMPORT void *TlsGetValue(u32 index);
IMPORT int TlsFree(u32 index);
IMPORT u32 FlsAlloc(void (*callback)(void *));
IMPORT int FlsSetValue(u32 index, void *value);
IMPORT int FlsFree(u32 index);
IMPORT u64 CreateFileW(const u16 *path, u32 access, u32 share, void *security, u32 disposition,
                       u32 flags, u64 template_file);
IMPORT int WriteFile(u64 file, const void *bytes, u32 size, u32 *written, void *overlapped);
IMPORT __declspec(noreturn) void ExitProcess(u32 status);

// api-ms-win-core-synch-l1-2-0.dll
IMPORT int WaitOnAddress(volatile void *address, const void *compare, u64 width, u32 milliseconds);
IMPORT void WakeByAddressAll(void *address);

// xgameruntime.dll
IMPORT int XGameRuntimeInitialize(void);
IMPORT void XGameRuntimeUninitialize(void);
IMPORT int XTaskQueueCreate(u32 work_mode, u32 completion_mode, void **queue);
IMPORT int XTaskQueueSubmitCallback(void *queue, u32 port, void *context,
                                    void (*callback)(void *, _Bool canceled));
IMPORT _Bool XTaskQueueDispatch(void *queue, u32 port, u32 milliseconds);
IMPORT int XTaskQueueTerminate(void *queue, _Bool wait, void *context, void (*callback)(void *));
IMPORT void XTaskQueueCloseHandle(void *queue);

#define INFINITE 0xffffffffu
#define WAIT_OBJECT_0 0u
#define WAIT_ABANDONED 0x80u

// Wait for a thread to end, check that it returned zero and close it.
static inline u32 join(u64 thread) {
    u32 status = 1;
    if (WaitForSingleObject(thread, INFINITE) != WAIT_OBJECT_0) return 1;
    if (!GetExitCodeThread(thread, &status)) return 1;
    if (!CloseHandle(thread)) return 1;
    return status;
}

#endif
