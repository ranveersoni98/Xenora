// SPDX-License-Identifier: GPL-3.0-or-later
// Original producer DLL: constructs a heap output stream with an ordinary
// new-expression and hands it to another module.
#include "ostream.hpp"

extern "C" std::ostream* XenoraMakeOstream(Streambuf* buffer) {
    return new std::ostream(buffer);
}
