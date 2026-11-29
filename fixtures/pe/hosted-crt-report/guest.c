// SPDX-License-Identifier: GPL-3.0-or-later

#include <ctype.h>
#include <errno.h>
#include <limits.h>
#include <locale.h>
#include <math.h>
#include <process.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <wchar.h>
#include <wctype.h>
#include <windows.h>

static const char input_path[] = "hosted-crt-input.bin";
static const char report_path[] = "hosted-crt-report.bin";
static const char eof_tail_path[] = "hosted-crt-eof-tail.bin";
static const char label_key[] = "XENORA_HOSTED_CRT_LABEL";
static int seeded;
static int commit_report;

static int absent(const char *path) {
    errno = 0;
    FILE *file = fopen(path, "rb");
    if (file) {
        fclose(file);
        return 0;
    }
    return errno == ENOENT;
}

static int append_file(const char *path, const char *mode, const char *text) {
    FILE *file = fopen(path, mode);
    if (!file)
        return 0;
    const int written = fputs(text, file);
    return fclose(file) == 0 && written != EOF;
}

static void first_registered(void) {
    if ((seeded && remove(input_path) != 0) || !absent(input_path)) {
        puts("exit: input cleanup failed");
        return;
    }
    puts("exit: first");
}

static void second_registered(void) {
    if ((commit_report && !append_file(report_path, "ab", "commit\n")) ||
        (!commit_report && !absent(report_path))) {
        puts("exit: report state invalid");
        return;
    }
    puts("exit: second");
}

static unsigned __stdcall errno_worker(void *parent_errno) {
    if (_errno() == parent_errno)
        return 1;
    const char overflow[] = "4294967296!";
    char *end = NULL;
    errno = 0;
    if (strtoul(overflow, &end, 10) != ULONG_MAX ||
        end != overflow + 10 || *end != '!' || errno != ERANGE)
        return 2;
    return 17;
}

static int check_errno(void) {
    errno = EDOM;
    HANDLE worker = (HANDLE)_beginthreadex(NULL, 0, errno_worker, _errno(), 0, NULL);
    if (!worker)
        return 0;
    DWORD status = 0;
    const int joined = WaitForSingleObject(worker, 100) == WAIT_OBJECT_0 &&
                       GetExitCodeThread(worker, &status);
    const int closed = CloseHandle(worker);
    return joined && closed && status == 17 && errno == EDOM;
}

static char *report_label(void) {
    char *bytes = malloc(8);
    if (!bytes)
        return NULL;
    size_t needed = 0;
    if (getenv_s(&needed, bytes, 8, label_key) != 0 || needed != 7 ||
        strcmp(bytes, "ledger") != 0) {
        free(bytes);
        return NULL;
    }
    char *grown = realloc(bytes, 16);
    if (!grown) {
        free(bytes);
        return NULL;
    }
    if (strcmp(grown, "ledger") != 0) {
        free(grown);
        return NULL;
    }

    // Move the terminator with the label. Source and destination overlap.
    memmove(grown + 2, grown, needed);
    memcpy(grown, "C-", 2);
    if (strcmp(grown, "C-ledger") != 0) {
        free(grown);
        return NULL;
    }
    return grown;
}

static int write_wide_report(const char *text, size_t length, int check_wide_eof) {
    const char *source = text;
    wchar_t wide[96];
    wide[4] = L'?';
    if (mbsrtowcs(wide, &source, 4, NULL) != 4 || source != text + 4 ||
        wide[4] != L'?')
        return 40;
    if (mbsrtowcs(wide + 4, &source, length - 4, NULL) != length - 4 ||
        source != text + length || *source != 0)
        return 41;
    if (mbsrtowcs(wide + length, &source, 1, NULL) != 0 ||
        source != NULL || wide[length] != 0)
        return 42;
    if (!iswalpha(wide[0]) || !isalpha((unsigned char)text[0]))
        return 43;

    FILE *file = fopen(report_path, "w+b");
    if (!file)
        return 44;
    wchar_t readback[96];
    int result = 0;
    if (fputws(wide, file) < 0)
        result = 45;
    else if (fputs("wrong orientation\n", file) != EOF)
        result = 46;
    if (!result) {
        clearerr(file); // The rejected byte write sets the error indicator.
        if (_fseeki64(file, 0, SEEK_SET) != 0)
            result = 47;
        else if (fgetws(readback, 96, file) != readback ||
                 memcmp(wide, readback, (length + 1) * sizeof *wide) != 0)
            result = 48;
        else if (check_wide_eof && (feof(file) || ferror(file)))
            result = 53;
        else if (fgetws(readback, 96, file) != NULL)
            result = 49;
        else if (check_wide_eof && (!feof(file) || ferror(file)))
            result = 50;
        else if (check_wide_eof) {
            clearerr(file);
            if (feof(file) || ferror(file) ||
                fgetws(readback, 96, file) != NULL || !feof(file) || ferror(file))
                result = 54;
            else if (_fseeki64(file, 0, SEEK_SET) != 0 || feof(file) ||
                     fgetws(readback, 96, file) != readback ||
                     memcmp(wide, readback, (length + 1) * sizeof *wide) != 0)
                result = 55;
        }
    }
    return fclose(file) != 0 ? 51 : result;
}

