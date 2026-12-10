// SPDX-License-Identifier: GPL-3.0-or-later
// Original cabinet.dll FCI/FDI witness. It builds a cabinet with the File
// Compression Interface, checks it with FDIIsCabinet and extracts it again with
// the File Decompression Interface, all through guest-side callbacks over
// in-memory files. It then repeats the Compression API round trip as a
// regression. It uses no CRT and reports progress through the process exit
// code (0 is success; every check has its own code).
//
// The structure layouts below are declared from the public fci.h and fdi.h as
// the author understands them for 64-bit Windows (natural alignment). They were
// not compiled against the Windows SDK; the static assertions state the offsets
// the loader's services also use.

typedef unsigned long long u64;
typedef long long i64;
typedef unsigned int u32;
typedef unsigned short u16;
typedef unsigned char u8;
typedef int i32;
typedef i64 INT_PTR;
typedef u64 SIZE_T;
typedef void *PVOID;
typedef const void *LPCVOID;
typedef u64 COMPRESSOR_HANDLE;
typedef u64 DECOMPRESSOR_HANDLE;
typedef u64 HFDI;
typedef u64 HFCI;
typedef i32 BOOL;
typedef u32 DWORD;
typedef u16 USHORT;
typedef u32 UINT;
typedef u32 ULONG;
typedef i32 LONG;
typedef void *HANDLE;
#define TRUE 1
#define FALSE 0
#define ERROR_INSUFFICIENT_BUFFER 122u

#define COMPRESS_ALGORITHM_MSZIP 2u
#define COMPRESS_ALGORITHM_XPRESS 3u
#define COMPRESS_ALGORITHM_XPRESS_HUFF 4u
#define COMPRESS_ALGORITHM_LZMS 5u

#define O_CREAT_FLAG 0x100
#define O_TRUNC_FLAG 0x200
#define SEEK_SET_ 0
#define SEEK_CUR_ 1
#define SEEK_END_ 2

#define TCOMP_NONE 0
#define TCOMP_MSZIP 1
#define TCOMP_LZX_15 0x0f03

// ERF.erfOper values.
#define FCIERR_OPEN_SRC 1
#define FCIERR_BAD_COMPR_TYPE 5
#define FCIERR_USER_ABORT 7
#define FCIERR_CAB_FORMAT_LIMIT 9
#define FDIERROR_CABINET_NOT_FOUND 1
#define FDIERROR_NOT_A_CABINET 2
#define FDIERROR_USER_ABORT 11

// FDI notification codes.
#define fdintCABINET_INFO 0
#define fdintCOPY_FILE 2
#define fdintCLOSE_FILE_INFO 3

typedef struct {
    i32 erfOper;
    i32 erfType;
    BOOL fError;
} ERF;

typedef struct {
    ULONG cb;
    ULONG cbFolderThresh;
    UINT cbReserveCFHeader;
    UINT cbReserveCFFolder;
    UINT cbReserveCFData;
    i32 iCab;
    i32 iDisk;
    i32 fFailOnIncompressible;
    USHORT setID;
    char szDisk[256];
    char szCab[256];
    char szCabPath[256];
} CCAB;

typedef struct {
    LONG cbCabinet;
    USHORT cFolders;
    USHORT cFiles;
    USHORT setID;
    USHORT iCabinet;
    BOOL fReserve;
    BOOL hasprev;
    BOOL hasnext;
} FDICABINETINFO;

typedef struct {
    LONG cb;
    char *psz1;
    char *psz2;
    char *psz3;
    void *pv;
    INT_PTR hf;
    USHORT date;
    USHORT time;
    USHORT attribs;
    USHORT setID;
    USHORT iCabinet;
    USHORT iFolder;
    i32 fdie;
} FDINOTIFICATION;

#define OFFSET(type, field) ((u64)__builtin_offsetof(type, field))
_Static_assert(sizeof(ERF) == 12, "ERF");
_Static_assert(sizeof(CCAB) == 804, "CCAB");
_Static_assert(OFFSET(CCAB, iCab) == 20, "CCAB.iCab");
_Static_assert(OFFSET(CCAB, setID) == 32, "CCAB.setID");
_Static_assert(OFFSET(CCAB, szCab) == 290, "CCAB.szCab");
_Static_assert(OFFSET(CCAB, szCabPath) == 546, "CCAB.szCabPath");
_Static_assert(sizeof(FDICABINETINFO) == 24, "FDICABINETINFO");
_Static_assert(sizeof(FDINOTIFICATION) == 64, "FDINOTIFICATION");
_Static_assert(OFFSET(FDINOTIFICATION, psz1) == 8, "psz1");
_Static_assert(OFFSET(FDINOTIFICATION, pv) == 32, "pv");
_Static_assert(OFFSET(FDINOTIFICATION, hf) == 40, "hf");
_Static_assert(OFFSET(FDINOTIFICATION, date) == 48, "date");
_Static_assert(OFFSET(FDINOTIFICATION, iFolder) == 58, "iFolder");

