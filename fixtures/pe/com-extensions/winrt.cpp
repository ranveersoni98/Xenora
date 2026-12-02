// SPDX-License-Identifier: GPL-3.0-or-later
#include "interfaces.h"
extern "C" {
__declspec(dllimport) i32 RoInitialize(u32);
__declspec(dllimport) void RoUninitialize();
__declspec(dllimport) i32 RoGetActivationFactory(HString, const Guid*, void**);
__declspec(dllimport) i32 RoActivateInstance(HString, Inspectable**);
__declspec(dllimport) i32 WindowsCreateString(const wchar_t*, u32, HString*);
__declspec(dllimport) i32 WindowsDuplicateString(HString, HString*);
__declspec(dllimport) i32 WindowsDeleteString(HString);
__declspec(dllimport) const wchar_t* WindowsGetStringRawBuffer(HString, u32*);
__declspec(dllimport) u32 WindowsGetStringLen(HString);
__declspec(dllimport) i32 WindowsIsStringEmpty(HString);
__declspec(dllimport) i32 WindowsCompareStringOrdinal(HString, HString, i32*);
}
constexpr i32 invalid_argument = static_cast<i32>(0x80070057u);
constexpr Guid inspectable_iid{0xaf86e2e0, 0xb12d, 0x4c6a, {0x9c, 0x5a, 0xd7, 0xaa, 0x65, 0x10, 0x1e, 0x90}};
constexpr Guid activation_iid{0x00000035, 0, 0, {0xc0, 0, 0, 0, 0, 0, 0, 0x46}};
constexpr wchar_t class_name[] = L"Xenora.Runtime.Object";
constexpr u32 class_length = sizeof(class_name) / sizeof(wchar_t) - 1;

static bool same_guid(const Guid& a, const Guid& b) {
    const auto* left = reinterpret_cast<const u8*>(&a);
    const auto* right = reinterpret_cast<const u8*>(&b);
    for (u32 index = 0; index < sizeof(Guid); ++index) {
        if (left[index] != right[index]) return false;
    }
    return true;
}

static u32 worker(void* argument) {
    Inspectable* object = nullptr;
    CHECK(34, RoActivateInstance(argument, &object) == not_initialized && !object);
    CHECK(35, RoInitialize(0) == 0);
    CHECK(36, CoInitializeEx(nullptr, 0) == changed_mode);
    CHECK(37, RoActivateInstance(argument, &object) == 0 && object);
    CHECK(38, object->Release() == 0);
    RoUninitialize();
    CHECK(39, RoActivateInstance(argument, &object) == not_initialized && !object);
    return 0;
}

static u32 shared_worker(void* argument) {
    auto* object = static_cast<Inspectable*>(argument);
    CHECK(48, RoInitialize(1) == 0);
    i32 trust = -1;
    CHECK(49, object->GetTrustLevel(&trust) == 0 && trust == 0);
    void* result = nullptr;
    CHECK(50, object->QueryInterface(&unknown_iid, &result) == 0 && result == object);
    CHECK(51, static_cast<Unknown*>(result)->Release() == 2);
    CHECK(52, object->Release() == 1);
    RoUninitialize();
    return 0;
}

struct TransferredObject {
    HString name;
    Inspectable* object;
};

static u32 creating_worker(void* argument) {
    auto* transfer = static_cast<TransferredObject*>(argument);
    CHECK(56, RoInitialize(1) == 0);
    CHECK(57, RoActivateInstance(transfer->name, &transfer->object) == 0 && transfer->object);
    // Transfer the activation reference to the still-initialized MTA member.
    RoUninitialize();
    return 0;
}

static u32 abandoning_sta(void* argument) {
    CHECK(58, RoInitialize(0) == 0);
    for (u32 i = 0; i < 256; ++i) {
        Inspectable* object = nullptr;
        CHECK(59, RoActivateInstance(argument, &object) == 0 && object);
    }
    // Deliberately retire without balancing the apartment or references. The
    // fixture runtime must reclaim this abandoned apartment's object storage.
    return 0;
}

