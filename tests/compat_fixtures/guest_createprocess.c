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
// A second mode closes the original before opening a replacement by PID.
// The child copies its standard input to its standard output and exits 42.
//
// Every expectation is stated next to the code that produces it: the
// payload is a literal, the status is the child's constant. Nothing is
// taken from a run.

#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <windows.h>
#include <io.h>
#include <fcntl.h>

#define PAYLOAD "0123456789abcdef"
#define PAYLOAD_LEN 16
#define WIDE_ARGUMENT "gr\xc3\xbc\xc3\x9f" "e \xf0\x9f\x9a\x80"
#define WIDE_COMMAND L"\"guest display\" child-wide shared-output \"gr\u00fc\u00dfe \U0001f680\""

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

static int env_equals(const char *expected) {
    char value[32];
    DWORD size = GetEnvironmentVariableA("CP_ENCODING", value, sizeof value);
    return size == strlen(expected) && strcmp(value, expected) == 0;
}

static int check_env_matrix(const char *mode, const char *image) {
    if (strlen(mode) < 2 || !SetEnvironmentVariableA("CP_ENCODING", "inherited"))
        return 60;

    static char narrow_block[64] = "CP_ENCODING=explicit\0";
    static WCHAR unicode_block[64] = L"CP_ENCODING=explicit\0";
    const int wide_call = mode[0] == 'w';
    const int unicode = mode[1] == 'u';
    DWORD flags = unicode ? CREATE_UNICODE_ENVIRONMENT : 0;
    void *block = unicode ? (void *)unicode_block : (void *)narrow_block;
    if (mode[2] == 'n')
        block = NULL;

    char command[520];
    WCHAR wide_command[520];
    snprintf(command, sizeof command, "\"%s\" child-env-matrix", image);
    if (!MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, command, -1, wide_command, 520))
        return 61;

    STARTUPINFOA startup_a = {0};
    STARTUPINFOW startup_w = {0};
    PROCESS_INFORMATION process = {0};
    startup_a.cb = sizeof startup_a;
    startup_w.cb = sizeof startup_w;
    BOOL created = wide_call
        ? CreateProcessW(NULL, wide_command, NULL, NULL, FALSE, flags, block, NULL,
                         &startup_w, &process)
        : CreateProcessA(NULL, command, NULL, NULL, FALSE, flags, block, NULL,
                         &startup_a, &process);
    if (!created)
        return 62;

    DWORD status = 0;
    DWORD wait = WaitForSingleObject(process.hProcess, INFINITE);
    BOOL queried = GetExitCodeProcess(process.hProcess, &status);
    BOOL closed_thread = CloseHandle(process.hThread);
    BOOL closed_process = CloseHandle(process.hProcess);
    if (wait != WAIT_OBJECT_0 || !queried || !closed_thread || !closed_process)
        return 63;
    if (!env_equals("inherited") || status != (block == NULL ? 41u : 42u))
        return 64;
    printf("guest cp: environment status %u\n", (unsigned)status);
    return 0;
}