__declspec(dllimport) BOOL __stdcall CreateCompressor(DWORD, PVOID, COMPRESSOR_HANDLE *);
__declspec(dllimport) BOOL __stdcall Compress(COMPRESSOR_HANDLE, LPCVOID, SIZE_T, PVOID, SIZE_T, SIZE_T *);
__declspec(dllimport) BOOL __stdcall CloseCompressor(COMPRESSOR_HANDLE);
__declspec(dllimport) BOOL __stdcall CreateDecompressor(DWORD, PVOID, DECOMPRESSOR_HANDLE *);
__declspec(dllimport) BOOL __stdcall Decompress(DECOMPRESSOR_HANDLE, LPCVOID, SIZE_T, PVOID, SIZE_T, SIZE_T *);
__declspec(dllimport) BOOL __stdcall CloseDecompressor(DECOMPRESSOR_HANDLE);

typedef void *(*PFNALLOC)(ULONG);
typedef void (*PFNFREE)(void *);
typedef INT_PTR (*PFNFCIOPEN)(char *, i32, i32, i32 *, void *);
typedef UINT (*PFNFCIREAD)(INT_PTR, void *, UINT, i32 *, void *);
typedef UINT (*PFNFCIWRITE)(INT_PTR, void *, UINT, i32 *, void *);
typedef i32 (*PFNFCICLOSE)(INT_PTR, i32 *, void *);
typedef LONG (*PFNFCISEEK)(INT_PTR, LONG, i32, i32 *, void *);
typedef i32 (*PFNFCIDELETE)(char *, i32 *, void *);
typedef BOOL (*PFNFCIGETTEMPFILE)(char *, i32, void *);
typedef i32 (*PFNFCIFILEPLACED)(CCAB *, char *, LONG, BOOL, void *);
typedef BOOL (*PFNFCIGETNEXTCABINET)(CCAB *, ULONG, void *);
typedef LONG (*PFNFCISTATUS)(UINT, ULONG, ULONG, void *);
typedef INT_PTR (*PFNFCIGETOPENINFO)(char *, USHORT *, USHORT *, USHORT *, i32 *, void *);

__declspec(dllimport) HFCI FCICreate(ERF *, PFNFCIFILEPLACED, PFNALLOC, PFNFREE, PFNFCIOPEN, PFNFCIREAD, PFNFCIWRITE, PFNFCICLOSE, PFNFCISEEK, PFNFCIDELETE, PFNFCIGETTEMPFILE, CCAB *, void *);
__declspec(dllimport) BOOL FCIAddFile(HFCI, char *, char *, BOOL, PFNFCIGETNEXTCABINET, PFNFCISTATUS, PFNFCIGETOPENINFO, USHORT);
__declspec(dllimport) BOOL FCIFlushFolder(HFCI, PFNFCIGETNEXTCABINET, PFNFCISTATUS);
__declspec(dllimport) BOOL FCIFlushCabinet(HFCI, BOOL, PFNFCIGETNEXTCABINET, PFNFCISTATUS);
__declspec(dllimport) BOOL FCIDestroy(HFCI);

typedef INT_PTR (*PFNOPEN)(char *, i32, i32);
typedef UINT (*PFNREAD)(INT_PTR, void *, UINT);
typedef UINT (*PFNWRITE)(INT_PTR, void *, UINT);
typedef i32 (*PFNCLOSE)(INT_PTR);
typedef LONG (*PFNSEEK)(INT_PTR, LONG, i32);
typedef INT_PTR (*PFNFDINOTIFY)(i32, FDINOTIFICATION *);

