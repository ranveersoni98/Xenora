// SPDX-License-Identifier: GPL-3.0-or-later
extern "C" {
__declspec(dllimport) int puts(const char *);
}
namespace {
struct Marker {
    const char *text;
    ~Marker() { puts(text); }
};
static Marker first{"global-first"};
static Marker second{"global-second"};
}
extern "C" __declspec(dllexport) void TouchLocal() {
    static Marker local{"local-static"};
}
