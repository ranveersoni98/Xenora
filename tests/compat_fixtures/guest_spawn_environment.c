// SPDX-License-Identifier: GPL-3.0-or-later
#include <windows.h>
#include <process.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int crt_value(const char *name, const char *expected) {
    const char *actual = getenv(name);
    return expected ? actual && !strcmp(actual, expected) : !actual;
}

static int win_value(const char *name, const char *expected) {
    char result[32];
    SetLastError(0);
    DWORD count = GetEnvironmentVariableA(name, result, sizeof result);
    return expected ? count == strlen(expected) && !strcmp(result, expected)
                    : count == 0 && GetLastError() == ERROR_ENVVAR_NOT_FOUND;
}

static int both(const char *name, const char *expected) {
    return crt_value(name, expected) && win_value(name, expected);
}

int main(int argc, char **argv) {
    if (argc != 2)
        return 10;
    const char *mode = argv[1];
    if (!strcmp(mode, "fresh")) {
        if (!both("SPAWN_SPLIT", NULL) || !both("SPAWN_CRT", NULL) ||
            !both("SPAWN_WIN", NULL) || !both("SPAWN_EXPLICIT", NULL))
            return 11;
        puts("fresh: no inherited fixture values");
        return 0;
    }
    if (!strcmp(mode, "inherit")) {
        if (!both("SPAWN_SPLIT", "crt=parent") || !both("SPAWN_CRT", "added"))
            return 12;
        if (!both("SPAWN_WIN", NULL) || !both("SPAWN_EXPLICIT", NULL))
            return 13;
        if (_putenv("SPAWN_SPLIT=child") || !crt_value("SPAWN_SPLIT", "child"))
            return 14;
        puts("inherit: CRT snapshot in both child views");
        return 41;
    }
    if (!strcmp(mode, "replace")) {
        if (!both("SPAWN_SPLIT", "explicit=child") || !both("SPAWN_EXPLICIT", "only"))
            return 15;
        if (!both("SPAWN_CRT", NULL) || !both("SPAWN_WIN", NULL))
            return 16;
        puts("replace: explicit vector in both child views");
        return 42;
    }
    if (strcmp(mode, "parent") || !both("SPAWN_SPLIT", "seed"))
        return 17;
    if (_putenv("SPAWN_SPLIT=crt=parent") || _putenv("SPAWN_CRT=added") ||
        !SetEnvironmentVariableA("SPAWN_SPLIT", "win-parent") ||
        !SetEnvironmentVariableA("SPAWN_WIN", "kernel-only"))
        return 18;
    if (!crt_value("SPAWN_SPLIT", "crt=parent") || !win_value("SPAWN_SPLIT", "win-parent") ||
        !crt_value("SPAWN_CRT", "added") || !win_value("SPAWN_WIN", "kernel-only") ||
        !crt_value("SPAWN_WIN", NULL) || !win_value("SPAWN_CRT", NULL))
        return 19;

    const char *inherit_args[] = {argv[0], "inherit", NULL};
    const char *replace_args[] = {argv[0], "replace", NULL};
    const char *replacement[] = {"SPAWN_SPLIT=explicit=child", "SPAWN_EXPLICIT=only", NULL};
    intptr_t inherited = _spawnve(_P_WAIT, argv[0], inherit_args, NULL);
    printf("parent: inherit status %d\n", (int)inherited);
    if (inherited != 41)
        return 20;
    intptr_t replaced = _spawnve(_P_WAIT, argv[0], replace_args, replacement);
    printf("parent: replace status %d\n", (int)replaced);
    if (replaced != 42)
        return 21;
    if (!crt_value("SPAWN_SPLIT", "crt=parent") || !win_value("SPAWN_SPLIT", "win-parent") ||
        !crt_value("SPAWN_CRT", "added") || !win_value("SPAWN_WIN", "kernel-only") ||
        !both("SPAWN_EXPLICIT", NULL))
        return 22;
    puts("parent: both copies unchanged");
    return 0;
}