__declspec(dllimport) HFDI FDICreate(PFNALLOC, PFNFREE, PFNOPEN, PFNREAD, PFNWRITE, PFNCLOSE, PFNSEEK, i32, ERF *);
__declspec(dllimport) BOOL FDIIsCabinet(HFDI, INT_PTR, FDICABINETINFO *);
__declspec(dllimport) BOOL FDICopy(HFDI, char *, char *, i32, PFNFDINOTIFY, PVOID, void *);
__declspec(dllimport) BOOL FDIDestroy(HFDI);
__declspec(dllimport) void __stdcall ExitProcess(u32);
__declspec(dllimport) HANDLE __stdcall CreateFileA(const char *, DWORD, DWORD, PVOID, DWORD, DWORD, HANDLE);
__declspec(dllimport) BOOL __stdcall WriteFile(HANDLE, LPCVOID, DWORD, DWORD *, PVOID);
__declspec(dllimport) BOOL __stdcall CloseHandle(HANDLE);
__declspec(dllimport) BOOL __stdcall CreateDirectoryA(const char *, PVOID);
__declspec(dllimport) DWORD __stdcall GetLastError(void);

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

#define CHECK(condition, code) \
    do { if (!(condition)) return (code); } while (0)

static u32 length_of(const char *s) {
    u32 n = 0;
    while (s[n]) n++;
    return n;
}

static int same_string(const char *a, const char *b) {
    u32 i = 0;
    while (a[i] && a[i] == b[i]) i++;
    return a[i] == b[i];
}

static void copy_bytes(void *to, const void *from, u32 n) {
    u8 *d = to;
    const u8 *s = from;
    for (u32 i = 0; i < n; i++) d[i] = s[i];
}

static void copy_string(char *to, const char *from) {
    u32 i = 0;
    do { to[i] = from[i]; } while (from[i++]);
}

static int same_bytes(const u8 *a, const u8 *b, u32 n) {
    for (u32 i = 0; i < n; i++) {
        if (a[i] != b[i]) return 0;
    }
    return 1;
}

static void zero_bytes(void *to, u32 n) {
    u8 *d = to;
    for (u32 i = 0; i < n; i++) d[i] = 0;
}

static void exit_code(u32 code) {
    ExitProcess(code);
    for (;;) {}
}

// ---------------------------------------------------------------------------
// Memory-backed files and allocator
// ---------------------------------------------------------------------------

#define MAX_FILES 24
#define FILE_CAP 65536u
#define HANDLE_BASE 1000

struct memfile {
    char name[96];
    u8 *data;
    u32 size;
    u32 cap;
    u32 pos;
    u32 used;
    u32 open;
};

static struct memfile files[MAX_FILES];
static u8 pool[2 * 1024 * 1024];
static u32 pool_used;
static u8 arena[512 * 1024];
static u32 arena_used;
static u32 allocations;
static u32 frees;
static u32 open_handles;

static struct memfile *find_file(const char *name) {
    for (u32 i = 0; i < MAX_FILES; i++) {
        if (files[i].used && same_string(files[i].name, name)) return &files[i];
    }
    return 0;
}

static struct memfile *make_file(const char *name, u32 cap) {
    for (u32 i = 0; i < MAX_FILES; i++) {
        if (!files[i].used) {
            if (length_of(name) >= sizeof(files[i].name) || pool_used + cap > sizeof(pool)) return 0;
            copy_string(files[i].name, name);
            files[i].data = pool + pool_used;
            pool_used += (cap + 15u) & ~15u;
            files[i].size = 0;
            files[i].cap = cap;
            files[i].pos = 0;
            files[i].used = 1;
            files[i].open = 0;
            return &files[i];
        }
    }
    return 0;
}

static struct memfile *file_of(INT_PTR handle) {
    INT_PTR index = handle - HANDLE_BASE;
    if (index < 0 || index >= MAX_FILES) return 0;
    if (!files[index].used || !files[index].open) return 0;
    return &files[index];
}

static INT_PTR mf_open(const char *name, i32 oflag) {
    struct memfile *f = find_file(name);
    if (oflag & O_CREAT_FLAG) {
        if (!f) f = make_file(name, FILE_CAP);
        else if (oflag & O_TRUNC_FLAG) f->size = 0;
    }
    if (!f || f->open) return -1;
    f->open = 1;
    f->pos = 0;
    open_handles++;
    return (INT_PTR)(f - files) + HANDLE_BASE;
}

static UINT mf_read(INT_PTR handle, void *to, UINT cb) {
    struct memfile *f = file_of(handle);
    if (!f) return (UINT)-1;
    u32 left = f->size - f->pos;
    u32 n = cb < left ? cb : left;
    copy_bytes(to, f->data + f->pos, n);
    f->pos += n;
    return n;
}

