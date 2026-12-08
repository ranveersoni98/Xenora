// SPDX-License-Identifier: GPL-3.0-or-later
// Standalone Apple Metal I/O probe for Xenora's authored native streaming fixture.
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#import <Metal/MTLIOCompressor.h>

#include <CommonCrypto/CommonDigest.h>
#include <dispatch/dispatch.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>

#if !defined(__aarch64__)
#error This probe requires native arm64.
#endif

enum { PayloadBytes = 4 * 1024 * 1024 + 8192, MaxRepeats = 30 };
static bool pendingCancellation;

typedef struct {
    uint64_t encode;
    uint64_t completion;
    uint64_t readback;
} Sample;

static uint64_t now(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
}

static bool emit(NSDictionary *record) {
    NSError *error = nil;
    NSData *line = [NSJSONSerialization dataWithJSONObject:record options:NSJSONWritingSortedKeys error:&error];
    if (!line) {
        fprintf(stderr, "serialize sample: %s\n", error.localizedDescription.UTF8String);
        return false;
    }
    if (fwrite(line.bytes, 1, line.length, stdout) != line.length ||
        fputc('\n', stdout) == EOF || fflush(stdout) == EOF) {
        perror("write sample");
        return false;
    }
    return true;
}

static NSString *setting(const char *name) {
    const char *value = getenv(name);
    if (!value) return @"unset";
    if (strcmp(value, "0") == 0) return @"0";
    if (strcmp(value, "1") == 0) return @"1";
    return @"other";
}

static NSData *fixture(void) {
    NSMutableData *data = [NSMutableData dataWithLength:PayloadBytes];
    uint8_t *bytes = data.mutableBytes;
    for (size_t index = 0; index < data.length; ++index) {
        uint32_t word = (uint32_t)(index / 16);
        uint32_t chunk = (uint32_t)(index / 65536);
        bytes[index] = (uint8_t)((word * 17) ^ (word >> 7) ^ (chunk * 31));
    }
    return data;
}

static NSString *fixtureHash(NSData *data) {
    unsigned char digest[CC_SHA256_DIGEST_LENGTH];
    CC_SHA256(data.bytes, (CC_LONG)data.length, digest);
    NSMutableString *hex = [NSMutableString stringWithCapacity:2 * sizeof(digest)];
    for (size_t index = 0; index < sizeof(digest); ++index) {
        [hex appendFormat:@"%02x", (unsigned)digest[index]];
    }
    return hex;
}

static id<MTLIOFileHandle> prepare(id<MTLDevice> device, NSURL *url,
                                  MTLIOCompressionMethod method, NSString *name,
                                  NSData *expected, size_t chunkBytes) {
    uint64_t start = now();
    const char *path = url.fileSystemRepresentation;
    MTLIOCompressionContext context = MTLIOCreateCompressionContext(path, method, chunkBytes);
    if (!context) {
        fprintf(stderr, "%s compression context: %s\n", name.UTF8String, strerror(errno));
        return nil;
    }
    const uint8_t *bytes = expected.bytes;
    for (size_t offset = 0; offset < expected.length; offset += chunkBytes) {
        size_t count = MIN(chunkBytes, expected.length - offset);
        MTLIOCompressionContextAppendData(context, bytes + offset, count);
    }
    MTLIOCompressionStatus status = MTLIOFlushAndDestroyCompressionContext(context);
    uint64_t compression = now() - start;
    if (status != MTLIOCompressionStatusComplete) {
        fprintf(stderr, "%s compression status %ld\n", name.UTF8String, (long)status);
        return nil;
    }

    struct stat info;
    if (stat(path, &info) == -1 || chmod(path, S_IRUSR) == -1) {
        perror("prepare immutable Metal I/O pack");
        return nil;
    }
    if (info.st_size <= 0 || info.st_size > 16 * 1024 * 1024) {
        fprintf(stderr, "%s pack length is out of bounds\n", name.UTF8String);
        return nil;
    }

    NSError *error = nil;
    start = now();
    id<MTLIOFileHandle> source = [device newIOFileHandleWithURL:url compressionMethod:method error:&error];
    uint64_t open = now() - start;
    if (!source) {
        fprintf(stderr, "%s open pack: %s\n", name.UTF8String, error.localizedDescription.UTF8String ?: "no detail");
        return nil;
    }
    if (!emit(@{@"record": @"prepared", @"codec": name, @"compressed_file_bytes": @(info.st_size),
                @"compression_ns": @(compression), @"open_ns": @(open)})) {
        return nil;
    }
    return source;
}

