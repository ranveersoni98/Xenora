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

typedef void (*QueueQuery)(Object *, void *);

static void check_query(Object *queue, const QueueDesc *creation, u8 empty, u8 until_auto, u32 code) {
    for (u32 extended = 0; extended <= 1; ++extended) {
        QueueQuery query = (void *)queue->vtable[extended ? 13 : 11];
        _Alignas(8) volatile u8 bytes[56];
        const u32 counts = extended ? 32 : 24;
        const u32 size = counts + 8;
        const u64 name = (u64)creation->name;
        for (u32 i = 0; i < sizeof(bytes); ++i) bytes[i] = 0xa5;
        query(queue, (void *)&bytes[8]);
        for (u32 i = 0; i < sizeof(bytes); ++i) {
            u8 expected = 0xa5;
            if (i >= 8 && i < size + 8) {
                const u32 at = i - 8;
                expected = 0;
                if (at == 0) expected = (u8)creation->source;
                if (at == 8) expected = (u8)creation->capacity;
                if (at == 10) expected = (u8)creation->priority;
                if (at >= 16 && at < 24) expected = (u8)(name >> ((at - 16) * 8));
                if (extended && at == 24) expected = (u8)creation->options;
                if (at == counts) expected = empty;
                if (at == counts + 2) expected = until_auto;
            }
            CHECK(bytes[i] == expected, code + extended);
        }
    }
}

static const QueueDesc auto_desc = {
    .source = 1, .capacity = 5, .priority = -1, .name = "auto",
};
static const QueueDesc manual_desc = {
    .source = 1, .capacity = 2, .priority = 2, .name = "manual", .options = 1,
};
static const Request tagged = {
    .options = 1ull << 22, .destination = (u8 *)copy_output, .output_size = sizeof(copy_output),
    .source = payload, .input_size = sizeof(payload), .tag = 7,
};

void query_entry(void) {
    const u8 zero[sizeof(payload)] = {0};
    Object *factory = 0, *automatic = 0, *manual = 0;
    CHECK(DStorageGetFactory(iunknown, &factory) == 0 && factory, 61);
    u32 (*create_queue)(Object *, const QueueDesc *, const u8 *, Object **) =
        (void *)factory->vtable[10];
    CHECK(create_queue(factory, &auto_desc, iunknown, &automatic) == 0 && automatic, 62);
    CHECK(create_queue(factory, &manual_desc, iunknown, &manual) == 0 && manual, 63);
    void (*enqueue)(Object *, const Request *) = (void *)automatic->vtable[3];
    void (*submit)(Object *) = (void *)automatic->vtable[6];
    void (*cancel)(Object *, u64, u64) = (void *)automatic->vtable[7];
    u32 (*release)(Object *) = (void *)automatic->vtable[2];

    // Usable capacity is capacity-1: empty = 4 - depth. Nothing runs
    // before Submit (no auto-submit at any count); the enqueue that
    // would overflow depth 4 drains the pending queue first.
    // until_auto reports capacity - depth for this queue.
    check_query(automatic, &auto_desc, 4, 5, 64);
    enqueue(automatic, &tagged);
    enqueue(automatic, &copy);
    check_query(automatic, &auto_desc, 2, 3, 66);
    cancel(automatic, ~(u64)0, tagged.tag);
    check_query(automatic, &auto_desc, 3, 4, 68);
    enqueue(automatic, &copy);
    CHECK(matches(copy_output, zero), 70);
    enqueue(automatic, &copy);
    enqueue(automatic, &copy);
    CHECK(matches(copy_output, zero), 71);
    check_query(automatic, &auto_desc, 0, 1, 72);
    enqueue(automatic, &copy);
    CHECK(matches(copy_output, payload), 88);
    submit(automatic);
    check_query(automatic, &auto_desc, 4, 5, 74);

    check_query(manual, &manual_desc, 1, 0, 76);
    enqueue(manual, &tagged);
    check_query(manual, &manual_desc, 0, 0, 78);
    enqueue(manual, &copy);
    check_query(manual, &manual_desc, 0, 0, 80);
    cancel(manual, ~(u64)0, tagged.tag);
    check_query(manual, &manual_desc, 0, 0, 82);
    submit(manual);
    check_query(manual, &manual_desc, 1, 0, 84);

    CHECK(release(automatic) == 0 && release(manual) == 0, 86);
    CHECK(((u32 (*)(Object *))factory->vtable[2])(factory) == 0, 87);
    ExitProcess(0);
}

