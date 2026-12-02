// SPDX-License-Identifier: GPL-3.0-or-later
// Original freestanding Win64 guest using public resource/activation APIs.

typedef unsigned int DWORD;
typedef unsigned short WORD;
typedef unsigned short WCHAR;
typedef unsigned long long ULONG_PTR;
typedef long long LONG_PTR;
typedef int BOOL;
typedef void *HANDLE;
typedef HANDLE HMODULE;
typedef HANDLE HRSRC;
typedef HANDLE HGLOBAL;

#define IMPORT __declspec(dllimport)
#define ID_W(n) ((const WCHAR *)(ULONG_PTR)(n))
#define ID_A(n) ((const char *)(ULONG_PTR)(n))

IMPORT __declspec(noreturn) void ExitProcess(DWORD status);
IMPORT HMODULE ResourceModuleBase(void);
IMPORT HRSRC FindResourceA(HMODULE module, const char *name, const char *type);
IMPORT HRSRC FindResourceW(HMODULE module, const WCHAR *name, const WCHAR *type);
IMPORT HRSRC FindResourceExW(HMODULE module, const WCHAR *type, const WCHAR *name, WORD language);
IMPORT HGLOBAL LoadResource(HMODULE module, HRSRC resource);
IMPORT const void *LockResource(HGLOBAL resource);
IMPORT DWORD SizeofResource(HMODULE module, HRSRC resource);
IMPORT BOOL EnumResourceLanguagesW(HMODULE module, const WCHAR *type, const WCHAR *name,
                                  BOOL (*callback)(HMODULE, const WCHAR *, const WCHAR *, WORD, LONG_PTR),
                                  LONG_PTR context);
IMPORT int LoadStringW(HMODULE module, DWORD id, WCHAR *buffer, int maximum);
IMPORT DWORD GetFileVersionInfoSizeW(const WCHAR *filename, DWORD *handle);
IMPORT BOOL GetFileVersionInfoW(const WCHAR *filename, DWORD handle, DWORD length, void *buffer);
IMPORT BOOL VerQueryValueW(const void *block, const WCHAR *subblock, void **value, DWORD *length);

// Public ACTCTXW layout. All pointers and cookies use Win64 widths.
typedef struct {
    DWORD cbSize;
    DWORD dwFlags;
    const WCHAR *lpSource;
    WORD wProcessorArchitecture;
    WORD wLangId;
    const WCHAR *lpAssemblyDirectory;
    const WCHAR *lpResourceName;
    const WCHAR *lpApplicationName;
    HMODULE hModule;
} ACTCTXW;

IMPORT HANDLE CreateActCtxW(const ACTCTXW *context);
IMPORT BOOL ActivateActCtx(HANDLE context, ULONG_PTR *cookie);
IMPORT BOOL DeactivateActCtx(DWORD flags, ULONG_PTR cookie);
IMPORT BOOL GetCurrentActCtx(HANDLE *context);
IMPORT void ReleaseActCtx(HANDLE context);

_Static_assert(sizeof(ACTCTXW) == 56, "Win64 ACTCTXW size");

static unsigned char relocation_marker;
static unsigned char *volatile relocation_witness = &relocation_marker;
static unsigned char version_buffer[4096];
static ACTCTXW activation = {56, 0x88, 0, 0, 0, 0, ID_W(2), 0, 0};
static HMODULE callback_module;
static unsigned int callback_seen;
static unsigned int callback_context;

static const unsigned char english_exe[] = {'S','E','L','F',0,'E','n','g','l','i','s','h',0xff};
static const unsigned char french_exe[] = {'S','E','L','F',0,'F','r','e','n','c','h',0xfe};
static const unsigned char english_dll[] = {'D','L','L',0,'E','n','g','l','i','s','h',0xff};
static const unsigned char french_dll[] = {'D','L','L',0,'F','r','e','n','c','h',0xfe};
static const WCHAR filename[] = {'r','e','s','o','u','r','c','e','-','a','p','i','.','d','l','l',0};
static const WCHAR root[] = {'\\',0};
static const WCHAR description_path[] = {
    '\\','S','t','r','i','n','g','F','i','l','e','I','n','f','o','\\',
    '0','4','0','9','0','4','b','0','\\','F','i','l','e','D','e','s','c','r','i','p','t','i','o','n',0
};
static const WCHAR description[] = {
    'X','e','n','o','r','a',' ','D','L','L',' ','r','e','s','o','u','r','c','e',' ','f','i','x','t','u','r','e',0
};
static const WCHAR greeting[] = {'A','P','I',' ','g','u','e','s','t'};

