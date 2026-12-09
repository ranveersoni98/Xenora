// SPDX-License-Identifier: GPL-3.0-or-later
// Native device-built binary archive benchmark with original compute kernels.
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>

#include <dispatch/dispatch.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#if !defined(__aarch64__)
#error This probe requires native arm64.
#endif

enum { PipelineCount = 16, WordsPerPipeline = 512, ThreadsPerGroup = 16 };

static uint64_t now(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
}

static bool fail(const char *action, NSError *error) {
    fprintf(stderr, "%s: %s\n", action, error.localizedDescription.UTF8String ?: "no detail");
    return false;
}

static bool emit(NSDictionary *record) {
    NSError *error = nil;
    NSData *line = [NSJSONSerialization dataWithJSONObject:record options:NSJSONWritingSortedKeys error:&error];
    if (!line) return fail("serialize result", error);
    if (fwrite(line.bytes, 1, line.length, stdout) != line.length ||
        fputc('\n', stdout) == EOF || fflush(stdout) == EOF) {
        perror("write result");
        return false;
    }
    return true;
}

static NSString *kernelName(NSUInteger index) {
    return [NSString stringWithFormat:@"probe_%lu", (unsigned long)index];
}

static NSString *shaderSource(void) {
    NSMutableString *source = [NSMutableString stringWithString:
        @"#include <metal_stdlib>\nusing namespace metal;\n"];
    // The final function is deliberately excluded from the archive.
    for (NSUInteger index = 0; index <= PipelineCount; ++index) {
        [source appendFormat:
            @"kernel void %@(device const uint *src [[buffer(0)]], device uint *dst [[buffer(1)]], "
             "uint i [[thread_position_in_grid]]) {\n"
             "  dst[i] = (src[i] + %uu) ^ (17u * i ^ %uu);\n"
             "}\n", kernelName(index), (uint32_t)(index + 1) * 0x9e3779b9u,
             (uint32_t)(index + 3) * 11u];
    }
    return source;
}

static MTLComputePipelineDescriptor *pipelineDescriptor(id<MTLLibrary> library, NSUInteger index) {
    MTLComputePipelineDescriptor *descriptor = [[MTLComputePipelineDescriptor alloc] init];
    descriptor.computeFunction = [library newFunctionWithName:kernelName(index)];
    return descriptor.computeFunction ? descriptor : nil;
}

static bool archiveSize(NSURL *url, NSNumber **bytes) {
    NSError *error = nil;
    if (![url getResourceValue:bytes forKey:NSURLFileSizeKey error:&error]) {
        return fail("read archive size", error);
    }
    return (*bytes).unsignedLongLongValue > 0;
}

static bool prepare(id<MTLDevice> device, id<MTLLibrary> library, NSURL *url, uint64_t libraryNS) {
    if ([NSFileManager.defaultManager fileExistsAtPath:url.path]) {
        return fail("refusing to overwrite an existing archive", nil);
    }
    NSError *error = nil;
    MTLBinaryArchiveDescriptor *descriptor = [[MTLBinaryArchiveDescriptor alloc] init];
    id<MTLBinaryArchive> archive = [device newBinaryArchiveWithDescriptor:descriptor error:&error];
    if (!archive) return fail("create new archive", error);

    NSMutableArray<NSNumber *> *addNS = [NSMutableArray arrayWithCapacity:PipelineCount];
    for (NSUInteger index = 0; index < PipelineCount; ++index) {
        MTLComputePipelineDescriptor *pipeline = pipelineDescriptor(library, index);
        if (!pipeline) return fail("resolve archive source function", nil);
        uint64_t start = now();
        if (![archive addComputePipelineFunctionsWithDescriptor:pipeline error:&error]) {
            return fail("add compute descriptor to archive", error);
        }
        [addNS addObject:@(now() - start)];
    }

    uint64_t start = now();
    if (![archive serializeToURL:url error:&error]) return fail("serialize device-built archive", error);
    uint64_t serializeNS = now() - start;
    NSNumber *bytes = nil;
    if (!archiveSize(url, &bytes)) return false;
    return emit(@{@"mode": @"prepare", @"device": device.name, @"library_ns": @(libraryNS),
                  @"archive_bytes": bytes, @"add_ns": addNS, @"serialize_ns": @(serializeNS)});
}