static const u16 reuse_path[] = {'C', ':', '\\', 'd', 's', '-', 'r', 'e', 'u', 's', 'e', '.', 'r', 'p', 'f', 0};
static volatile u8 shared_output[] = {0xa5, 0xa5, 0xa5, 0xa5};
static volatile u8 other_output[] = {0xa5, 0xa5, 0xa5, 0xa5};

void reuse_entry(void) {
    const u8 sentinel[] = {0xa5, 0xa5, 0xa5, 0xa5};
    const u8 second[] = {0x4a, 0x55, 0x00, 0xd1};
    const u8 third[] = {0x8e, 0xf3, 0x2d, 0xff};
    Object *factory = 0, *queue = 0, *status = 0, *file = 0;
    CHECK(DStorageGetFactory(iunknown, &factory) == 0 && factory, 90);
    u32 (*open_file)(Object *, const u16 *, const u8 *, Object **) = (void *)factory->vtable[4];
    u32 (*create_status)(Object *, u32, const char *, const u8 *, Object **) = (void *)factory->vtable[5];
    u32 (*create_queue)(Object *, const QueueDesc *, const u8 *, Object **) = (void *)factory->vtable[10];
    CHECK(open_file(factory, reuse_path, iunknown, &file) == 0 && file, 91);
    CHECK(create_status(factory, 1, 0, iunknown, &status) == 0 && status, 92);
    CHECK(create_queue(factory, &file_desc, iunknown, &queue) == 0 && queue, 93);

    void (*enqueue)(Object *, const Request *) = (void *)queue->vtable[3];
    void (*enqueue_status)(Object *, Object *, u32) = (void *)queue->vtable[4];
    void (*submit)(Object *) = (void *)queue->vtable[6];
    void (*close)(Object *) = (void *)queue->vtable[8];
    void (*enqueue_event)(Object *, HANDLE) = (void *)queue->vtable[12];
    _Bool (*is_complete)(Object *, u32) = (void *)status->vtable[3];
    u32 (*get_hresult)(Object *, u32) = (void *)status->vtable[4];
    HANDLE event = CreateEventW(0, 0, 0, 0);
    CHECK(event, 94);

    Request request = {
        .destination = (u8 *)shared_output, .output_size = sizeof(shared_output),
        .source = (const u8 *)file, .input_size = sizeof(shared_output),
    };
    enqueue(queue, &request);
    request.file_offset = 4;
    enqueue(queue, &request);
    // This would overlap the last byte of the file, but cannot fill the request.
    request.file_offset = 11;
    enqueue(queue, &request);
    request.file_offset = 8;
    request.destination = (u8 *)other_output;
    enqueue(queue, &request);
    CHECK(((u32 (*)(Object *))file->vtable[2])(file) == 0, 95);

    enqueue_status(queue, status, 0);
    enqueue_event(queue, event);
    CHECK(WaitForSingleObject(event, 0) == 258, 96);
    CHECK(!is_complete(status, 0) && get_hresult(status, 0) == 0x8000000a, 97);
    CHECK(matches(shared_output, sentinel) && matches(other_output, sentinel), 98);

    submit(queue);
    CHECK(WaitForSingleObject(event, 0) == 0, 99);
    CHECK(matches(shared_output, second) && matches(other_output, third), 100);
    CHECK(is_complete(status, 0) && get_hresult(status, 0) == 0x80004005, 101);
    CHECK(WaitForSingleObject(event, 0) == 258, 102);

    close(queue);
    CHECK(((u32 (*)(Object *))queue->vtable[2])(queue) == 0, 103);
    CHECK(((u32 (*)(Object *))status->vtable[2])(status) == 0, 104);
    CHECK(((u32 (*)(Object *))factory->vtable[2])(factory) == 0, 105);
    CHECK(CloseHandle(event), 106);
    ExitProcess(0);
}
