// SPDX-License-Identifier: GPL-3.0-or-later

// Original chunked-streaming acceptance fixture. The archive format, data,
// compression records and checksums are generated from the algorithms below;
// no external archive or proprietary input is used.

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;

#define IMPORT __declspec(dllimport)
#define CHUNKS 4u
#define RAW_CHUNK_SIZE (512u * 1024u)
#define COMPRESSED_SLOT (448u * 1024u)
#define OUTPUT_SIZE (CHUNKS * RAW_CHUNK_SIZE)
#define HEADER_SIZE 256u
#define DATA_OFFSET 4096u
#define FILE_FLAG_OVERLAPPED 0x40000000u
#define CREATE_ALWAYS 2u
#define GENERIC_READ 0x80000000u
#define GENERIC_WRITE 0x40000000u
#define INVALID_HANDLE_VALUE ((u64)-1)
#define PAGE_READWRITE 4u
#define FILE_MAP_WRITE 2u
// RFC 9923, 64-bit FNV-1a offset basis and prime.
#define FNV_OFFSET 14695981039346656037ull
#define FNV_PRIME 1099511628211ull

typedef struct {
    u64 internal;
    u64 internal_high;
    u64 offset;
    u64 event;
} overlapped_t;

typedef struct {
    u8 *source;
    u8 *destination;
    u32 compressed_size;
    u32 raw_size;
    u32 index;
} job_t;

IMPORT __declspec(noreturn) void ExitProcess(u32 status);
IMPORT u64 CreateFileW(const u16 *name, u32 access, u32 share, void *security,
                       u32 creation, u32 flags, u64 template_file);
IMPORT u64 CreateIoCompletionPort(u64 file, u64 existing, u64 key, u32 concurrency);
IMPORT int WriteFile(u64 file, const void *buffer, u32 count, u32 *written, void *overlapped);
IMPORT int ReadFile(u64 file, void *buffer, u32 count, u32 *read, void *overlapped);
IMPORT int GetQueuedCompletionStatus(u64 port, u32 *bytes, u64 *key, u64 *overlapped,
                                     u32 timeout);
IMPORT u64 CreateFileMappingA(u64 file, void *security, u32 protect, u32 high_size,
                              u32 low_size, const char *name);
IMPORT void *MapViewOfFile(u64 object, u32 access, u32 high_offset, u32 low_offset,
                           u64 size);
IMPORT int UnmapViewOfFile(void *view);
IMPORT u64 CreateThread(void *security, u64 stack, u32 (*worker)(void *), void *argument,
                        u32 flags, u32 *id);
IMPORT u32 WaitForSingleObject(u64 object, u32 timeout);
IMPORT int GetExitCodeThread(u64 thread, u32 *code);
IMPORT int CloseHandle(u64 handle);
IMPORT u64 GetTickCount64(void);
IMPORT u32 GetLastError(void);

static u8 header[HEADER_SIZE];
static u8 header_in[HEADER_SIZE];
static u8 compressed_out[CHUNKS][COMPRESSED_SLOT];
static u8 archive_in[CHUNKS][COMPRESSED_SLOT];
static overlapped_t write_overlapped[CHUNKS + 1];
static overlapped_t read_overlapped[CHUNKS + 1];
static job_t jobs[CHUNKS];
static u32 compressed_sizes[CHUNKS];

// Independently computed with the generator algorithm documented beside
// produce_chunk below, before this fixture was run.
static const u32 expected_compressed_sizes[CHUNKS] = {400151u, 400138u, 400098u, 400113u};
static const u64 expected_checksums[CHUNKS] = {
    0xf18a0e7cb7f5a6e9ull,
    0x7434a7cc5e1d84edull,
    0x11ddc325f9e6619cull,
    0xe96589ece493b609ull,
};

static void store16(u8 *at, u16 value) {
    at[0] = (u8)value;
    at[1] = (u8)(value >> 8);
}

