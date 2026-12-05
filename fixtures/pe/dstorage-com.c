// SPDX-License-Identifier: GPL-3.0-or-later

// Original freestanding PE32+ witness for the guest DirectStorage COM subset.
// Layouts and identifiers are transcribed from the MIT-licensed public
// Microsoft DirectStorage dstorage.h/dstorageerr.h headers. Everything this
// program loads is generated or written by the program itself on the synthetic
// C: drive; no host file is opened by the guest.

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;
typedef int i32;
typedef signed char i8;

#define IMPORT __declspec(dllimport)
struct Guid;
#define CHECK(condition) do { if (!(condition)) ExitProcess(__LINE__); } while (0)
#define STATIC_ASSERT(name, expression) typedef char name[(expression) ? 1 : -1]

IMPORT i32 DStorageGetFactory(const struct Guid *riid, void **ppv);
IMPORT i32 DStorageSetConfiguration(const void *configuration);
IMPORT u64 CreateFileW(const u16 *path, u32 access, u32 share, void *security,
                       u32 disposition, u32 flags, u64 template);
IMPORT i32 WriteFile(u64 file, const void *buffer, u32 length, u32 *written,
                     void *overlapped);
IMPORT i32 CloseHandle(u64 handle);
IMPORT u64 CreateEventW(void *attributes, i32 manual_reset, i32 initial_state,
                        const u16 *name);
IMPORT u32 WaitForSingleObject(u64 handle, u32 milliseconds);
IMPORT i32 ResetEvent(u64 handle);
IMPORT __declspec(noreturn) void ExitProcess(u32 status);

struct Guid {
    u32 data1;
    u16 data2;
    u16 data3;
    u8 data4[8];
};

static const struct Guid IID_FACTORY = {
    0x6924ea0c, 0xc3cd, 0x4826,
    {0xb1, 0x0a, 0xf6, 0x4f, 0x4e, 0xd9, 0x27, 0xc1}};
static const struct Guid IID_QUEUE1 = {
    0xdd2f482c, 0x5eff, 0x41e8,
    {0x9c, 0x9e, 0xd2, 0x37, 0x4b, 0x27, 0x81, 0x28}};
static const struct Guid IID_FILE = {
    0x5de95e7b, 0x955a, 0x4868,
    {0xa7, 0x3c, 0x24, 0x3b, 0x29, 0xf4, 0xb8, 0xda}};
static const struct Guid IID_STATUS = {
    0x82397587, 0x7cd5, 0x453b,
    {0xa0, 0x2e, 0x31, 0x37, 0x9b, 0xd6, 0x46, 0x56}};
static const struct Guid IID_UNKNOWN = {
    0, 0, 0, {0xc0, 0, 0, 0, 0, 0, 0, 0x46}};

struct QueueDesc {
    u64 source_type;
    u16 capacity;
    i8 priority;
    u8 padding[5];
    const char *name;
    void *device;
};
STATIC_ASSERT(queue_desc_size, sizeof(struct QueueDesc) == 32);

struct RequestOptions {
    u64 compression_and_reserved;
    u64 source_destination_and_reserved;
};
STATIC_ASSERT(request_options_size, sizeof(struct RequestOptions) == 16);

union Source {
    struct {
        void *source;
        u64 offset;
        u32 size;
        u32 padding;
    } file;
    struct {
        const void *source;
        u32 size;
        u32 padding;
    } memory;
};
STATIC_ASSERT(source_size, sizeof(union Source) == 24);

struct Destination {
    void *buffer;
    u32 size;
    u32 padding;
    u8 reserved[40];
};
STATIC_ASSERT(destination_size, sizeof(struct Destination) == 56);

struct Request {
    struct RequestOptions options;
    union Source source;
    struct Destination destination;
    u32 uncompressed_size;
    u32 padding;
    u64 cancellation_tag;
    const char *name;
};
STATIC_ASSERT(request_size, sizeof(struct Request) == 120);