static UINT mf_write(INT_PTR handle, const void *from, UINT cb) {
    struct memfile *f = file_of(handle);
    if (!f || f->pos + cb > f->cap) return (UINT)-1;
    copy_bytes(f->data + f->pos, from, cb);
    f->pos += cb;
    if (f->pos > f->size) f->size = f->pos;
    return cb;
}

static i32 mf_close(INT_PTR handle) {
    struct memfile *f = file_of(handle);
    if (!f) return -1;
    f->open = 0;
    open_handles--;
    return 0;
}

static LONG mf_seek(INT_PTR handle, LONG distance, i32 type) {
    struct memfile *f = file_of(handle);
    i64 target;
    if (!f) return -1;
    if (type == SEEK_SET_) target = distance;
    else if (type == SEEK_CUR_) target = (i64)f->pos + distance;
    else if (type == SEEK_END_) target = (i64)f->size + distance;
    else return -1;
    if (target < 0 || target > (i64)f->size) return -1;
    f->pos = (u32)target;
    return (LONG)target;
}

static void *cb_alloc(ULONG cb) {
    u32 size = (cb + 15u) & ~15u;
    if (arena_used + size > sizeof(arena)) return 0;
    void *block = arena + arena_used;
    arena_used += size;
    allocations++;
    return block;
}

static void cb_free(void *block) {
    if (block) frees++;
}

// ---------------------------------------------------------------------------
// FCI callbacks
// ---------------------------------------------------------------------------

static u32 temp_serial;
static u32 status_file, status_folder, status_cabinet;
static u32 next_cabinet_calls;
static u32 placed_count;
static char placed_name[8][64];
static LONG placed_size[8];
static i32 placed_continuation[8];

#define SOURCE_DATE 0x5d89u
#define SOURCE_TIME 0x6bcau

static INT_PTR fci_open(char *name, i32 oflag, i32 pmode, i32 *err, void *pv) {
    (void)pmode; (void)pv;
    INT_PTR handle = mf_open(name, oflag);
    *err = handle < 0 ? 2 : 0;
    return handle;
}
static UINT fci_read(INT_PTR hf, void *to, UINT cb, i32 *err, void *pv) {
    (void)pv;
    UINT n = mf_read(hf, to, cb);
    *err = n == (UINT)-1 ? 5 : 0;
    return n;
}
static UINT fci_write(INT_PTR hf, void *from, UINT cb, i32 *err, void *pv) {
    (void)pv;
    UINT n = mf_write(hf, from, cb);
    *err = n == (UINT)-1 ? 28 : 0;
    return n;
}
static i32 fci_close(INT_PTR hf, i32 *err, void *pv) {
    (void)pv;
    i32 result = mf_close(hf);
    *err = result ? 9 : 0;
    return result;
}
static LONG fci_seek(INT_PTR hf, LONG distance, i32 type, i32 *err, void *pv) {
    (void)pv;
    LONG result = mf_seek(hf, distance, type);
    *err = result < 0 ? 22 : 0;
    return result;
}
static i32 fci_delete(char *name, i32 *err, void *pv) {
    (void)pv;
    struct memfile *f = find_file(name);
    if (!f || f->open) {
        *err = 2;
        return -1;
    }
    f->used = 0;
    *err = 0;
    return 0;
}
static BOOL fci_tempfile(char *name, i32 cb, void *pv) {
    (void)pv;
    static const char prefix[] = "T:\\fci";
    if (cb < 16) return FALSE;
    copy_string(name, prefix);
    u32 at = length_of(name);
    name[at++] = (char)('0' + temp_serial++ % 10);
    name[at++] = '.';
    name[at++] = 't';
    name[at++] = 'm';
    name[at++] = 'p';
    name[at] = 0;
    return TRUE;
}
static i32 fci_placed(CCAB *ccab, char *name, LONG cb, BOOL continuation, void *pv) {
    (void)pv;
    if (placed_count < 8 && ccab->szCab[0]) {
        copy_string(placed_name[placed_count], name);
        placed_size[placed_count] = cb;
        placed_continuation[placed_count] = continuation;
    }
    placed_count++;
    return 0;
}
static BOOL fci_next(CCAB *ccab, ULONG previous, void *pv) {
    (void)previous; (void)pv;
    next_cabinet_calls++;
    // Describe the next cabinet of the set.
    copy_string(ccab->szCab, "next.cab");
    ccab->iCab++;
    return TRUE;
}
static LONG fci_status(UINT type, ULONG cb1, ULONG cb2, void *pv) {
    (void)cb1; (void)cb2; (void)pv;
    if (type == 0) status_file++;
    else if (type == 1) status_folder++;
    else if (type == 2) status_cabinet++;
    return 0;
}
static INT_PTR fci_open_info(char *name, USHORT *date, USHORT *time, USHORT *attribs, i32 *err, void *pv) {
    (void)pv;
    INT_PTR handle = mf_open(name, 0);
    if (handle < 0) {
        *err = 2;
        return -1;
    }
    *date = SOURCE_DATE;
    *time = SOURCE_TIME;
    *attribs = 0x20;
    *err = 0;
    return handle;
}

