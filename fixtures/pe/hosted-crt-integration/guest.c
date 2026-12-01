// SPDX-License-Identifier: GPL-3.0-or-later
#include <errno.h>
#include <locale.h>
#include <malloc.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

__declspec(dllimport) int fegetround(void);
__declspec(dllimport) int fesetround(int mode);

/* Windows 10 SDK 14393 and later use 0x0100 for FE_DOWNWARD. */
enum { ROUND_DOWN = 0x0100 };

struct record {
    char label[16];
    wchar_t wide[16];
    wchar_t *key;
    double value;
    int rounded;
};

static int is_letter(unsigned char c) {
    return (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z');
}

static const char *parse_record(struct record *record, const char *cursor) {
    size_t length = 0;
    while (is_letter((unsigned char)*cursor) && length < 15) {
        record->label[length] = *cursor;
        record->wide[length] = (wchar_t)*cursor;
        ++length;
        ++cursor;
    }
    if (length == 0 || *cursor != ' ')
        return NULL;
    record->label[length] = '\0';
    record->wide[length] = L'\0';
    ++cursor;

    char *end;
    errno = 0;
    record->value = strtod(cursor, &end);
    if (end == cursor || *end != '\n' || errno != 0 ||
        !(record->value >= -1000.0 && record->value <= 1000.0))
        return NULL;
    return end + 1;
}

static int make_key(struct record *record) {
    const size_t length = wcsxfrm(NULL, record->wide, 0);
    if (length > 63)
        return 0;
    record->key = _aligned_malloc((length + 1) * sizeof *record->key, 64);
    if (record->key == NULL || (uintptr_t)record->key % 64 != 0)
        return 0;
    return wcsxfrm(record->key, record->wide, length + 1) == length &&
           record->key[length] == L'\0';
}

static int rounded_int(double value) {
    int result;
    __asm__ volatile ("cvtsd2si %1, %0" : "=r"(result) : "x"(value));
    return result;
}

static int round_records(struct record records[2]) {
    const int original = fegetround();
    if (original < 0 || fesetround(ROUND_DOWN) != 0)
        return 0;
    const int selected = fegetround();
    records[0].rounded = rounded_int(records[0].value);
    records[1].rounded = rounded_int(records[1].value);
    const int restored = fesetround(original);
    return selected == ROUND_DOWN && restored == 0 && fegetround() == original;
}

static int sign_of(int number) {
    return (number > 0) - (number < 0);
}

static int publish_report(const struct record *first, const struct record *second) {
    const char *path = "r1-sorted-report.txt";
    FILE *file = fopen(path, "wb");
    if (file == NULL)
        return 0;
    const int written = fprintf(file, "%s=%d\n%s=%d\n",
                                first->label, first->rounded, second->label, second->rounded);
    if (fclose(file) != 0 || written <= 0 || written > 64) {
        remove(path);
        return 0;
    }
    file = fopen(path, "rb");
    if (file == NULL)
        return 0;
    char report[64];
    const size_t read = fread(report, 1, sizeof report, file);
    if (fclose(file) != 0 || read != (size_t)written)
        return 0;
    return fwrite(report, 1, read, stdout) == read;
}

int main(void) {
    char input[96];
    const size_t read = fread(input, 1, sizeof input - 1, stdin);
    if (ferror(stdin))
        return 70;
    input[read] = '\0';

    struct record records[2] = {0};
    const char *second = parse_record(&records[0], input);
    if (second == NULL || parse_record(&records[1], second) != input + read)
        return 22;

    int status = 23;
    const struct lconv *conventions = localeconv();
    if (conventions != NULL && strcmp(conventions->decimal_point, ".") == 0 &&
        make_key(&records[0]) && make_key(&records[1])) {
        const int order = wcscoll(records[0].wide, records[1].wide);
        const int key_order = wcscmp(records[0].key, records[1].key);
        if (sign_of(order) == sign_of(key_order)) {
            if (!round_records(records)) {
                status = 24;
            } else {
                const size_t first = order > 0;
                status = publish_report(&records[first], &records[1 - first]) ? 0 : 70;
            }
        }
    }
    for (size_t i = 0; i < 2; ++i) {
        if (records[i].key != NULL)
            _aligned_free(records[i].key);
    }
    return status;
}