struct ErrorRecord {
    u32 failure_count;
    u32 padding;
    i32 hresult;
    i32 command_type;
    u8 parameters[704];
};
STATIC_ASSERT(error_record_size, sizeof(struct ErrorRecord) == 720);

struct FileInformation {
    u32 attributes;
    u32 creation_low;
    u32 creation_high;
    u32 access_low;
    u32 access_high;
    u32 write_low;
    u32 write_high;
    u32 volume;
    u32 size_high;
    u32 size_low;
    u32 links;
    u32 index_high;
    u32 index_low;
};
STATIC_ASSERT(file_information_size, sizeof(struct FileInformation) == 52);

struct QueueInfo {
    struct QueueDesc desc;
    u16 empty_slots;
    u16 until_auto_submit;
    u8 padding[4];
};
STATIC_ASSERT(queue_info_size, sizeof(struct QueueInfo) == 40);

struct Factory;
struct Queue;
struct File;
struct Status;

struct FactoryVtbl {
    i32 (*QueryInterface)(struct Factory *, const struct Guid *, void **);
    u32 (*AddRef)(struct Factory *);
    u32 (*Release)(struct Factory *);
    i32 (*CreateQueue)(struct Factory *, const struct QueueDesc *,
                       const struct Guid *, void **);
    i32 (*OpenFile)(struct Factory *, const u16 *, const struct Guid *, void **);
    i32 (*CreateStatusArray)(struct Factory *, u32, const char *,
                             const struct Guid *, void **);
    void (*SetDebugFlags)(struct Factory *, u32);
    i32 (*SetStagingBufferSize)(struct Factory *, u32);
};
struct Factory {
    const struct FactoryVtbl *vtbl;
};

struct QueueVtbl {
    i32 (*QueryInterface)(struct Queue *, const struct Guid *, void **);
    u32 (*AddRef)(struct Queue *);
    u32 (*Release)(struct Queue *);
    void (*EnqueueRequest)(struct Queue *, const struct Request *);
    void (*EnqueueStatus)(struct Queue *, struct Status *, u32);
    void (*EnqueueSignal)(struct Queue *, void *, u64);
    void (*Submit)(struct Queue *);
    void (*CancelRequestsWithTag)(struct Queue *, u64, u64);
    void (*Close)(struct Queue *);
    u64 (*GetErrorEvent)(struct Queue *);
    void (*RetrieveErrorRecord)(struct Queue *, struct ErrorRecord *);
    void (*Query)(struct Queue *, struct QueueInfo *);
    void (*EnqueueSetEvent)(struct Queue *, u64);
};
struct Queue {
    const struct QueueVtbl *vtbl;
};

struct FileVtbl {
    i32 (*QueryInterface)(struct File *, const struct Guid *, void **);
    u32 (*AddRef)(struct File *);
    u32 (*Release)(struct File *);
    void (*Close)(struct File *);
    i32 (*GetFileInformation)(struct File *, struct FileInformation *);
};
struct File {
    const struct FileVtbl *vtbl;
};

struct StatusVtbl {
    i32 (*QueryInterface)(struct Status *, const struct Guid *, void **);
    u32 (*AddRef)(struct Status *);
    u32 (*Release)(struct Status *);
    u8 (*IsComplete)(struct Status *, u32);
    i32 (*GetHResult)(struct Status *, u32);
};
struct Status {
    const struct StatusVtbl *vtbl;
};

#define S_OK 0
#define E_NOTIMPL 0x80004001
#define E_NOINTERFACE 0x80004002
#define E_POINTER 0x80004003
#define E_INVALIDARG 0x80070057
#define E_OUTOFMEMORY 0x8007000e
#define E_PENDING 0x8000000a
#define E_DSTORAGE_INVALID_QUEUE_CAPACITY 0x89240003
#define E_DSTORAGE_INVALID_QUEUE_PRIORITY 0x89240013
#define E_DSTORAGE_QUEUE_CLOSED 0x89240010
#define E_DSTORAGE_STAGING_BUFFER_LOCKED 0x8924001f
#define E_DSTORAGE_INVALID_STAGING_BUFFER_SIZE 0x89240020
#define E_DSTORAGE_INVALID_STATUS_ARRAY 0x89240023
#define E_DSTORAGE_INVALID_FILE_OFFSET 0x8924001a
#define E_DSTORAGE_FILE_NOT_OPEN 0x8924000b
#define E_DSTORAGE_DECOMPRESSION_ERROR 0x89240030