static void store32(u8 *at, u32 value) {
    store16(at, (u16)value);
    store16(at + 2, (u16)(value >> 16));
}

static void store64(u8 *at, u64 value) {
    store32(at, (u32)value);
    store32(at + 4, (u32)(value >> 32));
}

static u32 load32(const u8 *at) {
    return (u32)at[0] | ((u32)at[1] << 8) | ((u32)at[2] << 16) | ((u32)at[3] << 24);
}

static u64 load64(const u8 *at) {
    return (u64)load32(at) | ((u64)load32(at + 4) << 32);
}

static u8 literal_byte(u32 position, u32 chunk) {
    return (u8)(position * 37u + chunk * 19u + (position >> 4));
}

// Produce one chunk in a small run/literal record format. A token with the
// high bit set introduces 1..128 literal bytes. A clear token introduces a
// 3..130 byte run followed by its byte value. Literal lengths and run lengths
// alternate through a fixed arithmetic sequence. The resulting payload is
// about 1.6 MB and expands to 2 MiB while staying deterministic and original.
static u32 produce_chunk(u32 chunk, u8 *output) {
    u32 position = 0;
    u32 block = 0;
    u32 out = 0;
    while (position < RAW_CHUNK_SIZE) {
        u32 remaining = RAW_CHUNK_SIZE - position;
        if ((block & 1u) == 0 || remaining < 3) {
            u32 wanted = 220u + ((chunk * 31u + block * 17u) % 83u);
            if (wanted > remaining)
                wanted = remaining;
            while (wanted != 0) {
                u32 count = wanted < 128u ? wanted : 128u;
                if (COMPRESSED_SLOT - out < count + 1u)
                    return 0;
                output[out++] = (u8)(0x80u | (count - 1u));
                for (u32 index = 0; index < count; ++index) {
                    output[out++] = literal_byte(position, chunk);
                    ++position;
                }
                wanted -= count;
            }
        } else {
            u32 count = 48u + ((chunk * 13u + block * 29u) % 79u);
            if (count > remaining)
                count = remaining;
            if (COMPRESSED_SLOT - out < 2u)
                return 0;
            output[out++] = (u8)(count - 3u);
            output[out++] = (u8)(0x41u + chunk * 7u + block);
            position += count;
        }
        ++block;
    }
    return out;
}

static void overlapped_at(overlapped_t *value, u64 offset) {
    value->internal = 0;
    value->internal_high = 0;
    value->offset = offset;
    value->event = 0;
}

static u64 chunk_file_offset(u32 index) {
    return DATA_OFFSET + (u64)index * COMPRESSED_SLOT;
}

static int expect_packet(u64 port, u32 bytes, u64 key, u64 overlapped) {
    u32 actual_bytes = 0;
    u64 actual_key = 0;
    u64 actual_overlapped = 0;
    if (!GetQueuedCompletionStatus(port, &actual_bytes, &actual_key, &actual_overlapped, 0))
        return 0;
    return actual_bytes == bytes && actual_key == key && actual_overlapped == overlapped;
}

// The bounded service leaves outputs untouched when a zero-timeout poll
// finds no packet. No Windows comparison is implied by this check.
static int expect_empty_port(u64 port) {
    u32 transferred = 0x12345678u;
    u64 key = 0x123456789abcdef0ull;
    u64 overlapped = 0xfedcba9876543210ull;
    if (GetQueuedCompletionStatus(port, &transferred, &key, &overlapped, 0))
        return 0;
    return GetLastError() == 258u && transferred == 0x12345678u &&
           key == 0x123456789abcdef0ull && overlapped == 0xfedcba9876543210ull;
}