static int check_wide_eof_boundary(const char *tail) {
    if (!append_file(eof_tail_path, "wb", tail))
        return 56;
    FILE *file = fopen(eof_tail_path, "r");
    if (!file)
        return 57;
    const wchar_t expected[] = L"abc";
    wchar_t buffer[5];
    buffer[4] = L'?';
    int result = 0;
    if (fgetws(buffer, 0, file) != NULL || fgetws(NULL, 5, file) != NULL ||
        feof(file) || ferror(file))
        result = 58;
    else if (fgetws(buffer, 4, file) != buffer ||
             memcmp(expected, buffer, sizeof expected) != 0 ||
             buffer[4] != L'?' || feof(file) || ferror(file))
        result = 59;
    else if (fgetws(buffer, 5, file) != NULL || !feof(file) || ferror(file))
        result = 60;
    else if (_fseeki64(file, 0, SEEK_SET) != 0 || feof(file) ||
             fgetws(buffer, 5, file) != buffer ||
             memcmp(expected, buffer, sizeof expected) != 0 || !feof(file) || ferror(file))
        result = 61;
    if (fclose(file) != 0)
        return 62;
    if (!result) {
        file = fopen(eof_tail_path, "r");
        if (!file)
            return 63;
        char narrow[2];
        if (fgets(narrow, sizeof narrow, file) != narrow || narrow[0] != 'a' ||
            fgetws(buffer, 5, file) != NULL || feof(file) || ferror(file) ||
            fgets(narrow, sizeof narrow, file) != narrow || narrow[0] != 'b')
            result = 64;
        if (fclose(file) != 0)
            return 62;
    }
    return remove(eof_tail_path) != 0 ? 65 : result;
}

static int make_report(unsigned epoch, double amount, const char *label, int check_wide_eof) {
    char *line = calloc(96, 1);
    if (!line)
        return 34;
    const char zeros[96] = {0};
    if (memcmp(line, zeros, sizeof zeros) != 0) {
        free(line);
        return 35;
    }

    double whole = 0.0;
    const double fraction = modf(amount, &whole);
    const __time64_t stamp = epoch;
    const struct tm *utc = _gmtime64(&stamp);
    char date[20];
    if (whole != 17.0 || fraction != 0.25 || !utc ||
        strftime(date, sizeof date, "%Y-%m-%d %H:%M:%S", utc) != 19 ||
        strcmp(date, "2024-02-29 00:00:00") != 0) {
        free(line);
        return 36;
    }
    const int length = snprintf(line, 96, "%s|%s|%.0f|%.2f\n",
                                label, date, whole, fraction);
    const int result = length < 5 || length >= 96 ? 37
        : write_wide_report(line, (size_t)length, check_wide_eof);
    free(line);
    return result;
}

int main(int argc, char **argv) {
    if (argc != 2)
        return 10;
    const int valid = strcmp(argv[1], "valid") == 0;
    const int malformed = strcmp(argv[1], "malformed") == 0;
    const int missing = strcmp(argv[1], "missing") == 0;
    const int wide_eof = strcmp(argv[1], "wide-eof") == 0;
    if (!valid && !malformed && !missing && !wide_eof)
        return 11;
    if (!absent(input_path) || !absent(report_path) ||
        atexit(first_registered) != 0 || atexit(second_registered) != 0)
        return 12;
    if (missing) {
        puts("report: missing");
        return 23;
    }

    const char *input = malformed ? "bad 17.25\n" : "1709164800 17.25\n";
    if (!append_file(input_path, "wb", input))
        return 13;
    seeded = 1;
    FILE *file = fopen(input_path, "rb");
    if (!file)
        return 14;
    unsigned epoch = 99;
    double amount = -1.0;
    const int fields = fscanf(file, "%u %lf", &epoch, &amount);
    const int error = ferror(file);
    if (fclose(file) != 0 || error)
        return 15;
    if (malformed) {
        if (fields != 0 || epoch != 99 || amount != -1.0)
            return 16;
        puts("report: malformed");
        return 22;
    }

    char *end = NULL;
    if (fields != 2 || epoch != 1709164800u ||
        strtoul(input, &end, 10) != epoch || end != input + 10 ||
        strtol(end, &end, 10) != 17 || strcmp(end, ".25\n") != 0)
        return 17;
    size_t length = 3;
    if (getenv_s(&length, NULL, 0, label_key) != 0 || length != 0 ||
        _putenv("XENORA_HOSTED_CRT_LABEL=ledger") != 0 ||
        strcmp(localeconv()->decimal_point, ".") != 0)
        return 18;
    if (!check_errno())
        return 19;
    char *label = report_label();
    if (!label)
        return 20;
    const int result = make_report(epoch, amount, label, wide_eof);
    free(label);
    if (result == 50) {
        if (remove(report_path) != 0)
            return 52;
        puts("report: wide EOF indicator missing");
        return result;
    }
    if (result)
        return result;
    if (wide_eof) {
        // Exercise physical EOF and the logical end of a text stream.
        const int physical_end = check_wide_eof_boundary("abc");
        if (physical_end)
            return physical_end;
        const int text_end = check_wide_eof_boundary("abc\x1a" "ignored");
        if (text_end)
            return text_end;
    }
    commit_report = 1;
    puts(wide_eof ? "report: wide-eof" : "report: valid");
    return 0;
}
