// SPDX-License-Identifier: GPL-3.0-or-later
// Provider DLL importing `_expand` through the CRT heap API set, proving the
// api-ms-win-crt-heap alias binds the same shared process heap service.
typedef unsigned int u32;
typedef unsigned long long u64;
extern __declspec(dllimport) void *_expand(void *, u64);

__declspec(dllexport) u64 XenoraExpandInDll(void *block, u64 size) {
    return _expand(block, size) == block ? 1 : 0;
}

int __stdcall DllMain(void *instance, u32 reason, void *reserved) {
    (void)instance;
    (void)reason;
    (void)reserved;
    return 1;
}
