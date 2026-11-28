// SPDX-License-Identifier: GPL-3.0-or-later
//
// A hosted guest that drives the compressor shape of issue #1426 through
// CreateProcessA: the parent writes a payload file, opens it, reads the
// two bytes a seamless decompressor inspects and seeks back over them,
// then starts the child with the file's kernel handle as its standard
// input and a pipe as its standard output - exactly the wiring busybox-w32
// builds in mingw_popen_internal. The parent drains the pipe before it
// waits, as popen does, and collects the child's status through an
// OpenProcess alias of the process id rather than the original handle.
// A second mode waits on the alias first, after closing the original.
// The child copies its standard input to its standard output and exits 42.
//
// Every expectation is stated next to the code that produces it: the
// payload is a literal, the status is the child's constant. Nothing is
// taken from a run.

#include <stdio.h>
#include <string.h>
#include <windows.h>
#include <io.h>
#include <fcntl.h>

#define PAYLOAD "0123456789abcdef"
#define PAYLOAD_LEN 16

static int wait_for_child(HANDLE alias) {
    DWORD wait = WaitForSingleObject(alias, INFINITE);
    if (wait != WAIT_OBJECT_0) {
        DWORD error = GetLastError();
        printf("guest cp: alias wait returned %lu, error %lu\n",
               (unsigned long)wait, (unsigned long)error);
        return 0;
    }
    return 1;
}

int main(int argc, char **argv) {
    if (argc >= 2 && strcmp(argv[1], "child") == 0) {
        char buffer[128];
        for (;;) {
            int n = _read(0, buffer, sizeof buffer);
            if (n <= 0) {
                break;
            }
            int written = 0;
            while (written < n) {
                int w = _write(1, buffer + written, n - written);
                if (w <= 0) {
                    return 1;
                }
                written += w;
            }
        }
        if (argc >= 3 && strcmp(argv[2], "shared-output") == 0) {
            if (_close(1) != 0 || _write(2, "!", 1) != 1) {
                return 1;
            }
        }
        return 42;
    }

    const int wait_first = argc >= 2 && strcmp(argv[1], "wait-first") == 0;
    FILE *out = fopen("cp-payload.bin", "wb");
    if (out == NULL) {
        printf("guest cp: parent could not write the payload\n");
        return 1;
    }
    fputs(PAYLOAD, out);
    fclose(out);

    /* The seamless-decompressor shape: inspect two magic bytes, then seek
     * back over them so the transformer child starts at the beginning. */
    int fd = _open("cp-payload.bin", _O_RDONLY | _O_BINARY);
    if (fd < 0) {
        printf("guest cp: parent could not open the payload\n");
        return 1;
    }
    char magic[2];
    if (_read(fd, magic, 2) != 2) {
        printf("guest cp: parent could not read the magic\n");
        return 1;
    }
    if (_lseek(fd, -2, SEEK_CUR) != 0) {
        printf("guest cp: parent could not seek back\n");
        return 1;
    }

    HANDLE read_end, write_end;
    SECURITY_ATTRIBUTES attributes;
    attributes.nLength = sizeof attributes;
    attributes.lpSecurityDescriptor = NULL;
    attributes.bInheritHandle = TRUE;
    if (!CreatePipe(&read_end, &write_end, &attributes, 0)) {
        printf("guest cp: CreatePipe failed\n");
        return 1;
    }
    SetHandleInformation(read_end, HANDLE_FLAG_INHERIT, 0);

    STARTUPINFO startup;
    PROCESS_INFORMATION process;
    ZeroMemory(&startup, sizeof startup);
    startup.cb = sizeof startup;
    startup.dwFlags = STARTF_USESTDHANDLES;
    startup.hStdInput = (HANDLE)_get_osfhandle(fd);
    startup.hStdOutput = write_end;
    startup.hStdError = wait_first ? write_end : GetStdHandle(STD_ERROR_HANDLE);

    char command[520];
    snprintf(command, sizeof command, "\"%s\" child%s", argv[0],
             wait_first ? " shared-output" : "");
    if (!CreateProcessA(argv[0], command, NULL, NULL, TRUE, 0, NULL, NULL,
                        &startup, &process)) {
        printf("guest cp: CreateProcess failed\n");
        return 1;
    }
    CloseHandle(write_end);

    HANDLE alias = NULL;
    if (wait_first) {
        alias = OpenProcess(SYNCHRONIZE | PROCESS_QUERY_INFORMATION,
                            FALSE, process.dwProcessId);
        DWORD active = 0;
        if (alias == NULL || !GetExitCodeProcess(alias, &active) ||
            active != STILL_ACTIVE || !CloseHandle(process.hProcess)) {
            printf("guest cp: could not retain a pending child alias\n");
            return 1;
        }
        if (!wait_for_child(alias)) {
            return 1;
        }
    }

    /* In the ordinary popen mode, the pipe read itself starts the child. */
    char collected[256];
    int total = 0;
    for (;;) {
        DWORD got = 0;
        if (!ReadFile(read_end, collected + total,
                      (DWORD)(sizeof collected) - (DWORD)total, &got, NULL)) {
            DWORD error = GetLastError();
            if (error != ERROR_BROKEN_PIPE) {
                printf("guest cp: pipe did not reach EOF, error %lu\n", (unsigned long)error);
                return 1;
            }
            break;
        }
        if (got == 0) {
            break;
        }
        total += (int)got;
    }
    CloseHandle(read_end);

    if (!wait_first) {
        alias = OpenProcess(SYNCHRONIZE | PROCESS_QUERY_INFORMATION,
                            FALSE, process.dwProcessId);
        if (alias == NULL || !CloseHandle(process.hProcess) ||
            !wait_for_child(alias)) {
            printf("guest cp: could not wait on the read-first alias\n");
            return 1;
        }
    }
    DWORD code = 0;
    if (!GetExitCodeProcess(alias, &code)) {
        printf("guest cp: could not read the alias exit status\n");
        return 1;
    }
    CloseHandle(alias);
    CloseHandle(process.hThread);

    if (total != PAYLOAD_LEN + wait_first || memcmp(collected, PAYLOAD, PAYLOAD_LEN) != 0 ||
        (wait_first && collected[PAYLOAD_LEN] != '!')) {
        printf("guest cp: wrong payload, %d bytes\n", total);
        return 1;
    }
    /* expected: "guest cp: payload intact, status 42\n" */
    if (wait_first) {
        printf("guest cp: alias waited first, payload intact, status %u\n", (unsigned)code);
    } else {
        printf("guest cp: payload intact, status %u\n", (unsigned)code);
    }
    return code == 42 ? 0 : 1;
}
