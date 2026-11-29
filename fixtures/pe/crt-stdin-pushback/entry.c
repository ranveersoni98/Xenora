// SPDX-License-Identifier: GPL-3.0-or-later

typedef __SIZE_TYPE__ size_t;
typedef struct stream FILE;
#define IMPORT __declspec(dllimport)
#define EOF (-1)

IMPORT FILE *__acrt_iob_func(unsigned int);
IMPORT int fgetc(FILE *);
IMPORT int getchar(void);
IMPORT int feof(FILE *);
IMPORT int ferror(FILE *);
IMPORT void clearerr(FILE *);
IMPORT int ungetc(int, FILE *);
IMPORT int _read(int, void *, unsigned int);
IMPORT int _write(int, const void *, unsigned int);
IMPORT int _pipe(int *, unsigned int, int);
IMPORT int _dup(int);
IMPORT int _dup2(int, int);
IMPORT int _close(int);
IMPORT size_t fread(void *, size_t, size_t, FILE *);
IMPORT char *fgets(char *, int, FILE *);
IMPORT int __stdio_common_vfscanf(unsigned long long, FILE *, const char *,
                                  void *, __builtin_ms_va_list);
IMPORT __declspec(noreturn) void ExitProcess(unsigned int);

static int scan(FILE *stream, const char *format, ...) {
    __builtin_ms_va_list args;
    __builtin_ms_va_start(args, format);
    int result = __stdio_common_vfscanf(0, stream, format, 0, args);
    __builtin_ms_va_end(args);
    return result;
}

static void check_input_eof(FILE *stream, char mode) {
    const int short_read = mode != 'e';
    const int pushback = mode == 'p';
    if (pushback && (fgetc(stream) != 'a' || ungetc('Q', stream) != 'Q'))
        ExitProcess(30);

    char bytes[] = {'!', '!', '!', '!'};
    if (fread(bytes, 0, 4, stream) != 0 || feof(stream) || ferror(stream) ||
        bytes[0] != '!')
        ExitProcess(31);
    if (fread(bytes, 1, short_read ? 4 : 2, stream) != 2 ||
        bytes[0] != (pushback ? 'Q' : 'a') || bytes[1] != 'b' ||
        bytes[2] != '!' || bytes[3] != '!')
        ExitProcess(32);
    if ((feof(stream) != 0) != short_read || ferror(stream))
        ExitProcess(33);

    clearerr(stream);
    if (fread(bytes, 1, 0, stream) != 0 || feof(stream) || ferror(stream))
        ExitProcess(34);
    if (fread(bytes, 1, 1, stream) != 0 || !feof(stream) || ferror(stream))
        ExitProcess(35);
    ExitProcess(0);
}

static void check_zero_descriptor_read(FILE *stream, int duplicate) {
    const int descriptor = duplicate ? _dup(0) : 0;
    if (descriptor < 0 || feof(stream) || ferror(stream))
        ExitProcess(37);

    char guard = '!';
    if (_read(descriptor, &guard, 0) != 0 || guard != '!' || feof(stream))
        ExitProcess(38);
    if (fgetc(stream) != 'a' || feof(stream) || ungetc('Q', stream) != 'Q')
        ExitProcess(39);
    if (_read(descriptor, &guard, 0) != 0 || guard != '!' || feof(stream))
        ExitProcess(40);
    if (fgetc(stream) != 'Q' || feof(stream) || fgetc(stream) != EOF ||
        !feof(stream) || ferror(stream))
        ExitProcess(41);
    if (_read(descriptor, &guard, 0) != 0 || guard != '!' || !feof(stream))
        ExitProcess(42);

    clearerr(stream);
    if (feof(stream) || _read(descriptor, &guard, 1) != 0 ||
        guard != '!' || !feof(stream) || ferror(stream))
        ExitProcess(43);
    if (duplicate && _close(descriptor) != 0)
        ExitProcess(44);
    ExitProcess(0);
}

void entry(void) {
    FILE *stream = __acrt_iob_func(0);
    char raw = 0;
    if (_read(0, &raw, 1) != 1)
        ExitProcess(22);
    if (raw == 'z' || raw == 'd')
        check_zero_descriptor_read(stream, raw == 'd');
    if (raw == 'e' || raw == 's' || raw == 'p')
        check_input_eof(stream, raw);
    if (raw != 'w')
        ExitProcess(22);
    if (ungetc('N', stream) != EOF || feof(stream) || fgetc(stream) != 'x')
        ExitProcess(10);

    if (ungetc('Q', stream) != 'Q')
        ExitProcess(11);
    if (ungetc(EOF, stream) != EOF || ungetc('R', stream) != EOF)
        ExitProcess(12);
    if (_read(0, &raw, 1) != 1 || raw != 'a')
        ExitProcess(13);
    char bytes[] = {'!', '!', '!'};
    if (fread(bytes, 1, 2, stream) != 2 ||
        bytes[0] != 'Q' || bytes[1] != 'b' || bytes[2] != '!')
        ExitProcess(14);
    if (fgetc(stream) != 'c' || fgetc(stream) != EOF || !feof(stream))
        ExitProcess(15);

    if (ungetc(0x1ff, stream) != 0xff || feof(stream) || getchar() != 0xff ||
        feof(stream) || fgetc(stream) != EOF || !feof(stream))
        ExitProcess(16);

    int value = -1;
    int used = -1;
    if (ungetc('7', stream) != '7' ||
        scan(stream, "%1d%n", &value, &used) != 1 || value != 7 || used != 1)
        ExitProcess(17);
    if (fgetc(stream) != EOF || !feof(stream))
        ExitProcess(18);

    if (ungetc('Z', stream) != 'Z' || fgets(bytes, 2, stream) != bytes ||
        bytes[0] != 'Z' || bytes[1] != 0 || bytes[2] != '!' || feof(stream))
        ExitProcess(19);
    value = -1;
    if (ungetc('Q', stream) != 'Q' || scan(stream, "%d", &value) != 0 ||
        value != -1 || getchar() != 'Q')
        ExitProcess(20);
    if (ungetc('X', __acrt_iob_func(1)) != EOF)
        ExitProcess(21);

    if (ungetc('P', stream) != 'P' || _dup2(-1, 0) != -1 || getchar() != 'P')
        ExitProcess(23);
    int ends[2];
    if (_pipe(ends, 128, 0x8000) != 0 || _write(ends[1], "D", 1) != 1 ||
        _close(ends[1]) != 0)
        ExitProcess(24);
    if (ungetc('Y', stream) != 'Y' || _dup2(ends[0], 0) != 0 || _close(ends[0]) != 0)
        ExitProcess(25);
    if (ungetc('X', stream) != EOF || fgetc(stream) != 'D' || getchar() != EOF ||
        _close(0) != 0)
        ExitProcess(26);
    ExitProcess(0);
}
