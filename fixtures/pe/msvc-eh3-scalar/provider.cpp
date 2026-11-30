// SPDX-License-Identifier: GPL-3.0-or-later
// Original provider for Microsoft x64 EH3 scalar throws.

namespace std {
class __declspec(dllimport) _Lockit {
public:
    explicit _Lockit(int) noexcept;
    ~_Lockit() noexcept;

private:
    int _Locktype;
};
static_assert(sizeof(_Lockit) == 4, "four-byte guard");
} // namespace std

extern "C" __declspec(dllexport) __declspec(noinline) void ThrowScalar(int value) {
    throw value;
}

extern "C" __declspec(dllexport) __declspec(noinline) void ThrowLockedScalar(int value) {
    std::_Lockit guard(2);
    throw value;
}
