// SPDX-License-Identifier: GPL-3.0-or-later
// Original package entry: one DLL constructs, another writes and deletes.
// Exit status 0 means the stream crossed both module boundaries intact.
#include "ostream.hpp"

extern "C" {
__declspec(dllimport) std::ostream* XenoraMakeOstream(Streambuf* buffer);
__declspec(dllimport) u32 XenoraUseOstream(std::ostream* stream);
__declspec(dllimport) void XenoraDeleteOstream(std::ostream* stream);
}

extern "C" void entry() {
    void* table[15];
    Buffer buffer;
    init_buffer(&buffer, table);
    std::ostream* stream = XenoraMakeOstream(reinterpret_cast<Streambuf*>(&buffer));
    if (stream == nullptr || !heap_live(reinterpret_cast<u64>(stream))) {
        ExitProcess(1);
    }
    Mirror* fields = reinterpret_cast<Mirror*>(stream);
    u64 locale = fields->locale;
    if (fields->streambuf != reinterpret_cast<u64>(&buffer) || !heap_live(locale)) {
        ExitProcess(2);
    }
    if (XenoraUseOstream(stream) != 0) {
        ExitProcess(3);
    }
    if (buffer.bytes[0] != 'd' || buffer.bytes[1] != 'l' || buffer.bytes[2] != 'l' ||
        buffer.writes != 1 || buffer.syncs != 1) {
        ExitProcess(4);
    }
    u64 storage = reinterpret_cast<u64>(stream);
    XenoraDeleteOstream(stream);
    if (heap_live(locale) || heap_live(storage)) {
        ExitProcess(5);
    }
    ExitProcess(0);
}