int main(int argc, char **argv) {
    if (argc >= 2 && strcmp(argv[1], "child-write") == 0) {
        /* The popen capture child: writes the payload and answers 42,
         * whatever its standard input holds, as a shell command would. */
        int written = 0;
        while (written < PAYLOAD_LEN) {
            int w = _write(1, PAYLOAD + written, PAYLOAD_LEN - written);
            if (w <= 0) {
                return 1;
            }
            written += w;
        }
        return 42;
    }
    if (argc == 2 && strcmp(argv[1], "child-env-matrix") == 0)
        return env_equals("explicit") ? 42 : env_equals("inherited") ? 41 : 40;
    if (argc == 2 && strncmp(argv[1], "env-matrix-", 11) == 0)
        return check_env_matrix(argv[1] + 11, argv[0]);

    const int wide_child = argc >= 2 && strcmp(argv[1], "child-wide") == 0;
    const int env_child = argc >= 2 && strcmp(argv[1], "child-env") == 0;
    if (wide_child || env_child || (argc >= 2 && strcmp(argv[1], "child") == 0)) {
        if (env_child) {
            /* The parent's explicit environment block carries exactly one
             * variable; the copy loop below only runs when it arrives
             * whole, so a dropped block fails the run twice over. */
            const char *sentinel = getenv("GUEST_SENTINEL");
            if (sentinel == NULL || strcmp(sentinel, "present-42") != 0) {
                return 3;
            }
        }
        if (wide_child) {
            static const WCHAR expected[] = WIDE_COMMAND;
            const WCHAR *actual = GetCommandLineW();
            if (argc != 4 || strcmp(argv[0], "guest display") != 0 ||
                strcmp(argv[3], WIDE_ARGUMENT) != 0 || actual == NULL) {
                return 2;
            }
            for (unsigned i = 0; i < sizeof expected / sizeof expected[0]; ++i) {
                if (actual[i] != expected[i]) {
                    return 2;
                }
            }
        }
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

    if (argc >= 2 && strcmp(argv[1], "popen") == 0) {
        /* The busybox popen shape end to end: an inheritable CreatePipe
         * pair, the write end as the child's standard output, the parent
         * end converted with _open_osfhandle and wrapped by _fdopen, then
         * drained through fread - the stream read, not ReadFile. */
        HANDLE read_end, write_end;
        SECURITY_ATTRIBUTES attributes;
        attributes.nLength = sizeof attributes;
        attributes.lpSecurityDescriptor = NULL;
        attributes.bInheritHandle = TRUE;
        if (!CreatePipe(&read_end, &write_end, &attributes, 1 << 13)) {
            printf("guest cp: popen CreatePipe failed\n");
            return 1;
        }
        SetHandleInformation(read_end, HANDLE_FLAG_INHERIT, 0);
        STARTUPINFOA startup;
        PROCESS_INFORMATION process;
        ZeroMemory(&startup, sizeof startup);
        startup.cb = sizeof startup;
        startup.dwFlags = STARTF_USESTDHANDLES;
        startup.hStdInput = GetStdHandle(STD_INPUT_HANDLE);
        startup.hStdOutput = write_end;
        startup.hStdError = GetStdHandle(STD_ERROR_HANDLE);
        char command[520];
        snprintf(command, sizeof command, "\"%s\" child-write", argv[0]);
        if (!CreateProcessA(argv[0], command, NULL, NULL, TRUE, 0, NULL, NULL,
                            &startup, &process)) {
            printf("guest cp: popen CreateProcessA failed\n");
            return 1;
        }
        CloseHandle(write_end);
        int fd = _open_osfhandle((intptr_t)read_end, _O_RDONLY | _O_BINARY);
        if (fd < 0) {
            printf("guest cp: popen _open_osfhandle failed\n");
            return 1;
        }
        FILE *capture = _fdopen(fd, "rb");
        if (capture == NULL) {
            printf("guest cp: popen _fdopen failed\n");
            return 1;
        }
        char collected[256];
        int total = 0;
        for (;;) {
            size_t got = fread(collected + total, 1, sizeof collected - total, capture);
            if (got == 0) {
                break;
            }
            total += (int)got;
        }
        fclose(capture);
        DWORD code = 0;
        if (WaitForSingleObject(process.hProcess, INFINITE) != WAIT_OBJECT_0 ||
            !GetExitCodeProcess(process.hProcess, &code)) {
            printf("guest cp: popen wait failed\n");
            return 1;
        }
        CloseHandle(process.hProcess);
        CloseHandle(process.hThread);
        if (total != PAYLOAD_LEN || memcmp(collected, PAYLOAD, PAYLOAD_LEN) != 0) {
            printf("guest cp: popen capture wrong, %d bytes\n", total);
            return 1;
        }
        /* expected: "guest cp: popen capture intact, status 42\n" */
        printf("guest cp: popen capture intact, status %u\n", (unsigned)code);
        return code == 42 ? 0 : 1;
    }
    const int env = argc >= 2 && strcmp(argv[1], "env") == 0;
    const int capacity = argc >= 2 && strcmp(argv[1], "capacity") == 0;
    const int bad_arguments = argc >= 2 && strcmp(argv[1], "bad-arguments") == 0;
    const int wide = argc >= 2 && strcmp(argv[1], "wide") == 0;
    const int wait_first = capacity || bad_arguments || wide ||
                           (argc >= 2 && strcmp(argv[1], "wait-first") == 0);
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

    STARTUPINFOA startup;
    PROCESS_INFORMATION process;
    ZeroMemory(&startup, sizeof startup);
    startup.cb = sizeof startup;
    startup.dwFlags = STARTF_USESTDHANDLES;
    startup.hStdInput = (HANDLE)_get_osfhandle(fd);
    startup.hStdOutput = write_end;
    startup.hStdError = wait_first ? write_end : GetStdHandle(STD_ERROR_HANDLE);

    char command[520];
    snprintf(command, sizeof command, "\"%s\" %s%s", argv[0],
             env ? "child-env" : "child",
             wait_first ? " shared-output" : "");
    static HANDLE fillers[2048];
    unsigned filled = 0;
    if (capacity || bad_arguments) {
        while (filled < sizeof fillers / sizeof fillers[0]) {
            HANDLE event = CreateEventA(NULL, FALSE, FALSE, NULL);
            if (event == NULL) break;
            fillers[filled++] = event;
        }
        if (filled < 4 || filled == sizeof fillers / sizeof fillers[0] ||
            !CloseHandle(fillers[--filled]) || !CloseHandle(fillers[--filled]) ||
            !CloseHandle(fillers[--filled])) {
            printf("guest cp: could not leave three free handle slots\n");
            return 1;
        }
    }
    if (capacity) {
        memset(&process, 0x5a, sizeof process);
        PROCESS_INFORMATION before = process;
        if (CreateProcessA(argv[0], command, NULL, NULL, TRUE, 0, NULL, NULL,
                           &startup, &process) ||
            GetLastError() != ERROR_NOT_ENOUGH_MEMORY ||
            memcmp(&process, &before, sizeof process) != 0 ||
            !CloseHandle(fillers[--filled])) {
            printf("guest cp: a rejected launch changed its output or handle table\n");
            return 1;
        }
    }
    if (bad_arguments) {
        /* Leave exactly enough room for the valid retry. Each failed call
         * must leave all four slots available. */
        if (!CloseHandle(fillers[--filled])) {
            return 1;
        }
        memset(&process, 0x5a, sizeof process);
        PROCESS_INFORMATION before = process;
        STARTUPINFOA *inaccessible = (STARTUPINFOA *)(UINTPTR_MAX - 32);
        PROCESS_INFORMATION *unwritable = (PROCESS_INFORMATION *)(UINTPTR_MAX - 16);
        if (CreateProcessA(argv[0], command, NULL, NULL, TRUE, 0, NULL, NULL,
                           inaccessible, &process) || GetLastError() != ERROR_NOACCESS ||
            CreateProcessA(argv[0], command, NULL, NULL, TRUE, 0, NULL, NULL,
                           NULL, &process) || GetLastError() != ERROR_INVALID_PARAMETER ||
            CreateProcessA(argv[0], command, NULL, NULL, TRUE, 0, NULL, NULL,
                           &startup, NULL) || GetLastError() != ERROR_INVALID_PARAMETER ||
            CreateProcessA(argv[0], command, NULL, NULL, TRUE, 0, NULL, NULL,
                           &startup, unwritable) || GetLastError() != ERROR_NOACCESS ||
            memcmp(&process, &before, sizeof process) != 0) {
            printf("guest cp: invalid arguments did not fail without modifying output\n");
            return 1;
        }
    }
    if (wide) {
        STARTUPINFOW wide_startup = {0};
        wide_startup.cb = sizeof wide_startup;
        wide_startup.dwFlags = startup.dwFlags;
        wide_startup.hStdInput = startup.hStdInput;
        wide_startup.hStdOutput = startup.hStdOutput;
        wide_startup.hStdError = startup.hStdError;
        WCHAR wide_application[520];
        WCHAR wide_command[] = WIDE_COMMAND;
        if (!MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, argv[0], -1,
                                 wide_application, 520)) {
            printf("guest cp: could not encode the wide application name\n");
            return 1;
        }
        WCHAR invalid_command[] = {0xd800, 0};
        memset(&process, 0x5a, sizeof process);
        PROCESS_INFORMATION before = process;
        if (CreateProcessW(wide_application, invalid_command, NULL, NULL, TRUE, 0, NULL, NULL,
                           &wide_startup, &process) ||
            GetLastError() != ERROR_INVALID_PARAMETER ||
            memcmp(&process, &before, sizeof process) != 0) {
            printf("guest cp: malformed UTF-16 changed the process information\n");
            return 1;
        }
        if (!CreateProcessW(wide_application, wide_command, NULL, NULL, TRUE, 0, NULL, NULL,
                            &wide_startup, &process)) {
            printf("guest cp: CreateProcessW failed, error %lu\n", (unsigned long)GetLastError());
            return 1;
        }
    } else if (!CreateProcessA(argv[0], command, NULL, NULL, TRUE, 0,
                               env ? (void *)"GUEST_SENTINEL=present-42\0" : NULL,
                               NULL, &startup, &process)) {
        printf("guest cp: CreateProcessA failed\n");
        return 1;
    }
    while (filled != 0) {
        if (!CloseHandle(fillers[--filled])) {
            printf("guest cp: could not release a capacity control handle\n");
            return 1;
        }
    }
    if (!CloseHandle(write_end)) {
        printf("guest cp: closing the parent pipe handle failed, error %lu\n",
               (unsigned long)GetLastError());
        return 1;
    }
    if (CloseHandle(write_end) || GetLastError() != ERROR_INVALID_HANDLE) {
        printf("guest cp: the original parent pipe handle survived its close\n");
        return 1;
    }

    const DWORD pid = process.dwProcessId;
    const DWORD query_wait = SYNCHRONIZE | PROCESS_QUERY_INFORMATION;
    HANDLE alias = NULL;
    if (wait_first) {
        if (!CloseHandle(process.hProcess)) {
            printf("guest cp: could not close the original process handle\n");
            return 1;
        }
        alias = OpenProcess(query_wait, FALSE, pid);
        if (alias == NULL) {
            printf("guest cp: could not reopen the pending PID, error %lu\n",
                   (unsigned long)GetLastError());
            return 1;
        }
        DWORD active = 0;
        if (GetProcessId(alias) != pid || !GetExitCodeProcess(alias, &active) ||
            active != STILL_ACTIVE) {
            printf("guest cp: reopened pending PID did not preserve identity and status\n");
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
        alias = OpenProcess(query_wait, FALSE, pid);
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
    if (wait_first) {
        HANDLE exited = OpenProcess(query_wait, FALSE, pid);
        HANDLE duplicate = NULL;
        DWORD status = 0;
        if (exited == NULL || GetProcessId(exited) != pid ||
            !GetExitCodeProcess(exited, &status) || status != 42 ||
            !DuplicateHandle(GetCurrentProcess(), exited, GetCurrentProcess(),
                             &duplicate, 0, FALSE, DUPLICATE_SAME_ACCESS) ||
            !CloseHandle(exited) || !CloseHandle(alias)) {
            printf("guest cp: could not reopen or duplicate the exited PID\n");
            return 1;
        }
        alias = duplicate;
        status = 0;
        if (GetProcessId(alias) != pid || !GetExitCodeProcess(alias, &status) || status != 42) {
            printf("guest cp: duplicate did not retain the exited PID and status\n");
            return 1;
        }
    }
    if (!CloseHandle(alias) || !CloseHandle(process.hThread)) {
        printf("guest cp: could not close the remaining child handles\n");
        return 1;
    }
    if (wait_first && (OpenProcess(query_wait, FALSE, pid) != NULL ||
                       GetLastError() != ERROR_INVALID_PARAMETER)) {
        printf("guest cp: the exited PID survived its last handle\n");
        return 1;
    }

    if (total != PAYLOAD_LEN + wait_first || memcmp(collected, PAYLOAD, PAYLOAD_LEN) != 0 ||
        (wait_first && collected[PAYLOAD_LEN] != '!')) {
        printf("guest cp: wrong payload, %d bytes\n", total);
        return 1;
    }
    /* expected: "guest cp: payload intact, status 42\n" */
    if (env) {
        printf("guest cp: environment block intact, payload intact, status %u\n", (unsigned)code);
    } else if (capacity) {
        printf("guest cp: capacity recovered, payload intact, status %u\n", (unsigned)code);
    } else if (bad_arguments) {
        printf("guest cp: invalid arguments rejected, payload intact, status %u\n", (unsigned)code);
    } else if (wide) {
        printf("guest cp: UTF-16 argument intact, payload intact, status %u\n", (unsigned)code);
    } else if (wait_first) {
        printf("guest cp: alias waited first, payload intact, status %u\n", (unsigned)code);
    } else {
        printf("guest cp: payload intact, status %u\n", (unsigned)code);
    }
    return code == 42 ? 0 : 1;
}