// ---------------------------------------------------------------------------
// FDI callbacks
// ---------------------------------------------------------------------------

static INT_PTR fdi_open(char *name, i32 oflag, i32 pmode) {
    (void)pmode;
    return mf_open(name, oflag);
}
static UINT fdi_read(INT_PTR hf, void *to, UINT cb) { return mf_read(hf, to, cb); }
static UINT fdi_write(INT_PTR hf, void *from, UINT cb) { return mf_write(hf, from, cb); }
static i32 fdi_close(INT_PTR hf) { return mf_close(hf); }
static LONG fdi_seek(INT_PTR hf, LONG distance, i32 type) { return mf_seek(hf, distance, type); }

struct notify_state {
    u32 infos;
    u32 copies;
    u32 closes;
    u16 set_id;
    u16 cabinet;
    i32 cabinet_size;
    int path_ok;
    int date_ok;
    int attribs_ok;
    u32 skip_all;
    u32 abort_at_copy;
    u32 failures;
};

static INT_PTR fdi_notify(i32 code, FDINOTIFICATION *n) {
    struct notify_state *state = n->pv;
    if (code == fdintCABINET_INFO) {
        state->infos++;
        state->set_id = n->setID;
        state->cabinet = n->iCabinet;
        state->cabinet_size = n->cb;
        state->path_ok = same_string(n->psz3, "C:\\out\\");
        return 0;
    }
    if (code == fdintCOPY_FILE) {
        state->copies++;
        if (state->abort_at_copy) return -1;
        if (state->skip_all) return 0;
        char target[96];
        copy_string(target, "X:\\");
        copy_string(target + 3, n->psz1);
        INT_PTR handle = mf_open(target, O_CREAT_FLAG | O_TRUNC_FLAG);
        if (handle < 0) {
            state->failures++;
            return -1;
        }
        return handle;
    }
    if (code == fdintCLOSE_FILE_INFO) {
        state->closes++;
        if (n->date != SOURCE_DATE || n->time != SOURCE_TIME) state->date_ok = 0;
        if (n->attribs != 0x20 && n->attribs != 0x60) state->attribs_ok = 0;
        return mf_close(n->hf) == 0 ? TRUE : FALSE;
    }
    return 0;
}

// ---------------------------------------------------------------------------
// Test data
// ---------------------------------------------------------------------------

#define SMALL_SIZE 200u
#define BIG_SIZE 48000u
#define BIN_SIZE 6000u
#define VFS_SIZE 1000u

static u32 rng_state;

static u32 next_random(void) {
    rng_state = rng_state * 1664525u + 1013904223u;
    return rng_state >> 8;
}

static void fill_text(u8 *to, u32 n, u32 seed) {
    static const char *words[8] = {"cabinet ", "folder ", "block ", "mszip ", "window ", "offset ", "match\n", "data "};
    u32 at = 0;
    rng_state = seed;
    while (at < n) {
        const char *w = words[next_random() % 8];
        for (u32 i = 0; w[i] && at < n; i++) to[at++] = (u8)w[i];
    }
}

static void fill_binary(u8 *to, u32 n, u32 seed) {
    rng_state = seed;
    for (u32 i = 0; i < n; i++) to[i] = (u8)next_random();
}

static struct memfile *install(const char *name, u32 size, int kind, u32 seed) {
    struct memfile *f = make_file(name, size);
    if (!f) return 0;
    if (kind == 0) fill_text(f->data, size, seed);
    else if (kind == 1) fill_binary(f->data, size, seed);
    else for (u32 i = 0; i < size; i++) f->data[i] = (u8)(i * 7u + 3u);
    f->size = size;
    return f;
}

static void set_ccab(CCAB *ccab, const char *cab, u16 set_id) {
    zero_bytes(ccab, sizeof(*ccab));
    ccab->cb = 0x100000;
    ccab->cbFolderThresh = 0x7fffffff;
    ccab->iCab = 1;
    ccab->setID = set_id;
    copy_string(ccab->szDisk, "DISK1");
    copy_string(ccab->szCab, cab);
    copy_string(ccab->szCabPath, "C:\\out\\");
}

