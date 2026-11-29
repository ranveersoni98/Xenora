// SPDX-License-Identifier: GPL-3.0-or-later
// Original consumer DLL: writes through and deletes an output stream that a
// different module constructed.
#include "ostream.hpp"

extern "C" u32 XenoraUseOstream(std::ostream* stream) {
    if (&stream->write("dll", 3) != stream || &stream->flush() != stream) {
        return 1;
    }
    return reinterpret_cast<Mirror*>(stream)->state;
}

extern "C" void XenoraDeleteOstream(std::ostream* stream) {
    delete stream;
}
