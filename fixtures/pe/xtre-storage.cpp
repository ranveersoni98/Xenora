// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest fixture for the XTRE scoped-storage slice. It reads the
// host-supplied logical scope from the environment, creates a directory on the
// synthetic C: drive, writes and rereads a journal through the UCRT file
// services, and exits with the first failed check. It never sees a host path.

using DWORD = unsigned long;

extern "C" {
__declspec(dllimport) DWORD GetEnvironmentVariableA(const char*, char*, DWORD);
__declspec(dllimport) void ExitProcess(unsigned int);
__declspec(dllimport) int _mkdir(const char*);
__declspec(dllimport) int _open(const char*, int, int);
__declspec(dllimport) int _write(int, const void*, unsigned int);
__declspec(dllimport) int _read(int, void*, unsigned int);
__declspec(dllimport) int _close(int);
}

enum {
    O_RDONLY = 0,
    O_WRONLY = 1,
    O_CREAT = 0x100,
    O_EXCL = 0x400,
    O_BINARY = 0x8000,
};

static const char payload[] = "xtre-storage-ok!";
static const unsigned int payload_bytes = 16;

static unsigned int append(char* out, unsigned int offset, const char* text) {
    unsigned int index = 0;
    while (text[index] != 0) {
        out[offset + index] = text[index];
        index += 1;
    }
    return offset + index;
}

static bool valid_scope(const char* scope, DWORD length) {
    for (DWORD index = 0; index < length; index++) {
        char character = scope[index];
        bool letter = (character >= 'a' && character <= 'z') ||
                      (character >= 'A' && character <= 'Z');
        bool digit = character >= '0' && character <= '9';
        if (!letter && !digit && character != '-' && character != '_') {
            return false;
        }
    }
    return true;
}

extern "C" void entry() {
    char scope[65];
    DWORD length = GetEnvironmentVariableA("XENORA_STORAGE_SCOPE", scope, sizeof(scope));
    if (length == 0 || length >= sizeof(scope) || !valid_scope(scope, length)) {
        ExitProcess(40);
    }
    scope[length] = 0;

    char directory[96];
    unsigned int offset = append(directory, 0, "C:\\xtre-storage-");
    offset = append(directory, offset, scope);
    directory[offset] = 0;

    char journal[128];
    offset = append(journal, 0, directory);
    offset = append(journal, offset, "\\journal");
    journal[offset] = 0;

    if (_mkdir(directory) != 0) {
        ExitProcess(42);
    }
    int descriptor = _open(journal, O_WRONLY | O_CREAT | O_EXCL | O_BINARY, 0);
    if (descriptor < 0) {
        ExitProcess(43);
    }
    if (_write(descriptor, payload, payload_bytes) != static_cast<int>(payload_bytes)) {
        ExitProcess(44);
    }
    if (_close(descriptor) != 0) {
        ExitProcess(45);
    }

    descriptor = _open(journal, O_RDONLY | O_BINARY, 0);
    if (descriptor < 0) {
        ExitProcess(46);
    }
    char observed[payload_bytes];
    if (_read(descriptor, observed, payload_bytes) != static_cast<int>(payload_bytes)) {
        ExitProcess(47);
    }
    for (unsigned int index = 0; index < payload_bytes; index++) {
        if (observed[index] != payload[index]) {
            ExitProcess(48);
        }
    }
    if (_close(descriptor) != 0) {
        ExitProcess(49);
    }

    ExitProcess(0);
}