static u32 decompress_worker(void *opaque) {
    job_t *job = (job_t *)opaque;
    const u8 *input = job->source;
    const u8 *input_end = input + job->compressed_size;
    u8 *output = job->destination;
    u8 *output_end = output + job->raw_size;

    while (input < input_end) {
        u8 token = *input++;
        if ((token & 0x80u) != 0) {
            u32 count = (u32)(token & 0x7fu) + 1u;
            if ((u32)(input_end - input) < count || (u32)(output_end - output) < count)
                return 30u + job->index;
            while (count-- != 0)
                *output++ = *input++;
        } else {
            u32 count = (u32)token + 3u;
            u8 value;
            if (input == input_end || (u32)(output_end - output) < count)
                return 40u + job->index;
            value = *input++;
            while (count-- != 0)
                *output++ = value;
        }
    }
    if (input != input_end || output != output_end)
        return 50u + job->index;
    return 0;
}

static u64 checksum(const u8 *bytes, u32 count) {
    u64 hash = FNV_OFFSET;
    while (count-- != 0) {
        hash ^= *bytes++;
        hash *= FNV_PRIME;
    }
    return hash;
}

static void write_u16_name(u16 *output, const char *text) {
    while (*text) {
        *output++ = (u16)*text++;
    }
    *output = 0;
}

