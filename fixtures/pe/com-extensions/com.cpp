// SPDX-License-Identifier: GPL-3.0-or-later
#include "interfaces.h"
constexpr Guid legacy_class{0x58713751, 0x7490, 0x414e, {0xa0, 0x58, 0x63, 0x6f, 0x6d, 0, 0, 1}};
constexpr Guid value_class{0x58713751, 0x7490, 0x414e, {0xa0, 0x58, 0x63, 0x6f, 0x6d, 0, 0, 2}};
constexpr Guid value_iid{0x58713752, 0x7490, 0x414e, {0xa0, 0x58, 0x63, 0x6f, 0x6d, 0, 0, 2}};
constexpr Guid absent_class{0x58713751, 0x7490, 0x414e, {0xa0, 0x58, 0x63, 0x6f, 0x6d, 0, 0, 3}};
constexpr i32 wrong_thread = static_cast<i32>(0x8001010eu);
struct Value : Unknown { virtual i32 GetValue(u32*) = 0; };

static u32 worker(void*) {
    void* result = nullptr;
    CHECK(20, CoCreateInstance(&value_class, nullptr, 1, &value_iid, &result) == not_initialized);
    CHECK(21, CoInitializeEx(nullptr, 0) == 0);
    CHECK(22, CoInitializeEx(nullptr, 2) == changed_mode);
    CHECK(23, CoCreateInstance(&value_class, nullptr, 1, &value_iid, &result) == 0 && result);
    auto* value = static_cast<Value*>(result);
    u32 actual = 0;
    CHECK(24, value->GetValue(&actual) == 0 && actual == 42);
    CHECK(25, value->Release() == 0);
    CoUninitialize();
    return 0;
}

// The synthetic Value interface has immutable state and host-dispatched methods.
// Transfer one retained reference between threads in the same MTA.
static u32 shared_worker(void* argument) {
    auto* value = static_cast<Value*>(argument);
    CHECK(30, CoInitializeEx(nullptr, 0) == 0);
    u32 actual = 0;
    CHECK(31, value->GetValue(&actual) == 0 && actual == 42);
    CHECK(32, value->AddRef() == 3 && value->Release() == 2);
    CHECK(33, value->Release() == 1);
    CoUninitialize();
    return 0;
}

static u32 wrong_apartment_worker(void* argument) {
    auto* value = static_cast<Value*>(argument);
    void* result = value;
    CHECK(46, value->QueryInterface(&unknown_iid, &result) == not_initialized && !result);
    CHECK(47, CoInitializeEx(nullptr, 2) == 0);
    result = value;
    CHECK(48, value->QueryInterface(&unknown_iid, &result) == wrong_thread && !result);
    u32 actual = 0;
    CHECK(49, value->GetValue(&actual) == wrong_thread);
    CoUninitialize();
    return 0;
}

static u32 abandoning_sta(void*) {
    CHECK(50, CoInitializeEx(nullptr, 2) == 0);
    for (u32 i = 0; i < 256; ++i) {
        void* result = nullptr;
        CHECK(51, CoCreateInstance(&value_class, nullptr, 1, &value_iid, &result) == 0 && result);
    }
    // Intentionally leave the apartment and its references unbalanced.
    return 0;
}