static BOOL same_bytes(const unsigned char *actual, const unsigned char *expected, DWORD size) {
    for (DWORD index = 0; index < size; ++index)
        if (actual[index] != expected[index]) return 0;
    return 1;
}

static BOOL same_words(const WCHAR *actual, const WCHAR *expected, DWORD count) {
    for (DWORD index = 0; index < count; ++index)
        if (actual[index] != expected[index]) return 0;
    return 1;
}

static BOOL check_data(HMODULE module, HRSRC resource, const unsigned char *expected, DWORD size) {
    if (!resource || SizeofResource(module, resource) != size) return 0;
    HGLOBAL loaded = LoadResource(module, resource);
    if (!loaded) return 0;
    const unsigned char *actual = LockResource(loaded);
    return actual && same_bytes(actual, expected, size);
}

static BOOL check_languages(HMODULE module, const WCHAR *type, const WCHAR *name,
                            WORD language, LONG_PTR context) {
    if (module != callback_module || type != ID_W(10) || name != ID_W(101) ||
        context != (LONG_PTR)&callback_context) return 0;
    if (callback_seen == 0 && language == 0x0409) callback_seen = 1;
    else if (callback_seen == 1 && language == 0x040c) callback_seen = 2;
    else return 0;
    return 1;
}

void entry(void) {
    if (relocation_witness != &relocation_marker) ExitProcess(1);
    if (!check_data(0, FindResourceA(0, "#101", ID_A(10)), english_exe, sizeof(english_exe))) ExitProcess(2);
    if (!check_data(0, FindResourceExW(0, ID_W(10), ID_W(101), 0x040c), french_exe, sizeof(french_exe))) ExitProcess(3);
    if (!EnumResourceLanguagesW(0, ID_W(10), ID_W(101), check_languages, (LONG_PTR)&callback_context) ||
        callback_seen != 2) ExitProcess(4);

    WCHAR text[16];
    if (LoadStringW(0, 16, text, 16) != 9 || !same_words(text, greeting, 9) || text[9]) ExitProcess(5);
    const WCHAR *borrowed = 0;
    if (LoadStringW(0, 16, (WCHAR *)&borrowed, 0) != 9 || !borrowed || !same_words(borrowed, greeting, 9)) ExitProcess(6);

    HMODULE module = ResourceModuleBase();
    if (!module) ExitProcess(7);
    if (!check_data(module, FindResourceW(module, ID_W(101), ID_W(10)), english_dll, sizeof(english_dll))) ExitProcess(8);
    if (!check_data(module, FindResourceExW(module, ID_W(10), ID_W(101), 0x040c), french_dll, sizeof(french_dll))) ExitProcess(9);
    callback_seen = 0;
    callback_module = module;
    if (!EnumResourceLanguagesW(module, ID_W(10), ID_W(101), check_languages, (LONG_PTR)&callback_context) ||
        callback_seen != 2) ExitProcess(10);

    DWORD old_handle = 0xffffffff;
    DWORD size = GetFileVersionInfoSizeW(filename, &old_handle);
    if (!size || size > sizeof(version_buffer) || old_handle) ExitProcess(11);
    if (!GetFileVersionInfoW(filename, 42, size, version_buffer)) ExitProcess(12);
    void *value = 0;
    DWORD length = 0;
    if (!VerQueryValueW(version_buffer, root, &value, &length) || length != 52 || !value) ExitProcess(13);
    const DWORD *fixed = value;
    if (fixed[0] != 0xfeef04bd || fixed[2] != 0x00010002 || fixed[3] != 0x00030004 || fixed[9] != 2) ExitProcess(14);
    if (!VerQueryValueW(version_buffer, description_path, &value, &length) || !value ||
        length != sizeof(description) / sizeof(WCHAR) || !same_words(value, description, length)) ExitProcess(15);

    activation.hModule = module;
    HANDLE ctx = CreateActCtxW(&activation);
    if (!ctx || ctx == (HANDLE)(ULONG_PTR)-1) ExitProcess(16);
    ULONG_PTR cookie = 0;
    if (!ActivateActCtx(ctx, &cookie) || !cookie) ExitProcess(17);
    HANDLE current = 0;
    if (!GetCurrentActCtx(&current) || current != ctx) ExitProcess(18);
    ReleaseActCtx(current);
    if (!DeactivateActCtx(0, cookie)) ExitProcess(19);
    ReleaseActCtx(ctx);
    ExitProcess(0);
}
