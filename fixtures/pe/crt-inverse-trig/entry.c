// SPDX-License-Identifier: GPL-3.0-or-later

typedef unsigned int u32;
typedef unsigned long long Handle;
typedef union { u32 bits; float value; } Float;

_Static_assert(sizeof(u32) == 4 && sizeof(float) == 4, "Win64 binary32 width");

__declspec(dllimport) float acosf(float);
__declspec(dllimport) float asinf(float);
__declspec(dllimport) int *_errno(void);
__declspec(dllimport) Handle CreateThread(void *, unsigned long long, u32 (*)(void *), void *, u32, u32 *);
__declspec(dllimport) u32 WaitForSingleObject(Handle, u32);
__declspec(dllimport) int GetExitCodeThread(Handle, u32 *);
__declspec(dllimport) int CloseHandle(Handle);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
int _fltused;

static int near(u32 result, u32 expected) {
    return result >= expected - 1 && result <= expected + 1;
}

#define BITS_OF(call, input) ((Float){.value = call(((Float){.bits = (input)}).value)}.bits)
#define CHECK(expr) do { if (!(expr)) ExitProcess(__LINE__); } while (0)
#define DEFAULT_NAN 0xffc00000u
#define EDOM 33
#define WAIT_OBJECT_0 0
#define INFINITE 0xffffffffu
#define DOMAIN(call, input) do { \
    *error = 7; \
    CHECK(BITS_OF(call, input) == DEFAULT_NAN); \
    CHECK(*error == EDOM); \
} while (0)

static u32 errno_worker(void *parent_error) {
    int *error = _errno();
    if (error == parent_error || *error != 0) return __LINE__;
    *error = 19;
    if (BITS_OF(acosf, 0x3f800001u) != DEFAULT_NAN || *error != EDOM) return __LINE__;
    *error = 23;
    if (BITS_OF(asinf, 0xbf800001u) != DEFAULT_NAN || *error != EDOM) return __LINE__;
    return 0;
}

void entry(void) {
    int *error = _errno();
    *error = 7;

    CHECK(BITS_OF(asinf, 0x00000000u) == 0x00000000u);
    CHECK(BITS_OF(asinf, 0x80000000u) == 0x80000000u);
    // In this tiny range asin(x) rounds back to the original binary32 value.
    CHECK(BITS_OF(asinf, 0x00000001u) == 0x00000001u);
    CHECK(BITS_OF(asinf, 0x80000001u) == 0x80000001u);
    CHECK(BITS_OF(asinf, 0x007fffffu) == 0x007fffffu);
    CHECK(BITS_OF(asinf, 0x807fffffu) == 0x807fffffu);
    // Binary32 encodings of ±pi/6 and ±pi/2.
    CHECK(near(BITS_OF(asinf, 0x3f000000u), 0x3f060a92u));
    CHECK(near(BITS_OF(asinf, 0xbf000000u), 0xbf060a92u));
    CHECK(near(BITS_OF(asinf, 0x3f800000u), 0x3fc90fdbu));
    CHECK(near(BITS_OF(asinf, 0xbf800000u), 0xbfc90fdbu));
    CHECK(*error == 7);

    // Binary32 encodings of pi/2, pi/3, 2*pi/3 and pi.
    CHECK(near(BITS_OF(acosf, 0x00000000u), 0x3fc90fdbu));
    CHECK(near(BITS_OF(acosf, 0x80000000u), 0x3fc90fdbu));
    CHECK(near(BITS_OF(acosf, 0x3f000000u), 0x3f860a92u));
    CHECK(near(BITS_OF(acosf, 0xbf000000u), 0x40060a92u));
    CHECK(BITS_OF(acosf, 0x3f800000u) == 0x00000000u);
    CHECK(near(BITS_OF(acosf, 0xbf800000u), 0x40490fdbu));
    CHECK(*error == 7);

    // Xenora preserves NaN sign and payload and quiets signaling inputs.
    CHECK(BITS_OF(asinf, 0xffc01234u) == 0xffc01234u);
    CHECK(BITS_OF(acosf, 0x7fc05678u) == 0x7fc05678u);
    CHECK(*error == 7);
    CHECK(BITS_OF(asinf, 0xff801234u) == 0xffc01234u);
    CHECK(*error == 7);
    CHECK(BITS_OF(acosf, 0x7f805678u) == 0x7fc05678u);
    CHECK(*error == 7);

    DOMAIN(asinf, 0x3f800001u);
    DOMAIN(asinf, 0xbf800001u);
    DOMAIN(asinf, 0x7f800000u);
    DOMAIN(asinf, 0xff800000u);
    DOMAIN(acosf, 0x3f800001u);
    DOMAIN(acosf, 0xbf800001u);
    DOMAIN(acosf, 0x7f800000u);
    DOMAIN(acosf, 0xff800000u);

    *error = 41;
    Handle worker = CreateThread(0, 0, errno_worker, error, 0, 0);
    CHECK(worker != 0);
    CHECK(WaitForSingleObject(worker, INFINITE) == WAIT_OBJECT_0);
    u32 worker_status;
    CHECK(GetExitCodeThread(worker, &worker_status));
    CHECK(CloseHandle(worker));
    if (worker_status != 0) ExitProcess(worker_status);
    CHECK(*error == 41);
    ExitProcess(0);
}