#define COMPRESSION_NONE 0
#define COMPRESSION_ZLIB 0x81
#define COMPRESSION_LZ4 0x82
#define COMPRESSION_LZ4_FRAME 0x83
#define SOURCE_FILE 0
#define SOURCE_MEMORY 1
#define DESTINATION_MEMORY 0

#define GENERIC_READ 0x80000000u
#define GENERIC_WRITE 0x40000000u
#define CREATE_ALWAYS 2u
#define WAIT_OBJECT_0 0u
#define PAGE 64u

static u8 plain[PAGE];
static u8 zlib_data[PAGE + 32];
static u8 lz4_data[PAGE + 32];
static u8 lz4_frame_data[PAGE + 32];
static u8 corrupt_data[PAGE + 32];
static u8 memory_plain[PAGE];
static u8 memory_zlib[PAGE];
static u8 memory_lz4[PAGE];
static u8 memory_frame[PAGE];
static u8 memory_cancelled[PAGE];
static u8 file_plain[PAGE];
static u8 file_zlib[PAGE];
static u8 file_lz4[PAGE];
static u8 file_negative[PAGE];
static struct Request request;
static struct QueueDesc queue_desc;
static struct QueueInfo queue_info;
static struct ErrorRecord error_record;
static struct FileInformation file_information;
static u32 zlib_length;
static u32 lz4_length;
static u32 lz4_frame_length;
static u32 corrupt_length;

static const u16 path_plain[] = L"C:\\plain.bin";
static const u16 path_zlib[] = L"C:\\zlib.bin";
static const u16 path_lz4[] = L"C:\\lz4.bin";
static const u16 path_escape[] = L"C:\\..\\..\\Windows\\System32\\drivers\\etc\\hosts";

static void fill(u8 *target, u32 length, u8 value) {
    for (u32 index = 0; index < length; index++)
        target[index] = value;
}

static void copy(u8 *target, const u8 *source, u32 length) {
    for (u32 index = 0; index < length; index++)
        target[index] = source[index];
}

static u32 equal(const u8 *left, const u8 *right, u32 length) {
    for (u32 index = 0; index < length; index++)
        if (left[index] != right[index])
            return 0;
    return 1;
}

static u32 adler32(const u8 *data, u32 length) {
    u32 a = 1;
    u32 b = 0;
    for (u32 index = 0; index < length; index++) {
        a = (a + data[index]) % 65521u;
        b = (b + a) % 65521u;
    }
    return (b << 16) | a;
}

static u32 make_zlib(u8 *target, const u8 *source, u32 length) {
    u32 at = 0;
    CHECK(length <= 65535u);
    target[at++] = 0x78;
    target[at++] = 0x01;
    target[at++] = 0x01; // final stored DEFLATE block
    target[at++] = (u8)(length & 0xffu);
    target[at++] = (u8)(length >> 8);
    target[at++] = (u8)(~length & 0xffu);
    target[at++] = (u8)((~length >> 8) & 0xffu);
    copy(target + at, source, length);
    at += length;
    const u32 checksum = adler32(source, length);
    target[at++] = (u8)(checksum >> 24);
    target[at++] = (u8)(checksum >> 16);
    target[at++] = (u8)(checksum >> 8);
    target[at++] = (u8)checksum;
    return at;
}

static u32 make_lz4_literal(u8 *target, const u8 *source, u32 length) {
    u32 at = 0;
    if (length < 15u) {
        target[at++] = (u8)(length << 4);
    } else {
        target[at++] = 0xf0;
        u32 remaining = length - 15u;
        while (remaining >= 255u) {
            target[at++] = 255u;
            remaining -= 255u;
        }
        target[at++] = (u8)remaining;
    }
    copy(target + at, source, length);
    return at + length;
}