static bool measure(id<MTLIOCommandQueue> queue, id<MTLIOFileHandle> source,
                    id<MTLBuffer> destination, id<MTLSharedEvent> event, void *readback,
                    NSData *expected, size_t chunkBytes, uint64_t target, Sample *sample) {
    // Make unwritten bytes differ from the expected payload even if the driver
    // returns memory from the preceding successful dispatch.
    const uint8_t *original = expected.bytes;
    uint8_t *contents = destination.contents;
    for (size_t i = 0; i < expected.length; ++i) contents[i] = (uint8_t)~original[i];

    dispatch_semaphore_t finished = dispatch_semaphore_create(0);
    uint64_t start = now();
    id<MTLIOCommandBuffer> command = [queue commandBuffer];
    if (!command) {
        fputs("Metal I/O command buffer allocation failed\n", stderr);
        return false;
    }
    for (size_t offset = 0; offset < expected.length; offset += chunkBytes) {
        size_t count = MIN(chunkBytes, expected.length - offset);
        [command loadBuffer:destination offset:offset size:count sourceHandle:source sourceHandleOffset:offset];
    }
    [command addBarrier];
    [command signalEvent:event value:target];
    [command addCompletedHandler:^(id<MTLIOCommandBuffer> completed) {
        (void)completed;
        dispatch_semaphore_signal(finished);
    }];
    uint64_t submitted = now();
    [command commit];
    if (dispatch_semaphore_wait(finished, dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_SEC)) != 0) {
        [command tryCancel];
        pendingCancellation = dispatch_semaphore_wait(finished, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)) != 0;
        fputs("Metal I/O completion exceeded ten seconds\n", stderr);
        return false;
    }
    uint64_t completed = now();
    if (command.status != MTLIOStatusComplete || event.signaledValue != target) {
        fprintf(stderr, "Metal I/O completion status=%ld, event=%llu (wanted %llu): %s\n",
                (long)command.status, (unsigned long long)event.signaledValue,
                (unsigned long long)target, command.error.localizedDescription.UTF8String ?: "no detail");
        return false;
    }
    uint64_t readStart = now();
    memcpy(readback, contents, expected.length);
    uint64_t readEnd = now();
    if (memcmp(readback, original, expected.length) != 0) {
        const uint8_t *actual = readback;
        for (size_t i = 0; i < expected.length; ++i) {
            if (actual[i] != original[i]) {
                fprintf(stderr, "Metal I/O readback differs at decoded byte %zu (got %u, wanted %u)\n",
                        i, (unsigned)actual[i], (unsigned)original[i]);
                break;
            }
        }
        return false;
    }
    *sample = (Sample){.encode = submitted - start, .completion = completed - submitted,
                       .readback = readEnd - readStart};
    return true;
}

static int order(const void *lhs, const void *rhs) {
    uint64_t a = *(const uint64_t *)lhs, b = *(const uint64_t *)rhs;
    return (a > b) - (a < b);
}

static NSDictionary *percentiles(uint64_t *values, size_t count) {
    qsort(values, count, sizeof(*values), order);
    double p50 = ((double)values[(count - 1) / 2] + values[count / 2]) / 2;
    return @{@"p50": @(p50), @"p95_nearest_rank": @(values[(95 * count + 99) / 100 - 1]),
             @"p99_nearest_rank": @(values[(99 * count + 99) / 100 - 1]),
             @"min": @(values[0]), @"max": @(values[count - 1])};
}

