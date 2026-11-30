// SPDX-License-Identifier: GPL-3.0-or-later

#include <io.h>
#include <stdio.h>

int main(void) {
    static const char path[] = "C:\\read-indicator.bin";
    FILE *stream = fopen(path, "wb");
    if (!stream || fwrite("Q", 1, 1, stream) != 1)
        return 90;
    char output = '?';
    unsigned int failures = 0;
    const int descriptor = _fileno(stream);
    if (descriptor < 0 || _read(descriptor, &output, 1) != -1 ||
        output != '?' || feof(stream) || ferror(stream))
        failures |= 256;
    if (fread(&output, 0, 1, stream) != 0 || output != '?' ||
        feof(stream) || ferror(stream))
        failures |= 1;
    if (fread(&output, 1, 1, stream) != 0 || output != '?' ||
        feof(stream) || !ferror(stream))
        failures |= 2;
    clearerr(stream);
    if (feof(stream) || ferror(stream))
        failures |= 4;
    if (fgetc(stream) != EOF || feof(stream) || !ferror(stream))
        failures |= 8;
    clearerr(stream);
    if (feof(stream) || ferror(stream))
        failures |= 16;
    if (fclose(stream) != 0)
        failures |= 16;
    stream = fopen(path, "rb");
    if (!stream)
        return 91;
    if (fread(&output, 1, 1, stream) != 1 || output != 'Q' ||
        feof(stream) || ferror(stream))
        failures |= 32;
    if (fgetc(stream) != EOF || !feof(stream) || ferror(stream))
        failures |= 64;
    clearerr(stream);
    if (feof(stream) || ferror(stream))
        failures |= 128;
    if (fclose(stream) != 0)
        failures |= 128;
    return (int)failures;
}
