// SPDX-License-Identifier: GPL-3.0-or-later
#include "ios.hpp"

inline void* operator new(u64, void* address) noexcept { return address; }
void operator delete(void*, void*) noexcept {}
void operator delete(void*, u64) noexcept {}

extern "C" u64 XenoraConsumerState(Probe* object) {
    if (object == nullptr || !object->good() || object->rdstate() != 0 || object->bad()) {
        return 1;
    }
    Mirror* fields = reinterpret_cast<Mirror*>(object);
    if (fields->standard != 0 || fields->exceptions != 0 || fields->flags != 0x0201 ||
        fields->precision != 6 || fields->width != 0 || fields->array != 0 ||
        fields->callbacks != 0 || fields->locale == 0 || fields->streambuf == 0 ||
        fields->tie != 0 || fields->fill != 0x20) {
        return 2;
    }
    return 0;
}

extern "C" u64 XenoraConsumerDestroy(Probe* object) {
    if (object == nullptr) {
        return 1;
    }
    reinterpret_cast<ProbeDerived*>(object)->~ProbeDerived();
    return 0;
}
