// SPDX-License-Identifier: GPL-3.0-or-later
extern "C" __declspec(dllimport) void TouchLocal();
extern "C" __declspec(dllimport) int puts(const char *);
namespace {
struct Marker {
    ~Marker() { puts("executable-global"); }
};
static Marker root;
}
int main() {
    TouchLocal();
    TouchLocal();
    return 0;
}