static int extracted_matches(const char *name, const struct memfile *source) {
    char target[96];
    copy_string(target, "X:\\");
    copy_string(target + 3, name);
    struct memfile *f = find_file(target);
    return f && f->size == source->size && same_bytes(f->data, source->data, source->size);
}

// ---------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------

static ERF fci_erf;
static ERF fdi_erf;
static CCAB ccab;
static struct notify_state notes;

static u32 scenario_fci_fdi(void) {
    struct memfile *small = install("small.txt", SMALL_SIZE, 0, 11);
    struct memfile *big = install("big.txt", BIG_SIZE, 0, 22);
    struct memfile *binary = install("data.bin", BIN_SIZE, 1, 33);
    CHECK(small && big && binary, 100);

    set_ccab(&ccab, "test.cab", 0x1234);
    HFCI fci = FCICreate(&fci_erf, fci_placed, cb_alloc, cb_free, fci_open, fci_read, fci_write,
                         fci_close, fci_seek, fci_delete, fci_tempfile, &ccab, 0);
    CHECK(fci != 0 && fci_erf.fError == 0, 101);
    CHECK(allocations == 1, 102);

    CHECK(FCIAddFile(fci, "small.txt", "small.txt", FALSE, fci_next, fci_status, fci_open_info, TCOMP_MSZIP), 103);
    CHECK(FCIAddFile(fci, "big.txt", "docs\\big.txt", FALSE, fci_next, fci_status, fci_open_info, TCOMP_MSZIP), 104);
    CHECK(FCIFlushFolder(fci, fci_next, fci_status), 105);
    CHECK(status_file == 2, 106);  // 48200 bytes make two blocks of at most 32768
    CHECK(FCIAddFile(fci, "data.bin", "data.bin", TRUE, fci_next, fci_status, fci_open_info, TCOMP_MSZIP), 107);

    // Error contract: an unsupported compression type and a missing source.
    CHECK(!FCIAddFile(fci, "small.txt", "again.txt", FALSE, fci_next, fci_status, fci_open_info, TCOMP_LZX_15), 108);
    CHECK(fci_erf.fError == 1 && fci_erf.erfOper == FCIERR_BAD_COMPR_TYPE, 109);
    CHECK(!FCIAddFile(fci, "missing.txt", "missing.txt", FALSE, fci_next, fci_status, fci_open_info, TCOMP_MSZIP), 110);
    CHECK(fci_erf.erfOper == FCIERR_OPEN_SRC && fci_erf.erfType == 2, 111);

    CHECK(FCIFlushCabinet(fci, FALSE, fci_next, fci_status), 112);
    CHECK(next_cabinet_calls == 0, 113);
    CHECK(placed_count == 3, 114);
    CHECK(same_string(placed_name[0], "small.txt") && placed_size[0] == (LONG)SMALL_SIZE, 115);
    CHECK(same_string(placed_name[1], "docs\\big.txt") && placed_size[1] == (LONG)BIG_SIZE, 116);
    CHECK(same_string(placed_name[2], "data.bin") && placed_size[2] == (LONG)BIN_SIZE, 117);
    CHECK(status_folder >= 2 && status_cabinet == 1, 118);

    struct memfile *cabinet = find_file("C:\\out\\test.cab");
    CHECK(cabinet != 0 && cabinet->size > 36 && cabinet->open == 0, 119);
    CHECK(cabinet->data[0] == 'M' && cabinet->data[1] == 'S' && cabinet->data[2] == 'C' && cabinet->data[3] == 'F', 120);
    CHECK(*(u32 *)(cabinet->data + 8) == cabinet->size, 121);
    CHECK(*(u16 *)(cabinet->data + 26) == 2 && *(u16 *)(cabinet->data + 28) == 3, 122);
    CHECK(find_file("T:\\fci0.tmp") == 0 && find_file("T:\\fci1.tmp") == 0, 123);
    // The compressed cabinet is much smaller than its text sources.
    CHECK(cabinet->size < BIG_SIZE / 2 + BIN_SIZE + 2000, 124);

    CHECK(FCIDestroy(fci) && !FCIDestroy(fci), 125);
    CHECK(allocations == 1 && frees == 1, 126);

    // A later member of a cabinet set cannot be written: refused, not chained.
    CCAB later;
    set_ccab(&later, "later.cab", 5);
    later.iCab = 3;
    fci_erf.fError = 0;
    CHECK(FCICreate(&fci_erf, fci_placed, cb_alloc, cb_free, fci_open, fci_read, fci_write,
                    fci_close, fci_seek, fci_delete, fci_tempfile, &later, 0) == 0, 127);
    CHECK(fci_erf.fError == 1 && fci_erf.erfOper == FCIERR_CAB_FORMAT_LIMIT, 128);
    CHECK(allocations == 1, 129);

    // FDI: identify, list and extract the cabinet.
    HFDI fdi = FDICreate(cb_alloc, cb_free, fdi_open, fdi_read, fdi_write, fdi_close, fdi_seek, -1, &fdi_erf);
    CHECK(fdi != 0, 130);
    INT_PTR hf = fdi_open("C:\\out\\test.cab", 0x8000, 0);
    CHECK(hf >= 0, 131);
    FDICABINETINFO info;
    zero_bytes(&info, sizeof(info));
    info.hasprev = 0x55;
    info.hasnext = 0x55;
    CHECK(FDIIsCabinet(fdi, hf, &info), 132);
    CHECK(info.cbCabinet == (LONG)cabinet->size && info.cFolders == 2 && info.cFiles == 3, 133);
    CHECK(info.setID == 0x1234 && info.iCabinet == 0, 134);
    CHECK(info.fReserve == 0 && info.hasprev == 0 && info.hasnext == 0, 135);
    CHECK(fdi_close(hf) == 0, 136);

    // A file that is not a cabinet.
    hf = fdi_open("small.txt", 0x8000, 0);
    CHECK(hf >= 0, 137);
    CHECK(!FDIIsCabinet(fdi, hf, &info) && fdi_erf.erfOper == FDIERROR_NOT_A_CABINET, 138);
    CHECK(fdi_close(hf) == 0, 139);

    zero_bytes(&notes, sizeof(notes));
    notes.date_ok = 1;
    notes.attribs_ok = 1;
    CHECK(FDICopy(fdi, "test.cab", "C:\\out\\", 0, fdi_notify, 0, &notes), 140);
    CHECK(notes.infos == 1 && notes.copies == 3 && notes.closes == 3 && notes.failures == 0, 141);
    CHECK(notes.set_id == 0x1234 && notes.cabinet_size == (i32)cabinet->size && notes.path_ok, 142);
    CHECK(notes.date_ok && notes.attribs_ok, 143);
    CHECK(extracted_matches("small.txt", small), 144);
    CHECK(extracted_matches("docs\\big.txt", big), 145);
    CHECK(extracted_matches("data.bin", binary), 146);

    // Skipping every file succeeds without creating any; aborting fails.
    for (u32 i = 0; i < MAX_FILES; i++) {
        if (files[i].used && files[i].name[0] == 'X') files[i].used = 0;
    }
    zero_bytes(&notes, sizeof(notes));
    notes.skip_all = 1;
    CHECK(FDICopy(fdi, "test.cab", "C:\\out\\", 0, fdi_notify, 0, &notes), 150);
    CHECK(notes.copies == 3 && notes.closes == 0, 151);
    CHECK(find_file("X:\\small.txt") == 0, 152);
    zero_bytes(&notes, sizeof(notes));
    notes.abort_at_copy = 1;
    CHECK(!FDICopy(fdi, "test.cab", "C:\\out\\", 0, fdi_notify, 0, &notes), 153);
    CHECK(fdi_erf.erfOper == FDIERROR_USER_ABORT && fdi_erf.fError == 1 && notes.copies == 1, 154);
    CHECK(!FDICopy(fdi, "absent.cab", "C:\\out\\", 0, fdi_notify, 0, &notes), 155);
    CHECK(fdi_erf.erfOper == FDIERROR_CABINET_NOT_FOUND, 156);

    CHECK(FDIDestroy(fdi) && !FDIDestroy(fdi), 157);
    CHECK(allocations == 2 && frees == 2, 158);
    CHECK(open_handles == 0, 159);
    return 0;
}

