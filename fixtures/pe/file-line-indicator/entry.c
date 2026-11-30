// SPDX-License-Identifier: GPL-3.0-or-later

#include <stdio.h>

int main(void) {
    static const char path[] = "C:\\line-indicator.bin";
    FILE *setup = fopen(path, "wb");
    if (!setup || fwrite("Q\n", 1, 2, setup) != 2 || fclose(setup) != 0)
        return 90;
    unsigned int failures = 0;

    /* Append mode opens write-only without truncating, with no prior I/O on
       the stream. A narrow line read on it fails with the error
       indicator latched and end of file clear. */
    FILE *stream = fopen(path, "a");
    if (!stream)
        return 91;
    char narrow[8] = {'?', '?', '?', '?', '?', '?', '?', '\0'};
    if (fgets(narrow, 8, stream) != NULL || narrow[0] != '?' ||
        feof(stream) || !ferror(stream))
        failures |= 1;
    clearerr(stream);
    if (feof(stream) || ferror(stream))
        failures |= 2;
    if (fclose(stream) != 0)
        failures |= 2;

    /* The wide line read on a separately opened write-only stream refuses
       the same way. */
    stream = fopen(path, "a");
    if (!stream)
        return 92;
    wchar_t wide[8] = {L'?', L'?', L'?', L'?', L'?', L'?', L'?', L'\0'};
    if (fgetws(wide, 8, stream) != NULL || wide[0] != L'?' ||
        feof(stream) || !ferror(stream))
        failures |= 4;
    clearerr(stream);
    if (feof(stream) || ferror(stream))
        failures |= 8;
    if (fclose(stream) != 0)
        failures |= 8;

    /* Ordinary line reads, genuine end of file and closure still behave. */
    stream = fopen(path, "rb");
    if (!stream)
        return 93;
    if (fgets(narrow, 8, stream) == NULL || narrow[0] != 'Q' ||
        narrow[1] != '\n' || feof(stream) || ferror(stream))
        failures |= 16;
    if (fgets(narrow, 8, stream) != NULL || !feof(stream) || ferror(stream))
        failures |= 32;
    clearerr(stream);
    if (feof(stream) || ferror(stream))
        failures |= 64;
    if (fclose(stream) != 0)
        failures |= 64;
    return (int)failures;
}
