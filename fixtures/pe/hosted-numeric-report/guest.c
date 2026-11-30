// SPDX-License-Identifier: GPL-3.0-or-later

#include <errno.h>
#include <float.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

// Keep ldexp bound to the guest UCRT import.
__declspec(dllimport) double __cdecl ldexp(double value, int exponent);

static const char input_path[] = "numeric-input.txt";
static const char report_path[] = "numeric-report.bin";

enum {
    BAD_RECORD = 22,
    PARSE_RANGE = 34,
    SCALE_RANGE = 35,
    IO_ERROR = 70,
};

static int scale_record(const char *field, double report[2]) {
    const char terminators[] = {'|', '\n'};
    for (size_t i = 0; i < sizeof terminators; ++i) {
        char *end;
        errno = 0;
        const double value = strtod(field, &end);
        if (end == field || *end != terminators[i])
            return BAD_RECORD;
        if (errno == ERANGE)
            return PARSE_RANGE;
        if (errno != 0 || !(value >= -DBL_MAX && value <= DBL_MAX))
            return BAD_RECORD;

        errno = 0;
        report[i] = ldexp(value, 3);
        if (errno == ERANGE)
            return SCALE_RANGE;
        if (errno != 0)
            return BAD_RECORD;
        field = end + 1;
    }
    return *field == '\0' ? 0 : BAD_RECORD;
}

static int write_bytes(const char *path, const void *bytes, size_t length) {
    FILE *stream = fopen(path, "wb");
    if (!stream)
        return 0;
    const size_t written = fwrite(bytes, 1, length, stream);
    if (fclose(stream) == 0 && written == length)
        return 1;
    remove(path);
    return 0;
}

int main(int argc, char **argv) {
    char record[96];
    if (argc != 2)
        return BAD_RECORD;
    const size_t length = strlen(argv[1]);
    if (length >= sizeof record)
        return BAD_RECORD;

    // Stage the supplied record on the synthetic drive and process it via stdio.
    if (!write_bytes(input_path, argv[1], length))
        return IO_ERROR;
    FILE *stream = fopen(input_path, "rb");
    if (!stream) {
        remove(input_path);
        return IO_ERROR;
    }
    const size_t read_count = fread(record, 1, sizeof record - 1, stream);
    const int read_error = ferror(stream);
    const int close_error = fclose(stream);
    const int remove_error = remove(input_path);
    if (read_error || close_error || remove_error || read_count != length)
        return IO_ERROR;
    record[read_count] = '\0';

    double report[2];
    const int status = scale_record(record, report);
    if (status != 0)
        return status;

    // The Win64 report contains two consecutive little-endian binary64 values.
    return write_bytes(report_path, report, sizeof report) ? 0 : IO_ERROR;
}