static u32 make_lz4_frame(u8 *target, const u8 *source, u32 length) {
    // Public LZ4 frame: magic, FLG=version 01 + independent blocks,
    // BD=64 KiB block size, HC=0x82, one uncompressed block, end mark.
    static const u8 header[7] = {0x04, 0x22, 0x4d, 0x18, 0x60, 0x40, 0x82};
    u32 at = 0;
    copy(target, header, 7);
    at = 7;
    const u32 block = length | 0x80000000u;
    target[at++] = (u8)block;
    target[at++] = (u8)(block >> 8);
    target[at++] = (u8)(block >> 16);
    target[at++] = (u8)(block >> 24);
    copy(target + at, source, length);
    at += length;
    target[at++] = 0;
    target[at++] = 0;
    target[at++] = 0;
    target[at++] = 0;
    return at;
}

static void write_file(const u16 *path, const u8 *data, u32 length) {
    const u64 file = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 0, 0,
                                 CREATE_ALWAYS, 0, 0);
    CHECK(file != 0 && file != ~0ull);
    u32 written = 0;
    CHECK(WriteFile(file, data, length, &written, 0));
    CHECK(written == length);
    CHECK(CloseHandle(file));
}

static void make_memory_request(const u8 *source, u32 source_length, u8 *destination,
                                u32 destination_length, u8 format,
                                u32 uncompressed, u64 tag) {
    request.options.compression_and_reserved = format;
    request.options.source_destination_and_reserved =
        (u64)SOURCE_MEMORY | ((u64)DESTINATION_MEMORY << 1);
    request.source.memory.source = source;
    request.source.memory.size = source_length;
    request.source.memory.padding = 0;
    request.destination.buffer = destination;
    request.destination.size = destination_length;
    request.destination.padding = 0;
    request.uncompressed_size = uncompressed;
    request.padding = 0;
    request.cancellation_tag = tag;
    request.name = 0;
}

static void make_file_request(struct File *file, u64 offset, u32 source_length,
                              u8 *destination, u32 destination_length, u8 format,
                              u32 uncompressed, u64 tag) {
    request.options.compression_and_reserved = format;
    request.options.source_destination_and_reserved =
        ((u64)SOURCE_FILE << 0) | ((u64)DESTINATION_MEMORY << 1);
    request.source.file.source = file;
    request.source.file.offset = offset;
    request.source.file.size = source_length;
    request.source.file.padding = 0;
    request.destination.buffer = destination;
    request.destination.size = destination_length;
    request.destination.padding = 0;
    request.uncompressed_size = uncompressed;
    request.padding = 0;
    request.cancellation_tag = tag;
    request.name = 0;
}

static void expect_error(struct Queue *queue, u32 expected_hresult, i32 expected_command) {
    fill((u8 *)&error_record, sizeof(error_record), 0xcc);
    queue->vtbl->RetrieveErrorRecord(queue, &error_record);
    CHECK(error_record.failure_count == 1);
    CHECK((u32)error_record.hresult == expected_hresult);
    CHECK(error_record.command_type == expected_command);
    error_record.failure_count = 0xdeadbeef;
    queue->vtbl->RetrieveErrorRecord(queue, &error_record);
    CHECK(error_record.failure_count == 0);
}

static void wait_and_check(struct Status *status, u32 index, u64 event) {
    CHECK(WaitForSingleObject(event, 1000) == WAIT_OBJECT_0);
    CHECK(status->vtbl->IsComplete(status, index) == 1);
    CHECK((u32)status->vtbl->GetHResult(status, index) == S_OK);
    CHECK(ResetEvent(event));
}

