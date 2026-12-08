// SPDX-License-Identifier: GPL-3.0-or-later
// Authored regression for Xenora's experimental guest storage layout.
// This does not declare either the PC or Xbox DirectStorage queue identity.
typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;
typedef void *HANDLE;

typedef struct Object {
    const void *const *vtable;
} Object;

typedef struct QueueDesc {
    u64 source;
    u16 capacity;
    signed char priority;
    u8 reserved[5];
    const char *name;
    u64 options;
} QueueDesc;

typedef struct Request {
    u64 options;
    u8 *destination;
    u64 page_offset;
    u32 output_size;
    u32 reserved;
    const u8 *source;
    u64 file_offset;
    u32 input_size;
    u32 intermediate_size;
    u64 tag;
    const char *name;
} Request;

_Static_assert(sizeof(QueueDesc) == 32, "synthetic extended queue descriptor size");
_Static_assert(sizeof(Request) == 72, "synthetic memory request size");

__declspec(dllimport) u32 DStorageGetFactory(const u8 *, Object **);
__declspec(dllimport) HANDLE CreateEventW(void *, int, int, const u16 *);
__declspec(dllimport) u32 WaitForSingleObject(HANDLE, u32);
__declspec(dllimport) int ResetEvent(HANDLE);
__declspec(dllimport) int CloseHandle(HANDLE);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);

#define CHECK(expr, code) do { if (!(expr)) ExitProcess(code); } while (0)

static const u8 iunknown[16] = {0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46};
static const QueueDesc desc = {.source = 1, .capacity = 8, .options = 1};
static const u8 payload[] = {0x13, 0x00, 0xf2, 0x76};
static const u8 bad_zlib[] = {0x78, 0x9c, 0xff, 0xff};
static volatile u8 copy_output[sizeof(payload)];
static volatile u8 failed_output[sizeof(payload)];
static const Request copy = {
    .options = 1ull << 22, .destination = (u8 *)copy_output, .output_size = sizeof(copy_output),
    .source = payload, .input_size = sizeof(payload),
};
static const Request malformed = {
    .options = (1ull << 22) | 1, .destination = (u8 *)failed_output, .output_size = sizeof(failed_output),
    .source = bad_zlib, .input_size = sizeof(bad_zlib),
};

static int matches(const volatile u8 *actual, const u8 *expected) {
    for (u32 i = 0; i < sizeof(payload); ++i) {
        if (actual[i] != expected[i]) return 0;
    }
    return 1;
}

void entry(void) {
    const u32 pending = 0x8000000a, failed = 0x80004005, timeout = 258;
    const u8 zero[sizeof(payload)] = {0};
    Object *factory = 0, *queue = 0, *status = 0;
    CHECK(DStorageGetFactory(iunknown, &factory) == 0 && factory, 10);
    u32 (*create_status)(Object *, u32, const char *, const u8 *, Object **) =
        (void *)factory->vtable[5];
    u32 (*create_queue)(Object *, const QueueDesc *, const u8 *, Object **) =
        (void *)factory->vtable[10];
    CHECK(create_status(factory, 2, 0, iunknown, &status) == 0 && status, 11);
    CHECK(create_queue(factory, &desc, iunknown, &queue) == 0 && queue, 12);

    void (*enqueue_request)(Object *, const Request *) = (void *)queue->vtable[3];
    void (*enqueue_status)(Object *, Object *, u32) = (void *)queue->vtable[4];
    void (*submit)(Object *) = (void *)queue->vtable[6];
    void (*close)(Object *) = (void *)queue->vtable[8];
    void (*enqueue_event)(Object *, HANDLE) = (void *)queue->vtable[12];
    _Bool (*is_complete)(Object *, u32) = (void *)status->vtable[3];
    u32 (*get_hresult)(Object *, u32) = (void *)status->vtable[4];
    u32 (*release_queue)(Object *) = (void *)queue->vtable[2];
    u32 (*release_status)(Object *) = (void *)status->vtable[2];
    u32 (*release_factory)(Object *) = (void *)factory->vtable[2];

    HANDLE automatic = CreateEventW(0, 0, 0, 0);
    HANDLE manual = CreateEventW(0, 1, 0, 0);
    CHECK(automatic && manual, 13);
    enqueue_request(queue, &copy);
    enqueue_status(queue, status, 0);
    enqueue_event(queue, automatic);
    enqueue_request(queue, &malformed);
    enqueue_event(queue, manual);
    enqueue_status(queue, status, 1);
    CHECK(WaitForSingleObject(automatic, 0) == timeout, 14);
    CHECK(WaitForSingleObject(manual, 0) == timeout, 15);
    CHECK(!is_complete(status, 0) && get_hresult(status, 0) == pending, 16);
    CHECK(!is_complete(status, 1) && get_hresult(status, 1) == pending, 17);
    CHECK(matches(copy_output, zero), 18);

    submit(queue);
    CHECK(WaitForSingleObject(automatic, 0) == 0, 19);
    CHECK(matches(copy_output, payload), 20);
    CHECK(is_complete(status, 0) && get_hresult(status, 0) == 0, 21);
    CHECK(WaitForSingleObject(automatic, 0) == timeout, 22);
    CHECK(WaitForSingleObject(manual, 0) == 0, 23);
    CHECK(matches(failed_output, zero), 24);
    CHECK(is_complete(status, 1) && get_hresult(status, 1) == failed, 25);
    CHECK(WaitForSingleObject(manual, 0) == 0, 26);
    CHECK(ResetEvent(manual) && WaitForSingleObject(manual, 0) == timeout, 27);

    enqueue_event(queue, manual);
    CHECK(WaitForSingleObject(manual, 0) == timeout, 28);
    close(queue);
    CHECK(WaitForSingleObject(manual, 0) == timeout, 29);
    CHECK(release_queue(queue) == 0 && release_status(status) == 0, 30);
    CHECK(release_factory(factory) == 0, 31);
    CHECK(CloseHandle(automatic) && CloseHandle(manual), 32);
    ExitProcess(0);
}