extern "C" void entry() {
    void* result = nullptr;
    CHECK(1, CoInitializeEx(nullptr, 2) == 0);
    CHECK(2, CoGetClassObject(&value_class, 1, nullptr, &factory_iid, &result) == 0 && result);
    auto* factory = static_cast<Factory*>(result);
    CHECK(3, factory->QueryInterface(&unknown_iid, &result) == 0 && result == factory);
    CHECK(4, static_cast<Unknown*>(result)->Release() == 1);
    CHECK(5, factory->AddRef() == 2 && factory->Release() == 1);
    CHECK(6, factory->QueryInterface(&unsupported_iid, &result) == no_interface && !result);
    CHECK(7, factory->CreateInstance(nullptr, &value_iid, &result) == 0 && result);
    auto* value = static_cast<Value*>(result);
    u32 actual = 0;
    CHECK(8, value->GetValue(&actual) == 0 && actual == 42);
    CHECK(9, value->QueryInterface(&unknown_iid, &result) == 0 && result == value);
    CHECK(10, static_cast<Unknown*>(result)->Release() == 1);
    CHECK(11, value->AddRef() == 2 && value->Release() == 1);
    CHECK(12, value->QueryInterface(&unsupported_iid, &result) == no_interface && !result);
    CHECK(13, value->Release() == 0);
#ifdef TEST_STALE
    // A previously saved function pointer is not needed to observe destruction:
    // the retired object storage must itself be inaccessible.
    const auto* volatile stale = *reinterpret_cast<void* const volatile*>(value);
    (void)stale;
    ExitProcess(99);
#endif
    CHECK(14, factory->Release() == 0 && DllCanUnloadNow() == 0);
    CHECK(15, CoCreateInstance(&legacy_class, nullptr, 1, &unknown_iid, &result) == 0 && result);
    auto* original = static_cast<Unknown*>(result);
    CHECK(16, original->QueryInterface(&value_iid, &result) == no_interface && !result);
    CHECK(17, original->Release() == 0);
    CHECK(18, CoCreateInstance(&absent_class, nullptr, 1, &unknown_iid, &result) == class_not_registered && !result);
    MultiQuery queries[] = {{&unknown_iid, nullptr, 0}, {&value_iid, nullptr, 0}, {&unsupported_iid, nullptr, 0}};
    CHECK(41, CoCreateInstanceEx(&value_class, nullptr, 1, nullptr, 3, queries) == 0x80012);
    CHECK(42, queries[0].result == 0 && queries[1].result == 0 && queries[0].object == queries[1].object);
    CHECK(43, queries[2].result == no_interface && !queries[2].object);
    CHECK(44, static_cast<Value*>(queries[1].object)->GetValue(&actual) == 0 && actual == 42);
    CHECK(45, queries[0].object->Release() == 1 && queries[1].object->Release() == 0);
    Handle thread = CreateThread(nullptr, 0, worker, nullptr, 0, nullptr);
    CHECK(19, thread && WaitForSingleObject(thread, ~0u) == 0);
    u32 status = ~0u;
    CHECK(26, GetExitCodeThread(thread, &status) && status == 0 && CloseHandle(thread));
    CHECK(27, CoCreateInstance(&value_class, nullptr, 1, &value_iid, &result) == 0 && result);
    CHECK(28, static_cast<Value*>(result)->Release() == 0);
    CoUninitialize();
    CHECK(29, CoCreateInstance(&value_class, nullptr, 1, &unknown_iid, &result) == not_initialized && !result);
    CHECK(34, CoInitializeEx(nullptr, 0) == 0);
    CHECK(35, CoCreateInstance(&value_class, nullptr, 1, &value_iid, &result) == 0 && result);
    value = static_cast<Value*>(result);
    thread = CreateThread(nullptr, 0, wrong_apartment_worker, value, 0, nullptr);
    CHECK(52, thread && WaitForSingleObject(thread, ~0u) == 0);
    CHECK(53, GetExitCodeThread(thread, &status) && status == 0 && CloseHandle(thread));
    CHECK(36, value->AddRef() == 2);
    thread = CreateThread(nullptr, 0, shared_worker, value, 0, nullptr);
    CHECK(37, thread && WaitForSingleObject(thread, ~0u) == 0);
    CHECK(38, GetExitCodeThread(thread, &status) && status == 0 && CloseHandle(thread));
    CHECK(39, value->GetValue(&actual) == 0 && actual == 42);
    CHECK(40, value->Release() == 0 && DllCanUnloadNow() == 0);
    thread = CreateThread(nullptr, 0, abandoning_sta, nullptr, 0, nullptr);
    CHECK(54, thread && WaitForSingleObject(thread, ~0u) == 0);
    CHECK(55, GetExitCodeThread(thread, &status) && status == 0 && CloseHandle(thread));
    CHECK(56, DllCanUnloadNow() == 0);
    CHECK(57, CoCreateInstance(&value_class, nullptr, 1, &value_iid, &result) == 0 && result);
    CHECK(58, static_cast<Value*>(result)->Release() == 0);
    CoUninitialize();
    ExitProcess(0);
}
