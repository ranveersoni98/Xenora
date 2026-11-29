// SPDX-License-Identifier: GPL-3.0-or-later
#include <stdarg.h>
#include <wchar.h>

enum Mode { DEFAULT, LEGACY, SIZED };

static int render(enum Mode mode, wchar_t *buffer, size_t count, const wchar_t *format, ...) {
    va_list arguments;
    va_start(arguments, format);
    int result;
    switch (mode) {
    case DEFAULT:
        result = _vswprintf_c_l(buffer, count, format, NULL, arguments);
        break;
    case LEGACY:
        result = _vsnwprintf_l(buffer, count, format, NULL, arguments);
        break;
    default:
        result = __stdio_common_vswprintf(2, buffer, count, format, NULL, arguments);
        break;
    }
    va_end(arguments);
    return result;
}

#define GUARDED_BUFFER wchar_t buffer[] = {L'?', L'?', L'?', L'?', L'?'}

static int default_capacity(void) {
    GUARDED_BUFFER;
    if (render(DEFAULT, buffer, 4, L"%lcBC", L'A') != 3 ||
        buffer[0] != L'A' || buffer[1] != L'B' || buffer[2] != L'C' ||
        buffer[3] != 0 || buffer[4] != L'?')
        return 1;

    buffer[2] = L'?';
    buffer[3] = L'?';
    int failed = render(DEFAULT, buffer, 2, L"ABC") >= 0 ||
                 buffer[1] != 0 || buffer[2] != L'?';
    buffer[3] = L'?';
    failed |= render(DEFAULT, buffer, 3, L"ABC") >= 0 ||
              buffer[2] != 0 || buffer[3] != L'?';
    return failed;
}

static int default_zero(void) {
    GUARDED_BUFFER;
    int failed = render(DEFAULT, NULL, 0, L"%lcBC", L'A') != 3;
    failed |= render(DEFAULT, buffer, 0, L"ABC") >= 0 || buffer[0] != L'?';
    failed |= render(DEFAULT, buffer, 0, L"") >= 0 || buffer[0] != L'?';
    return failed;
}

static int legacy_capacity(void) {
    GUARDED_BUFFER;
    if (render(LEGACY, buffer, 3, L"ABC") != 3 ||
        buffer[0] != L'A' || buffer[1] != L'B' || buffer[2] != L'C' ||
        buffer[3] != L'?')
        return 1;
    buffer[2] = L'?';
    if (render(LEGACY, buffer, 2, L"ABC") >= 0 ||
        buffer[0] != L'A' || buffer[1] != L'B' || buffer[2] != L'?')
        return 1;
    return render(LEGACY, buffer, 4, L"ABC") != 3 ||
           buffer[0] != L'A' || buffer[1] != L'B' || buffer[2] != L'C' ||
           buffer[3] != 0 || buffer[4] != L'?';
}

static int sized_capacity(void) {
    GUARDED_BUFFER;
    if (render(SIZED, NULL, 0, L"ABC") != 3 ||
        render(SIZED, buffer, 0, L"ABC") != 3 || buffer[0] != L'?')
        return 1;
    if (render(SIZED, buffer, 3, L"ABC") != 3 ||
        buffer[0] != L'A' || buffer[1] != L'B' || buffer[2] != 0 ||
        buffer[3] != L'?')
        return 1;
    return render(SIZED, buffer, 4, L"ABC") != 3 ||
           buffer[0] != L'A' || buffer[1] != L'B' || buffer[2] != L'C' ||
           buffer[3] != 0 || buffer[4] != L'?';
}

int main(void) {
    return default_capacity() | (default_zero() << 1) |
           (legacy_capacity() << 2) | (sized_capacity() << 3);
}