__declspec(dllimport) HANDLE CreateFileW(const u16 *, u32, u32, void *, u32, u32, HANDLE);
__declspec(dllimport) int WriteFile(HANDLE, const void *, u32, u32 *, void *);
__declspec(dllimport) int DeleteFileW(const u16 *);

static const u16 file_path[] = {'C', ':', '\\', 'd', 's', '-', 'e', 'v', 'e', 'n', 't', 's', '.', 'b', 'i', 'n', 0};
static const u8 file_bytes[] = {
    0x31, 0x00, 0xe7, 0x53,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    // RFC 1950 stream for the four bytes in decoded[], generated with Python zlib.
    0x78, 0x9c, 0xf3, 0x0a, 0x65, 0xb8, 0x08, 0x00, 0x02, 0xfc, 0x01, 0x71,
};
static const u8 decoded[] = {0x4a, 0x55, 0x00, 0xd1};
static const QueueDesc file_desc = {.capacity = 8, .options = 1};
static volatile u8 plain_output[sizeof(decoded)], decoded_output[sizeof(decoded)];
static Request plain_read = {
    .destination = (u8 *)plain_output, .output_size = sizeof(plain_output),
    .input_size = sizeof(plain_output),
};
static Request compressed_read = {
    .options = 1, .destination = (u8 *)decoded_output, .output_size = sizeof(decoded_output),
    .file_offset = 16, .input_size = sizeof(file_bytes) - 16,
};

void file_entry(void) {
    const u8 zero[sizeof(decoded)] = {0};
    u32 written = 0;
    HANDLE asset = CreateFileW(file_path, 0x40000000, 0, 0, 1, 0x80, 0);
    CHECK(asset && asset != (HANDLE)-1, 40);
    CHECK(WriteFile(asset, file_bytes, sizeof(file_bytes), &written, 0) && written == sizeof(file_bytes), 41);
    CHECK(CloseHandle(asset), 42);

    Object *factory = 0, *queue = 0, *status = 0, *file = 0;
    CHECK(DStorageGetFactory(iunknown, &factory) == 0 && factory, 43);
    u32 (*open_file)(Object *, const u16 *, const u8 *, Object **) = (void *)factory->vtable[4];
    u32 (*create_status)(Object *, u32, const char *, const u8 *, Object **) = (void *)factory->vtable[5];
    u32 (*create_queue)(Object *, const QueueDesc *, const u8 *, Object **) = (void *)factory->vtable[10];
    CHECK(open_file(factory, file_path, iunknown, &file) == 0 && file, 44);
    CHECK(create_status(factory, 1, 0, iunknown, &status) == 0 && status, 45);
    CHECK(create_queue(factory, &file_desc, iunknown, &queue) == 0 && queue, 46);

    void (*enqueue_request)(Object *, const Request *) = (void *)queue->vtable[3];
    void (*enqueue_status)(Object *, Object *, u32) = (void *)queue->vtable[4];
    void (*submit)(Object *) = (void *)queue->vtable[6];
    void (*close)(Object *) = (void *)queue->vtable[8];
    void (*enqueue_event)(Object *, HANDLE) = (void *)queue->vtable[12];
    _Bool (*is_complete)(Object *, u32) = (void *)status->vtable[3];
    u32 (*get_hresult)(Object *, u32) = (void *)status->vtable[4];
    u32 (*release)(Object *) = (void *)file->vtable[2];
    HANDLE event = CreateEventW(0, 0, 0, 0);
    CHECK(event, 47);
    plain_read.source = compressed_read.source = (const u8 *)file;
    enqueue_request(queue, &plain_read);
    enqueue_request(queue, &compressed_read);
    CHECK(release(file) == 0, 48);
    CHECK(DeleteFileW(file_path), 49);
    enqueue_status(queue, status, 0);
    enqueue_event(queue, event);
    CHECK(WaitForSingleObject(event, 0) == 258, 50);
    CHECK(!is_complete(status, 0) && get_hresult(status, 0) == 0x8000000a, 51);
    CHECK(matches(plain_output, zero) && matches(decoded_output, zero), 52);

    submit(queue);
    CHECK(WaitForSingleObject(event, 0) == 0, 53);
    CHECK(matches(plain_output, file_bytes) && matches(decoded_output, decoded), 54);
    CHECK(is_complete(status, 0) && get_hresult(status, 0) == 0, 55);
    CHECK(WaitForSingleObject(event, 0) == 258, 56);
    close(queue);
    CHECK(((u32 (*)(Object *))queue->vtable[2])(queue) == 0, 57);
    CHECK(((u32 (*)(Object *))status->vtable[2])(status) == 0, 58);
    CHECK(((u32 (*)(Object *))factory->vtable[2])(factory) == 0, 59);
    CHECK(CloseHandle(event), 60);
    ExitProcess(0);
}