extern "C" void entry() {
    HString name = nullptr, duplicate = nullptr;
    constexpr wchar_t embedded[] = {L'A', 0, L'B'};
    CHECK(42, WindowsCreateString(embedded, 3, nullptr) == invalid_argument);
    CHECK(1, WindowsCreateString(embedded, 3, &name) == 0 && name);
    CHECK(43, WindowsDuplicateString(name, nullptr) == invalid_argument);
    CHECK(2, WindowsDuplicateString(name, &duplicate) == 0 && duplicate);
    CHECK(3, WindowsDeleteString(name) == 0);
    u32 length = 0;
    const wchar_t* raw = WindowsGetStringRawBuffer(duplicate, &length);
    CHECK(4, length == 3 && WindowsGetStringLen(duplicate) == 3 && raw);
    CHECK(5, raw[0] == L'A' && raw[1] == 0 && raw[2] == L'B' && raw[3] == 0);
    CHECK(6, WindowsIsStringEmpty(duplicate) == 0);
    CHECK(7, WindowsCreateString(nullptr, 0, &name) == 0 && !name);
    CHECK(8, WindowsIsStringEmpty(name) && WindowsGetStringLen(name) == 0);
    raw = WindowsGetStringRawBuffer(name, &length);
    CHECK(68, raw && length == 0 && raw[0] == 0);
    i32 comparison = 0;
    CHECK(44, WindowsCompareStringOrdinal(duplicate, name, nullptr) == invalid_argument);
    CHECK(9, WindowsCompareStringOrdinal(duplicate, name, &comparison) == 0 && comparison > 0);
    CHECK(10, WindowsDeleteString(duplicate) == 0);
    CHECK(11, WindowsDeleteString(name) == 0);
    CHECK(12, WindowsCreateString(class_name, class_length, &name) == 0 && name);
    Inspectable* object = nullptr;
    CHECK(13, RoActivateInstance(name, &object) == not_initialized && !object);
    CHECK(14, RoInitialize(1) == 0);
    CHECK(45, RoInitialize(1) == 1);
    CHECK(15, RoInitialize(0) == changed_mode);
    void* result = nullptr;
    constexpr wchar_t absent[] = L"Xenora.Runtime.Absent";
    CHECK(69, WindowsCreateString(absent, sizeof(absent) / sizeof(wchar_t) - 1, &duplicate) == 0);
    CHECK(70, RoActivateInstance(duplicate, &object) == class_not_registered && !object);
    CHECK(71, WindowsDeleteString(duplicate) == 0);
    CHECK(72, RoGetActivationFactory(name, &unsupported_iid, &result) == no_interface && !result);
    CHECK(16, RoGetActivationFactory(name, &activation_iid, &result) == 0 && result);
    auto* factory = static_cast<ActivationFactory*>(result);
    CHECK(17, factory->QueryInterface(&inspectable_iid, &result) == 0 && result == factory);
    CHECK(18, static_cast<Inspectable*>(result)->Release() == 1);
    u32 count = 0;
    Guid* iids = nullptr;
    CHECK(19, factory->GetIids(&count, &iids) == 0 && count == 1 && iids);
    CHECK(20, same_guid(*iids, activation_iid));
    CoTaskMemFree(iids);
    CHECK(21, factory->ActivateInstance(&object) == 0 && object);
    CHECK(22, object->QueryInterface(&unknown_iid, &result) == 0 && result == object);
    CHECK(23, static_cast<Unknown*>(result)->Release() == 1);
    CHECK(24, object->GetRuntimeClassName(&duplicate) == 0 && duplicate);
    CHECK(25, WindowsCompareStringOrdinal(name, duplicate, &comparison) == 0 && comparison == 0);
    CHECK(26, WindowsDeleteString(duplicate) == 0);
    i32 trust = -1;
    CHECK(27, object->GetTrustLevel(&trust) == 0 && trust == 0);
    CHECK(28, object->QueryInterface(&activation_iid, &result) == no_interface && !result);
    CHECK(29, object->Release() == 0 && factory->Release() == 0);
    Handle thread = CreateThread(nullptr, 0, worker, name, 0, nullptr);
    CHECK(40, thread && WaitForSingleObject(thread, ~0u) == 0);
    u32 status = ~0u;
    CHECK(41, GetExitCodeThread(thread, &status) && status == 0 && CloseHandle(thread));
    CHECK(30, RoActivateInstance(name, &object) == 0 && object);
    CHECK(53, object->AddRef() == 2);
    thread = CreateThread(nullptr, 0, shared_worker, object, 0, nullptr);
    CHECK(54, thread && WaitForSingleObject(thread, ~0u) == 0);
    CHECK(55, GetExitCodeThread(thread, &status) && status == 0 && CloseHandle(thread));
    CHECK(31, object->Release() == 0);
    TransferredObject transfer{name, nullptr};
    thread = CreateThread(nullptr, 0, creating_worker, &transfer, 0, nullptr);
    CHECK(60, thread && WaitForSingleObject(thread, ~0u) == 0);
    CHECK(61, GetExitCodeThread(thread, &status) && status == 0 && CloseHandle(thread));
    CHECK(62, transfer.object && transfer.object->GetTrustLevel(&trust) == 0 && trust == 0);
    CHECK(63, transfer.object->Release() == 0);
    thread = CreateThread(nullptr, 0, abandoning_sta, name, 0, nullptr);
    CHECK(64, thread && WaitForSingleObject(thread, ~0u) == 0);
    CHECK(65, GetExitCodeThread(thread, &status) && status == 0 && CloseHandle(thread));
    // Without retirement cleanup the full object table would refuse activation.
    CHECK(66, RoActivateInstance(name, &object) == 0 && object);
    CHECK(67, object->Release() == 0);
    RoUninitialize();
    CHECK(46, RoActivateInstance(name, &object) == 0 && object);
    CHECK(47, object->Release() == 0);
    RoUninitialize();
    CHECK(32, RoActivateInstance(name, &object) == not_initialized && !object);
    // A COM-only member can keep the process MTA generation alive while the
    // WinRT-activated object is transferred from a departing RoInitialize member.
    CHECK(73, CoInitializeEx(nullptr, 0) == 0);
    transfer.object = nullptr;
    thread = CreateThread(nullptr, 0, creating_worker, &transfer, 0, nullptr);
    CHECK(74, thread && WaitForSingleObject(thread, ~0u) == 0);
    CHECK(75, GetExitCodeThread(thread, &status) && status == 0 && CloseHandle(thread));
    CHECK(76, RoActivateInstance(name, &object) == not_initialized && !object);
    // The model preserves the underlying COM HRESULT for the mixed API sequence.
    CHECK(77, RoInitialize(1) == 1);
    CHECK(78, transfer.object && transfer.object->GetTrustLevel(&trust) == 0 && trust == 0);
    CHECK(79, transfer.object->Release() == 0);
    RoUninitialize();
    CoUninitialize();
    CHECK(33, WindowsDeleteString(name) == 0);
    ExitProcess(0);
}