// A cabinet with no compression from a source the guest does not open itself
// (the loader's synthetic drive), then one more cabinet through the
// next-cabinet routine.
static u32 scenario_default_source(void) {
    set_ccab(&ccab, "vfs.cab", 7);
    HFCI fci = FCICreate(&fci_erf, fci_placed, cb_alloc, cb_free, fci_open, fci_read, fci_write,
                         fci_close, fci_seek, fci_delete, fci_tempfile, &ccab, 0);
    CHECK(fci != 0, 170);
    u32 placed_before = placed_count;
    CHECK(FCIAddFile(fci, "C:\\src\\vfs.txt", "vfs.txt", FALSE, fci_next, fci_status, 0, TCOMP_NONE), 171);
    CHECK(FCIFlushCabinet(fci, TRUE, fci_next, fci_status), 172);
    CHECK(next_cabinet_calls == 1 && placed_count == placed_before + 1, 173);
    CHECK(FCIDestroy(fci), 174);

    struct memfile *cabinet = find_file("C:\\out\\vfs.cab");
    CHECK(cabinet != 0 && cabinet->size == 36 + 8 + 16 + 8 + 8 + VFS_SIZE, 175);  // one folder, one file, one block, stored
    HFDI fdi = FDICreate(cb_alloc, cb_free, fdi_open, fdi_read, fdi_write, fdi_close, fdi_seek, -1, &fdi_erf);
    CHECK(fdi != 0, 176);
    zero_bytes(&notes, sizeof(notes));
    notes.date_ok = 0;
    CHECK(FDICopy(fdi, "vfs.cab", "C:\\out\\", 0, fdi_notify, 0, &notes), 177);
    CHECK(notes.copies == 1 && notes.closes == 1 && notes.set_id == 7, 178);
    struct memfile *got = find_file("X:\\vfs.txt");
    CHECK(got != 0 && got->size == VFS_SIZE, 179);
    for (u32 i = 0; i < VFS_SIZE; i++) {
        if (got->data[i] != (u8)(i * 7u + 3u)) return 180;
    }
    CHECK(FDIDestroy(fdi), 181);
    CHECK(open_handles == 0 && allocations == frees, 182);
    return 0;
}