void entry(void) {
    fill(plain, PAGE, 0);
    for (u32 index = 0; index < PAGE; index++)
        plain[index] = (u8)(index * 37u + 11u);
    zlib_length = make_zlib(zlib_data, plain, PAGE);
    lz4_length = make_lz4_literal(lz4_data, plain, PAGE);
    lz4_frame_length = make_lz4_frame(lz4_frame_data, plain, PAGE);
    copy(corrupt_data, zlib_data, zlib_length);
    corrupt_length = zlib_length;
    corrupt_data[corrupt_length - 1] ^= 0xffu;

    write_file(path_plain, plain, PAGE);
    write_file(path_zlib, zlib_data, zlib_length);
    write_file(path_lz4, lz4_data, lz4_length);

    static u8 configuration[28];
    fill(configuration, sizeof(configuration), 0);
    CHECK((u32)DStorageSetConfiguration(configuration) == S_OK);
    configuration[0] = 100; // NumSubmitThreads outside the reviewed bound
    CHECK((u32)DStorageSetConfiguration(configuration) == E_INVALIDARG);
    configuration[0] = 0;
    CHECK((u32)DStorageSetConfiguration(configuration) == S_OK);

    struct Factory *factory = 0;
    CHECK((u32)DStorageGetFactory(&IID_FACTORY, (void **)&factory) == S_OK);
    CHECK(factory != 0);
    void *unknown = 0;
    CHECK((u32)factory->vtbl->QueryInterface(factory, &IID_UNKNOWN, &unknown) == S_OK);
    CHECK(unknown == (void *)factory);
    CHECK(factory->vtbl->Release(factory) == 1);
    CHECK(factory->vtbl->SetStagingBufferSize(factory, 1u << 20) == S_OK);
    CHECK(factory->vtbl->SetStagingBufferSize(factory, (64u << 20) + 1u)
          == (i32)E_DSTORAGE_INVALID_STAGING_BUFFER_SIZE);
    CHECK((u32)DStorageSetConfiguration(configuration)
          == (u32)E_DSTORAGE_STAGING_BUFFER_LOCKED);

    struct Status *invalid_status = 0;
    CHECK((u32)factory->vtbl->CreateStatusArray(factory, 0, 0, &IID_STATUS,
                                               (void **)&invalid_status)
          == E_DSTORAGE_INVALID_STATUS_ARRAY);
    CHECK(invalid_status == 0);
    struct Status *status = 0;
    CHECK((u32)factory->vtbl->CreateStatusArray(factory, 4, "witness", &IID_STATUS,
                                               (void **)&status) == S_OK);
    CHECK(status != 0);
    CHECK(status->vtbl->IsComplete(status, 0) == 0);
    CHECK((u32)status->vtbl->GetHResult(status, 0) == E_PENDING);
    CHECK((u32)status->vtbl->GetHResult(status, 99) == 0x89240015);

    queue_desc.source_type = SOURCE_MEMORY;
    queue_desc.capacity = 128;
    queue_desc.priority = 0;
    for (u32 index = 0; index < sizeof(queue_desc.padding); index++)
        queue_desc.padding[index] = 0;
    queue_desc.name = 0;
    queue_desc.device = 0;
    struct Queue *invalid_queue = 0;
    queue_desc.capacity = 64;
    CHECK((u32)factory->vtbl->CreateQueue(factory, &queue_desc, &IID_QUEUE1,
                                          (void **)&invalid_queue)
          == E_DSTORAGE_INVALID_QUEUE_CAPACITY);
    CHECK(invalid_queue == 0);
    queue_desc.capacity = 128;
    queue_desc.priority = 3;
    CHECK((u32)factory->vtbl->CreateQueue(factory, &queue_desc, &IID_QUEUE1,
                                          (void **)&invalid_queue)
          == E_DSTORAGE_INVALID_QUEUE_PRIORITY);
    CHECK(invalid_queue == 0);
    queue_desc.priority = 0;
    struct Queue *queue = 0;
    CHECK((u32)factory->vtbl->CreateQueue(factory, &queue_desc, &IID_QUEUE1,
                                          (void **)&queue) == S_OK);
    CHECK(queue != 0);
    CHECK(factory->vtbl->SetStagingBufferSize(factory, 1u << 20)
          == (i32)E_DSTORAGE_STAGING_BUFFER_LOCKED);

    struct Guid unsupported = {0x12345678, 0, 0, {0}};
    void *unused = 0;
    CHECK((u32)factory->vtbl->QueryInterface(factory, &unsupported, &unused)
          == E_NOINTERFACE);
    CHECK(unused == 0);

    const u64 done = CreateEventW(0, 1, 0, 0);
    CHECK(done != 0);

    make_memory_request(plain, PAGE, memory_plain, PAGE, COMPRESSION_NONE, 0, 0x11);
    queue->vtbl->EnqueueRequest(queue, &request);
    make_memory_request(zlib_data, zlib_length, memory_zlib, PAGE,
                        COMPRESSION_ZLIB, PAGE, 0x12);
    queue->vtbl->EnqueueRequest(queue, &request);
    make_memory_request(lz4_data, lz4_length, memory_lz4, PAGE,
                        COMPRESSION_LZ4, PAGE, 0x13);
    queue->vtbl->EnqueueRequest(queue, &request);
    make_memory_request(lz4_frame_data, lz4_frame_length, memory_frame, PAGE,
                        COMPRESSION_LZ4_FRAME, PAGE, 0x14);
    queue->vtbl->EnqueueRequest(queue, &request);
    queue->vtbl->EnqueueStatus(queue, status, 0);
    queue->vtbl->EnqueueSetEvent(queue, done);
    queue->vtbl->Submit(queue);
    wait_and_check(status, 0, done);
    CHECK(equal(memory_plain, plain, PAGE));
    CHECK(equal(memory_zlib, plain, PAGE));
    CHECK(equal(memory_lz4, plain, PAGE));
    CHECK(equal(memory_frame, plain, PAGE));
    fill((u8 *)&queue_info, sizeof(queue_info), 0);
    queue->vtbl->Query(queue, &queue_info);
    CHECK(queue_info.desc.source_type == SOURCE_MEMORY);
    CHECK(queue_info.desc.capacity == 128);
    CHECK(queue_info.desc.priority == 0);
    CHECK(queue_info.empty_slots == 127);
    CHECK(queue_info.until_auto_submit == 64);

    fill(memory_cancelled, PAGE, 0xaa);
    make_memory_request(plain, PAGE, memory_cancelled, PAGE, COMPRESSION_NONE, 0,
                        0x1234);
    queue->vtbl->EnqueueRequest(queue, &request);
    queue->vtbl->EnqueueStatus(queue, status, 1);
    queue->vtbl->EnqueueSetEvent(queue, done);
    queue->vtbl->CancelRequestsWithTag(queue, 0xff00, 0x1200);
    queue->vtbl->Submit(queue);
    wait_and_check(status, 1, done);
    for (u32 index = 0; index < PAGE; index++)
        CHECK(memory_cancelled[index] == 0xaa);
    fill((u8 *)&error_record, sizeof(error_record), 0);
    queue->vtbl->RetrieveErrorRecord(queue, &error_record);
    CHECK(error_record.failure_count == 0);

    struct File *file_plain_handle = 0;
    struct File *file_zlib_handle = 0;
    struct File *file_lz4_handle = 0;
    struct File *escaped = 0;
    CHECK((u32)factory->vtbl->OpenFile(factory, 0, &IID_FILE, (void **)&escaped)
          == 0x80004003);
    CHECK(escaped == 0);
    CHECK((u32)factory->vtbl->OpenFile(factory, path_escape, &IID_FILE,
                                       (void **)&escaped) == 0x80070002);
    CHECK(escaped == 0);
    CHECK((u32)factory->vtbl->OpenFile(factory, path_plain, &IID_FILE,
                                       (void **)&file_plain_handle) == S_OK);
    CHECK((u32)factory->vtbl->OpenFile(factory, path_zlib, &IID_FILE,
                                       (void **)&file_zlib_handle) == S_OK);
    CHECK((u32)factory->vtbl->OpenFile(factory, path_lz4, &IID_FILE,
                                       (void **)&file_lz4_handle) == S_OK);
    fill((u8 *)&file_information, sizeof(file_information), 0);
    CHECK((u32)file_plain_handle->vtbl->GetFileInformation(file_plain_handle,
                                                           &file_information) == S_OK);
    CHECK(file_information.size_low == PAGE);
    CHECK(file_information.size_high == 0);
    CHECK(file_information.links == 1);
    CHECK(file_information.attributes == 0x80);

    queue_desc.source_type = SOURCE_FILE;
    struct Queue *file_queue = 0;
    CHECK((u32)factory->vtbl->CreateQueue(factory, &queue_desc, &IID_QUEUE1,
                                          (void **)&file_queue) == S_OK);
    struct Status *file_status = 0;
    CHECK((u32)factory->vtbl->CreateStatusArray(factory, 2, "files", &IID_STATUS,
                                               (void **)&file_status) == S_OK);
    make_file_request(file_plain_handle, 0, PAGE, file_plain, PAGE,
                      COMPRESSION_NONE, 0, 0x21);
    file_queue->vtbl->EnqueueRequest(file_queue, &request);
    make_file_request(file_zlib_handle, 0, zlib_length, file_zlib, PAGE,
                      COMPRESSION_ZLIB, PAGE, 0x22);
    file_queue->vtbl->EnqueueRequest(file_queue, &request);
    make_file_request(file_lz4_handle, 0, lz4_length, file_lz4, PAGE,
                      COMPRESSION_LZ4, PAGE, 0x23);
    file_queue->vtbl->EnqueueRequest(file_queue, &request);
    file_queue->vtbl->EnqueueStatus(file_queue, file_status, 0);
    file_queue->vtbl->EnqueueSetEvent(file_queue, done);
    file_queue->vtbl->Submit(file_queue);
    wait_and_check(file_status, 0, done);
    CHECK(equal(file_plain, plain, PAGE));
    CHECK(equal(file_zlib, plain, PAGE));
    CHECK(equal(file_lz4, plain, PAGE));

    make_file_request(file_zlib_handle, 1, zlib_length, file_negative, PAGE,
                      COMPRESSION_ZLIB, PAGE, 0x24);
    file_queue->vtbl->EnqueueRequest(file_queue, &request);
    expect_error(file_queue, E_DSTORAGE_INVALID_FILE_OFFSET, 0);

    file_plain_handle->vtbl->Close(file_plain_handle);
    make_file_request(file_plain_handle, 0, PAGE, file_negative, PAGE,
                      COMPRESSION_NONE, 0, 0x25);
    file_queue->vtbl->EnqueueRequest(file_queue, &request);
    expect_error(file_queue, E_DSTORAGE_FILE_NOT_OPEN, 0);

    // Corrupt compressed payload: completion fails, the status entry carries
    // the decompression error, and the error record is retrievable once.
    make_memory_request(corrupt_data, corrupt_length, memory_plain, PAGE,
                        COMPRESSION_ZLIB, PAGE, 0x31);
    queue->vtbl->EnqueueRequest(queue, &request);
    queue->vtbl->EnqueueStatus(queue, status, 2);
    queue->vtbl->EnqueueSetEvent(queue, done);
    queue->vtbl->Submit(queue);
    CHECK(WaitForSingleObject(done, 1000) == WAIT_OBJECT_0);
    CHECK(status->vtbl->IsComplete(status, 2) == 1);
    CHECK((u32)status->vtbl->GetHResult(status, 2)
          == (u32)E_DSTORAGE_DECOMPRESSION_ERROR);
    CHECK(ResetEvent(done));
    const u64 error_event = queue->vtbl->GetErrorEvent(queue);
    CHECK(error_event != 0);
    CHECK(WaitForSingleObject(error_event, 0) == WAIT_OBJECT_0);
    expect_error(queue, E_DSTORAGE_DECOMPRESSION_ERROR, 0);
    CHECK(WaitForSingleObject(error_event, 0) == 258);

    queue->vtbl->EnqueueRequest(queue, 0);
    expect_error(queue, E_POINTER, 0);
    queue->vtbl->EnqueueSignal(queue, 0, 7);
    expect_error(queue, E_NOTIMPL, 2);
    queue->vtbl->EnqueueStatus(queue, 0, 0);
    expect_error(queue, E_DSTORAGE_INVALID_STATUS_ARRAY, 1);

    // A full queue refuses a request instead of blocking. The error is
    // observable through the error record because EnqueueRequest is void.
    struct Queue *full_queue = 0;
    queue_desc.source_type = SOURCE_MEMORY;
    CHECK((u32)factory->vtbl->CreateQueue(factory, &queue_desc, &IID_QUEUE1,
                                          (void **)&full_queue) == S_OK);
    // Half-capacity automatic submission moves staged requests to the
    // submitted set; the 128-entry queue is therefore full after 128 enqueues.
    for (u32 index = 0; index < 128; index++) {
        make_memory_request(plain, PAGE, memory_plain, PAGE, COMPRESSION_NONE, 0,
                            0x4100u + index);
        full_queue->vtbl->EnqueueRequest(full_queue, &request);
    }
    make_memory_request(plain, PAGE, memory_plain, PAGE, COMPRESSION_NONE, 0, 0x41);
    full_queue->vtbl->EnqueueRequest(full_queue, &request);
    expect_error(full_queue, E_OUTOFMEMORY, 0);

    // A released status object is a tombstone: methods reach the trampoline
    // and return their documented failure instead of dereferencing freed
    // host state.
    struct Status *released_status = 0;
    CHECK((u32)factory->vtbl->CreateStatusArray(factory, 1, 0, &IID_STATUS,
                                               (void **)&released_status) == S_OK);
    CHECK(released_status->vtbl->Release(released_status) == 0);
    CHECK(released_status->vtbl->IsComplete(released_status, 0) == 0);
    CHECK((u32)released_status->vtbl->GetHResult(released_status, 0) == E_INVALIDARG);
    CHECK(released_status->vtbl->Release(released_status) == 0);

    // Closing a queue completes its pending status entries with the public
    // queue-closed HRESULT and refuses later work without a failure record.
    struct Queue *closed_queue = 0;
    CHECK((u32)factory->vtbl->CreateQueue(factory, &queue_desc, &IID_QUEUE1,
                                          (void **)&closed_queue) == S_OK);
    struct Status *closed_status = 0;
    CHECK((u32)factory->vtbl->CreateStatusArray(factory, 1, 0, &IID_STATUS,
                                               (void **)&closed_status) == S_OK);
    closed_queue->vtbl->EnqueueStatus(closed_queue, closed_status, 0);
    closed_queue->vtbl->Close(closed_queue);
    CHECK(closed_status->vtbl->IsComplete(closed_status, 0) == 1);
    CHECK((u32)closed_status->vtbl->GetHResult(closed_status, 0)
          == (u32)E_DSTORAGE_QUEUE_CLOSED);
    CHECK(closed_status->vtbl->Release(closed_status) == 0);
    CHECK(closed_queue->vtbl->Release(closed_queue) == 0);

    CHECK(full_queue->vtbl->Release(full_queue) == 0);
    CHECK(file_plain_handle->vtbl->Release(file_plain_handle) == 0);
    CHECK(file_zlib_handle->vtbl->Release(file_zlib_handle) == 0);
    CHECK(file_lz4_handle->vtbl->Release(file_lz4_handle) == 0);
    CHECK(file_queue->vtbl->Release(file_queue) == 0);
    CHECK(file_status->vtbl->Release(file_status) == 0);
    CHECK(queue->vtbl->Release(queue) == 0);
    CHECK(status->vtbl->Release(status) == 0);
    CHECK(CloseHandle(done));
    CHECK(factory->vtbl->Release(factory) == 0);
    ExitProcess(0);
}