static bool run(NSURL *directory, long repeats) {
    uint64_t started = now();
    id<MTLDevice> device = MTLCreateSystemDefaultDevice();
    uint64_t deviceNS = now() - started;
    if (!device || !device.hasUnifiedMemory ||
        ![device respondsToSelector:@selector(newIOCommandQueueWithDescriptor:error:)] ||
        ![device respondsToSelector:@selector(newIOFileHandleWithURL:compressionMethod:error:)]) {
        fputs("Metal I/O and a unified-memory default Metal device are required\n", stderr);
        return false;
    }

    NSData *expected = fixture();
    size_t chunkBytes = MTLIOCompressionContextDefaultChunkSize();
    if (!chunkBytes || chunkBytes > expected.length) {
        fputs("unexpected native compression chunk size\n", stderr);
        return false;
    }
    size_t commands = (expected.length + chunkBytes - 1) / chunkBytes;
    if (commands < 2 || commands > 256) {
        fputs("authored Metal I/O command count is out of bounds\n", stderr);
        return false;
    }

    started = now();
    MTLIOCommandQueueDescriptor *descriptor = [[MTLIOCommandQueueDescriptor alloc] init];
    descriptor.priority = MTLIOPriorityNormal;
    descriptor.type = MTLIOCommandQueueTypeSerial;
    NSError *error = nil;
    id<MTLIOCommandQueue> queue = [device newIOCommandQueueWithDescriptor:descriptor error:&error];
    uint64_t queueNS = now() - started;
    if (!queue) {
        fprintf(stderr, "create Metal I/O queue: %s\n", error.localizedDescription.UTF8String ?: "no detail");
        return false;
    }
    started = now();
    id<MTLBuffer> destination = [device newBufferWithLength:expected.length options:MTLResourceStorageModeShared];
    id<MTLSharedEvent> event = [device newSharedEvent];
    NSMutableData *readback = [NSMutableData dataWithLength:expected.length];
    uint64_t storageNS = now() - started;
    if (!destination || !event || !readback) {
        fputs("could not allocate shared destination, event or host readback\n", stderr);
        return false;
    }

    if (!emit(@{@"record": @"configuration", @"schema": @1, @"priority": @"normal",
                @"device": device.name, @"os": NSProcessInfo.processInfo.operatingSystemVersionString,
                @"queue": @"serial", @"logical_bytes_per_request": @(expected.length),
                @"chunk_bytes": @(chunkBytes), @"commands_per_request": @(commands),
                @"decoded_sha256": fixtureHash(expected), @"repeats_per_codec": @(repeats),
                @"device_ns": @(deviceNS), @"queue_ns": @(queueNS), @"storage_setup_ns": @(storageNS),
                @"api_validation_environment": setting("MTL_DEBUG_LAYER"),
                @"shader_validation_environment": setting("MTL_SHADER_VALIDATION"),
                @"file_cache": @"just-prepared packs reused in one process; cache not flushed"})) return false;

    NSArray<NSString *> *names = @[@"zlib", @"lz4"];
    const MTLIOCompressionMethod methods[] = {MTLIOCompressionMethodZlib, MTLIOCompressionMethodLZ4};
    NSMutableArray<id<MTLIOFileHandle>> *sources = [NSMutableArray arrayWithCapacity:2];
    for (NSUInteger codec = 0; codec < names.count; ++codec) {
        NSURL *url = [directory URLByAppendingPathComponent:names[codec]];
        id<MTLIOFileHandle> source = prepare(device, url, methods[codec], names[codec], expected, chunkBytes);
        if (!source) return false;
        [sources addObject:source];
    }

    Sample samples[2][MaxRepeats];
    uint64_t target = event.signaledValue;
    if (target > UINT64_MAX - (uint64_t)(2 * repeats)) {
        fputs("Metal I/O shared event cannot represent the request count\n", stderr);
        return false;
    }
    for (long round = 0; round < repeats; ++round) {
        for (NSUInteger position = 0; position < names.count; ++position) {
            @autoreleasepool {
                NSUInteger codec = (position + (NSUInteger)round) % names.count;
                Sample *sample = &samples[codec][round];
                ++target;
                if (!measure(queue, sources[codec], destination, event, readback.mutableBytes,
                             expected, chunkBytes, target, sample)) {
                    fprintf(stderr, "%s failed at repeat %ld, position %lu\n",
                            names[codec].UTF8String, round + 1, (unsigned long)position + 1);
                    return false;
                }
                if (!emit(@{@"record": @"sample", @"codec": names[codec], @"repeat": @(round + 1),
                            @"position": @(position + 1), @"event_value": @(target),
                            @"exact_output": @YES, @"encode_ns": @(sample->encode),
                            @"commit_to_completion_ns": @(sample->completion),
                            @"readback_copy_ns": @(sample->readback)})) return false;
            }
        }
    }

    for (NSUInteger codec = 0; codec < names.count; ++codec) {
        uint64_t encode[MaxRepeats], completion[MaxRepeats], read[MaxRepeats];
        for (long round = 0; round < repeats; ++round) {
            encode[round] = samples[codec][round].encode;
            completion[round] = samples[codec][round].completion;
            read[round] = samples[codec][round].readback;
        }
        if (!emit(@{@"record": @"summary", @"codec": names[codec], @"checked_requests": @(repeats),
                    @"encode_ns": percentiles(encode, (size_t)repeats),
                    @"commit_to_completion_ns": percentiles(completion, (size_t)repeats),
                    @"readback_copy_ns": percentiles(read, (size_t)repeats)})) return false;
    }
    return true;
}

int main(int argc, char **argv) {
    long repeats = 5;
    if (argc == 2) {
        char *end = NULL;
        errno = 0;
        repeats = strtol(argv[1], &end, 10);
        if (errno || end == argv[1] || *end) repeats = 0;
    }
    if (argc > 2 || repeats < 3 || repeats > MaxRepeats) {
        fputs("usage: xenora-v68-metal-io-probe [repeats per codec, 3..30]\n", stderr);
        return 2;
    }
    if (@available(macOS 14.0, *)) {
        @autoreleasepool {
            char path[] = "/private/tmp/xenora-v68-metal-io.XXXXXX";
            if (!mkdtemp(path)) {
                perror("create private Metal I/O directory");
                return 1;
            }
            NSURL *directory = [NSURL fileURLWithFileSystemRepresentation:path isDirectory:YES relativeToURL:nil];
            bool passed = run(directory, repeats);
            if (pendingCancellation) {
                fprintf(stderr, "Pending native cancellation; retaining packs at %s\n", path);
                return 1;
            }
            NSError *error = nil;
            if (![NSFileManager.defaultManager removeItemAtURL:directory error:&error]) {
                fprintf(stderr, "remove temporary packs: %s\n", error.localizedDescription.UTF8String ?: "no detail");
                return 1;
            }
            return passed ? 0 : 1;
        }
    }
    fputs("macOS 14 or later required\n", stderr);
    return 1;
}