static bool verify(id<MTLDevice> device, NSArray<id<MTLComputePipelineState>> *pipelines) {
    const NSUInteger wordBytes = WordsPerPipeline * sizeof(uint32_t);
    id<MTLCommandQueue> queue = [device newCommandQueue];
    id<MTLBuffer> source = [device newBufferWithLength:wordBytes options:MTLResourceStorageModeShared];
    id<MTLBuffer> result = [device newBufferWithLength:wordBytes * PipelineCount
                                             options:MTLResourceStorageModeShared];
    if (!queue || !source || !result) return fail("create verification resources", nil);

    uint32_t *input = source.contents;
    for (uint32_t index = 0; index < WordsPerPipeline; ++index) {
        input[index] = (index << 24) | (1023u - index);
    }
    memset(result.contents, 0xA5, result.length);

    id<MTLCommandBuffer> command = [queue commandBuffer];
    id<MTLComputeCommandEncoder> encoder = [command computeCommandEncoder];
    if (!encoder) return fail("create verification encoder", nil);
    [encoder setBuffer:source offset:0 atIndex:0];
    for (NSUInteger slot = 0; slot < PipelineCount; ++slot) {
        id<MTLComputePipelineState> pipeline = pipelines[slot];
        [encoder setComputePipelineState:pipeline];
        [encoder setBuffer:result offset:slot * wordBytes atIndex:1];
        [encoder dispatchThreadgroups:MTLSizeMake(WordsPerPipeline / ThreadsPerGroup, 1, 1)
                threadsPerThreadgroup:MTLSizeMake(ThreadsPerGroup, 1, 1)];
    }
    [encoder endEncoding];
    dispatch_semaphore_t finished = dispatch_semaphore_create(0);
    [command addCompletedHandler:^(id<MTLCommandBuffer> completed) {
        (void)completed;
        dispatch_semaphore_signal(finished);
    }];
    [command commit];
    if (dispatch_semaphore_wait(finished, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0) {
        return fail("verification GPU completion timed out", nil);
    }
    if (command.status != MTLCommandBufferStatusCompleted) return fail("verification GPU work", command.error);

    const uint32_t *actual = result.contents;
    for (uint32_t slot = 0; slot < PipelineCount; ++slot) {
        const uint32_t shift = (slot + 1) * 2654435769u;
        const uint32_t key = 33u + slot * 11u;
        for (uint32_t index = 0; index < WordsPerPipeline; ++index) {
            uint32_t expected = (input[index] + shift) ^ (index * 17u) ^ key;
            uint32_t observed = actual[slot * WordsPerPipeline + index];
            if (observed != expected) {
                fprintf(stderr, "pipeline %u word %u: expected %08x, got %08x\n",
                        slot, index, expected, observed);
                return false;
            }
        }
    }
    return true;
}

static bool compare(id<MTLDevice> device, id<MTLLibrary> library, NSURL *url, uint64_t libraryNS) {
    NSError *error = nil;
    id<MTLBinaryArchive> archive = nil;
    uint64_t loadNS = 0;
    NSNumber *bytes = @0;
    if (url) {
        if (!archiveSize(url, &bytes)) return false;
        MTLBinaryArchiveDescriptor *descriptor = [[MTLBinaryArchiveDescriptor alloc] init];
        descriptor.url = url;
        uint64_t start = now();
        archive = [device newBinaryArchiveWithDescriptor:descriptor error:&error];
        loadNS = now() - start;
        if (!archive) return fail("load previously prepared archive", error);
    }

    MTLPipelineOption options = archive ? MTLPipelineOptionFailOnBinaryArchiveMiss : MTLPipelineOptionNone;
    NSMutableArray<NSNumber *> *creationNS = [NSMutableArray arrayWithCapacity:PipelineCount];
    NSMutableArray<id<MTLComputePipelineState>> *pipelines = [NSMutableArray arrayWithCapacity:PipelineCount];
    for (NSUInteger index = 0; index < PipelineCount; ++index) {
        MTLComputePipelineDescriptor *descriptor = pipelineDescriptor(library, index);
        if (!descriptor) return fail("resolve measured pipeline function", nil);
        if (archive) descriptor.binaryArchives = @[archive];
        uint64_t start = now();
        id<MTLComputePipelineState> pipeline = [device newComputePipelineStateWithDescriptor:descriptor
                                                                                   options:options
                                                                                reflection:nil
                                                                                     error:&error];
        uint64_t elapsed = now() - start;
        if (!pipeline) return fail("create compute pipeline", error);
        if (pipeline.maxTotalThreadsPerThreadgroup < ThreadsPerGroup) {
            return fail("pipeline does not support the verification group size", nil);
        }
        [creationNS addObject:@(elapsed)];
        [pipelines addObject:pipeline];
    }
    if (!verify(device, pipelines)) return false;

    // Perform the intentionally unmatched descriptor outside the timed set.
    MTLComputePipelineDescriptor *omitted = pipelineDescriptor(library, PipelineCount);
    if (!omitted) return fail("resolve omitted function", nil);
    if (archive) {
        omitted.binaryArchives = @[archive];
        error = nil;
        if ([device newComputePipelineStateWithDescriptor:omitted options:options reflection:nil error:&error] ||
            !error) {
            return fail("strict archive accepted an omitted function", error);
        }
    }
    error = nil;
    if (![device newComputePipelineStateWithDescriptor:omitted options:MTLPipelineOptionNone
                                           reflection:nil error:&error]) {
        return fail("omitted function failed without strict archive mode", error);
    }

    return emit(@{@"mode": archive ? @"archive" : @"baseline", @"device": device.name,
                  @"library_ns": @(libraryNS), @"archive_load_ns": @(loadNS), @"archive_bytes": bytes,
                  @"pipeline_creation_ns": creationNS, @"checked_words": @(PipelineCount * WordsPerPipeline),
                  @"strict_missing_function_refused": archive ? @YES : (id)[NSNull null]});
}

int main(int argc, char **argv) {
    const bool writing = argc == 3 && strcmp(argv[1], "prepare") == 0;
    const bool archived = argc == 3 && strcmp(argv[1], "archive") == 0;
    const bool baseline = argc == 2 && strcmp(argv[1], "baseline") == 0;
    if (!writing && !archived && !baseline) {
        fputs("usage: perf-metal-pipeline-archive prepare <path> | archive <path> | baseline\n", stderr);
        return 2;
    }
    const char *shaderValidation = getenv("MTL_SHADER_VALIDATION");
    if (!baseline && shaderValidation && strcmp(shaderValidation, "1") == 0) {
        fputs("Metal Shader Validation requires the baseline mode. Binary archives are incompatible.\n", stderr);
        return 2;
    }
    @autoreleasepool {
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        if (!device || !device.hasUnifiedMemory || ![device supportsFamily:MTLGPUFamilyApple3]) {
            fputs("a unified-memory Metal device supporting binary archives is required\n", stderr);
            return 1;
        }
        NSString *source = shaderSource();
        NSError *error = nil;
        uint64_t start = now();
        id<MTLLibrary> library = [device newLibraryWithSource:source options:nil error:&error];
        uint64_t libraryNS = now() - start;
        if (!library) {
            fail("compile authored Metal library", error);
            return 1;
        }
        NSURL *url = baseline ? nil : [NSURL fileURLWithPath:@(argv[2])];
        bool ok = writing ? prepare(device, library, url, libraryNS)
                          : compare(device, library, url, libraryNS);
        return ok ? 0 : 1;
    }
}
