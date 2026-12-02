// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
using u32 = unsigned int;
using i32 = int;
using u16 = unsigned short;
using u8 = unsigned char;
using Handle = unsigned long long;
using HString = void*;
static_assert(sizeof(wchar_t) == 2);
struct Guid { u32 a; u16 b, c; u8 d[8]; };
static_assert(sizeof(Guid) == 16);
constexpr Guid unknown_iid{0, 0, 0, {0xc0, 0, 0, 0, 0, 0, 0, 0x46}};
constexpr Guid factory_iid{1, 0, 0, {0xc0, 0, 0, 0, 0, 0, 0, 0x46}};
constexpr Guid unsupported_iid{2, 0, 0, {}};
constexpr i32 no_interface = static_cast<i32>(0x80004002u);
constexpr i32 not_initialized = static_cast<i32>(0x800401f0u);
constexpr i32 changed_mode = static_cast<i32>(0x80010106u);
constexpr i32 class_not_registered = static_cast<i32>(0x80040154u);

struct Unknown {
    virtual i32 QueryInterface(const Guid*, void**) = 0;
    virtual u32 AddRef() = 0;
    virtual u32 Release() = 0;
};
struct Factory : Unknown {
    virtual i32 CreateInstance(Unknown*, const Guid*, void**) = 0;
    virtual i32 LockServer(i32) = 0;
};
struct MultiQuery { const Guid* iid; Unknown* object; i32 result; };
static_assert(sizeof(MultiQuery) == 24);
struct Inspectable : Unknown {
    virtual i32 GetIids(u32*, Guid**) = 0;
    virtual i32 GetRuntimeClassName(HString*) = 0;
    virtual i32 GetTrustLevel(i32*) = 0;
};
struct ActivationFactory : Inspectable {
    virtual i32 ActivateInstance(Inspectable**) = 0;
};
extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) i32 CoInitializeEx(void*, u32);
__declspec(dllimport) void CoUninitialize();
__declspec(dllimport) i32 CoCreateInstance(const Guid*, Unknown*, u32, const Guid*, void**);
__declspec(dllimport) i32 CoGetClassObject(const Guid*, u32, void*, const Guid*, void**);
__declspec(dllimport) i32 CoCreateInstanceEx(const Guid*, Unknown*, u32, void*, u32, MultiQuery*);
__declspec(dllimport) void CoTaskMemFree(void*);
__declspec(dllimport) i32 DllCanUnloadNow();
__declspec(dllimport) Handle CreateThread(void*, Handle, u32 (*)(void*), void*, u32, u32*);
__declspec(dllimport) u32 WaitForSingleObject(Handle, u32);
__declspec(dllimport) i32 GetExitCodeThread(Handle, u32*);
__declspec(dllimport) i32 CloseHandle(Handle);
}
#define CHECK(code, condition) do { if (!(condition)) ExitProcess(code); } while (0)
