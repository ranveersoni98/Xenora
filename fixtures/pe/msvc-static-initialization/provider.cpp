// SPDX-License-Identifier: GPL-3.0-or-later

// The DLL carries its own static TLS template: every thread must read the
// initialized value from its independent copy.
static thread_local volatile unsigned int dll_value = 7;

extern "C" __declspec(dllexport) unsigned int read_provider_tls() {
    return dll_value;
}

extern "C" __declspec(dllexport) void write_provider_tls(unsigned int value) {
    dll_value = value;
}