static u32 scenario_compression_api(void) {
    static u8 input[2048];
    static u8 packed[4096];
    static u8 output[2048];
    static const DWORD algorithms[4] = {
        COMPRESS_ALGORITHM_MSZIP, COMPRESS_ALGORITHM_XPRESS,
        COMPRESS_ALGORITHM_XPRESS_HUFF, COMPRESS_ALGORITHM_LZMS,
    };
    for (u32 i = 0; i < sizeof(input); i++) input[i] = (u8)((i * 37u + (i / 11u)) & 0xffu);
    for (u32 a = 0; a < 4; a++) {
        COMPRESSOR_HANDLE compressor = 0;
        DECOMPRESSOR_HANDLE decompressor = 0;
        SIZE_T produced = 0;
        SIZE_T got = 0;
        CHECK(CreateCompressor(algorithms[a], 0, &compressor) && compressor, 200 + a);
        CHECK(Compress(compressor, input, sizeof(input), packed, sizeof(packed), &produced), 210 + a);
        CHECK(produced > 0 && produced <= sizeof(packed), 220 + a);
        CHECK(CreateDecompressor(algorithms[a], 0, &decompressor) && decompressor, 230 + a);
        zero_bytes(output, sizeof(output));
        CHECK(Decompress(decompressor, packed, produced, output, sizeof(output), &got), 240 + a);
        CHECK(got == sizeof(input) && same_bytes(output, input, sizeof(input)), 250 + a);
        CHECK(CloseCompressor(compressor) && CloseDecompressor(decompressor), 260 + a);
    }
    return 0;
}

// Save a cabinet built through FCI to the loader's synthetic drive, so the test
// harness can read it with tools the guest did not use.
static u32 export_file(const char *memory_name, const char *drive_path, u32 base) {
    struct memfile *f = find_file(memory_name);
    CHECK(f != 0, base);
    HANDLE out = CreateFileA(drive_path, 0x40000000u, 0, 0, 2, 0x80, 0);
    CHECK(out != (HANDLE)(u64)0xffffffffffffffffull, base + 1);
    DWORD written = 0;
    CHECK(WriteFile(out, f->data, f->size, &written, 0) && written == f->size, base + 2);
    CHECK(CloseHandle(out), base + 3);
    return 0;
}

static u32 export_cabinets(void) {
    if (!CreateDirectoryA("C:\\export", 0) && GetLastError() != 183) return 270;
    u32 code = export_file("C:\\out\\test.cab", "C:\\export\\test.cab", 271);
    if (code) return code;
    return export_file("C:\\out\\vfs.cab", "C:\\export\\vfs.cab", 275);
}

void entry(void) {
    u32 code = scenario_fci_fdi();
    if (!code) code = scenario_default_source();
    if (!code) code = scenario_compression_api();
    if (!code) code = export_cabinets();
    exit_code(code);
}
