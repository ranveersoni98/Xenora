// SPDX-License-Identifier: GPL-3.0-or-later
// Original relay DLL for cross-image Microsoft x64 EH3 unwinding.

extern "C" __declspec(dllimport) void ThrowScalar(int);
extern "C" __declspec(dllimport) void ThrowLockedScalar(int);

static volatile int relay_sink;

extern "C" __declspec(dllexport) __declspec(noinline) void RelayScalar(int value) {
    ThrowScalar(value);
    relay_sink += value;
}

extern "C" __declspec(dllexport) __declspec(noinline) void RelayLockedScalar(int value) {
    ThrowLockedScalar(value);
    relay_sink += value;
}