void entry(void) {
    u64 started = GetTickCount64();
    u16 path[24];
    write_u16_name(path, "stream-archive.bin");

    u64 file = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 3, 0, CREATE_ALWAYS,
                           FILE_FLAG_OVERLAPPED, 0);
    if (file == 0 || file == INVALID_HANDLE_VALUE)
        ExitProcess(2);
    u64 port = CreateIoCompletionPort(file, 0, 0x5a17, 0);
    if (port == 0 || port == INVALID_HANDLE_VALUE)
        ExitProcess(3);

    header[0] = 'X';
    header[1] = 'N';
    header[2] = 'L';
    header[3] = 'Z';
    header[4] = '0';
    header[5] = '1';
    store32(header + 8, CHUNKS);
    store32(header + 12, COMPRESSED_SLOT);
    for (u32 chunk = 0; chunk < CHUNKS; ++chunk) {
        compressed_sizes[chunk] = produce_chunk(chunk, compressed_out[chunk]);
        if (compressed_sizes[chunk] != expected_compressed_sizes[chunk])
            ExitProcess(10 + chunk);
        store32(header + 16 + chunk * 16, compressed_sizes[chunk]);
        store32(header + 20 + chunk * 16, RAW_CHUNK_SIZE);
        store64(header + 24 + chunk * 16, expected_checksums[chunk]);
        overlapped_at(&write_overlapped[chunk + 1], chunk_file_offset(chunk));
        if (!WriteFile(file, compressed_out[chunk], compressed_sizes[chunk], 0,
                       &write_overlapped[chunk + 1]))
            ExitProcess(20 + chunk);
    }

    overlapped_at(&write_overlapped[0], 0);
    if (!WriteFile(file, header, HEADER_SIZE, 0, &write_overlapped[0]))
        ExitProcess(30);

    // The header write is issued after the data writes, so completion FIFO
    // order is observable instead of being confused with generation order.
    if (!expect_packet(port, compressed_sizes[0], 0x5a17, (u64)&write_overlapped[1]) ||
        !expect_packet(port, compressed_sizes[1], 0x5a17, (u64)&write_overlapped[2]) ||
        !expect_packet(port, compressed_sizes[2], 0x5a17, (u64)&write_overlapped[3]) ||
        !expect_packet(port, compressed_sizes[3], 0x5a17, (u64)&write_overlapped[4]) ||
        !expect_packet(port, HEADER_SIZE, 0x5a17, (u64)&write_overlapped[0]))
        ExitProcess(40);

    if (!expect_empty_port(port))
        ExitProcess(41);

    // Read and validate the header first. The recovered lengths determine
    // the subsequent chunk reads, rather than trusting the producer state.
    overlapped_at(&read_overlapped[CHUNKS], 0);
    if (!ReadFile(file, header_in, HEADER_SIZE, 0, &read_overlapped[CHUNKS]))
        ExitProcess(55);
    if (!expect_packet(port, HEADER_SIZE, 0x5a17, (u64)&read_overlapped[CHUNKS]))
        ExitProcess(65);
    if (header_in[0] != 'X' || header_in[1] != 'N' || header_in[2] != 'L' ||
        header_in[3] != 'Z' || header_in[4] != '0' || header_in[5] != '1' ||
        load32(header_in + 8) != CHUNKS || load32(header_in + 12) != COMPRESSED_SLOT)
        ExitProcess(66);

    // Issue all four chunk reads before draining their completion packets.
    // The current service completes each transfer immediately, while still
    // queueing one FIFO packet per completed operation.
    for (u32 chunk = 0; chunk < CHUNKS; ++chunk) {
        u32 size = load32(header_in + 16 + chunk * 16);
        if (size > COMPRESSED_SLOT || size != expected_compressed_sizes[chunk] ||
            load32(header_in + 20 + chunk * 16) != RAW_CHUNK_SIZE ||
            load64(header_in + 24 + chunk * 16) != expected_checksums[chunk])
            ExitProcess(67);
        compressed_sizes[chunk] = size;
        overlapped_at(&read_overlapped[chunk], chunk_file_offset(chunk));
        if (!ReadFile(file, archive_in[chunk], size, 0, &read_overlapped[chunk]))
            ExitProcess(50 + chunk);
    }
    for (u32 chunk = 0; chunk < CHUNKS; ++chunk) {
        if (!expect_packet(port, compressed_sizes[chunk], 0x5a17,
                           (u64)&read_overlapped[chunk]))
            ExitProcess(60 + chunk);
    }
    if (!expect_empty_port(port))
        ExitProcess(68);
    if (!CloseHandle(file) || !CloseHandle(port))
        ExitProcess(70);

    u64 mapping = CreateFileMappingA(INVALID_HANDLE_VALUE, 0, PAGE_READWRITE, 0,
                                     OUTPUT_SIZE, 0);
    if (mapping == 0 || mapping == INVALID_HANDLE_VALUE)
        ExitProcess(71);
    u8 *output = (u8 *)MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, 0);
    if (!output)
        ExitProcess(72);

    u64 threads[CHUNKS];
    for (u32 chunk = 0; chunk < CHUNKS; ++chunk) {
        jobs[chunk].source = archive_in[chunk];
        jobs[chunk].destination = output + chunk * RAW_CHUNK_SIZE;
        jobs[chunk].compressed_size = compressed_sizes[chunk];
        jobs[chunk].raw_size = RAW_CHUNK_SIZE;
        jobs[chunk].index = chunk;
        threads[chunk] = CreateThread(0, 0, decompress_worker, &jobs[chunk], 0, 0);
        if (!threads[chunk])
            ExitProcess(80 + chunk);
    }
    for (u32 chunk = 0; chunk < CHUNKS; ++chunk) {
        u32 code = 0xffffffffu;
        if (WaitForSingleObject(threads[chunk], 1000) != 0 ||
            !GetExitCodeThread(threads[chunk], &code))
            ExitProcess(90 + chunk);
        if (code != 0)
            ExitProcess(100 + code);
        if (!CloseHandle(threads[chunk]))
            ExitProcess(110 + chunk);
    }

    for (u32 chunk = 0; chunk < CHUNKS; ++chunk) {
        u64 actual = checksum(output + chunk * RAW_CHUNK_SIZE, RAW_CHUNK_SIZE);
        if (actual != expected_checksums[chunk])
            ExitProcess(120 + chunk);
        if (actual != load64(header_in + 24 + chunk * 16))
            ExitProcess(130 + chunk);
    }

    if (!UnmapViewOfFile(output) || !CloseHandle(mapping))
        ExitProcess(140);
    if (GetTickCount64() < started)
        ExitProcess(141);
    ExitProcess(0);
}
