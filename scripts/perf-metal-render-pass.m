// SPDX-License-Identifier: GPL-3.0-or-later
// Standalone native Metal timing for one explicit attachment store/load boundary.
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>

#include <dispatch/dispatch.h>
#include <errno.h>
#include <math.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#if !defined(__aarch64__)
#error This probe requires native arm64.
#endif

enum { MinExtent = 4, MaxExtent = 2048, MinRepeats = 3, MaxRepeats = 200, Warmups = 2 };

static uint64_t now(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
}

static bool emit(NSDictionary *record) {
    NSError *error = nil;
    NSData *line = [NSJSONSerialization dataWithJSONObject:record options:NSJSONWritingSortedKeys error:&error];
    if (!line) {
        fprintf(stderr, "serialize sample: %s\n", error.localizedDescription.UTF8String ?: "no detail");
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

static id<MTLRenderPipelineState> makePipeline(id<MTLDevice> device) {
    NSString *source =
        @"#include <metal_stdlib>\n"
         "using namespace metal;\n"
         "vertex float4 triangle(uint id [[vertex_id]]) {\n"
         "    const float2 p[3] = {float2(-1, -1), float2(3, -1), float2(-1, 3)};\n"
         "    return float4(p[id], 0, 1);\n"
         "}\n"
         "fragment float4 checker(float4 position [[position]], constant uint2 &args [[buffer(0)]]) {\n"
         "    uint2 xy = uint2(position.xy);\n"
         "    if (((xy.x ^ xy.y) & 1u) != args.x) discard_fragment();\n"
         "    float c = float((17u * xy.x + 37u * xy.y + args.y) & 255u) / 255.0f;\n"
         "    return args.x == 0u ? float4(c, 0, 1, 1) : float4(1, c, 0, 1);\n"
         "}\n";
    NSError *error = nil;
    id<MTLLibrary> library = [device newLibraryWithSource:source options:nil error:&error];
    if (!library) {
        fprintf(stderr, "compile Metal shader: %s\n", error.localizedDescription.UTF8String ?: "no detail");
        return nil;
    }
    MTLRenderPipelineDescriptor *descriptor = [[MTLRenderPipelineDescriptor alloc] init];
    descriptor.vertexFunction = [library newFunctionWithName:@"triangle"];
    descriptor.fragmentFunction = [library newFunctionWithName:@"checker"];
    descriptor.colorAttachments[0].pixelFormat = MTLPixelFormatRGBA8Unorm;
    id<MTLRenderPipelineState> pipeline = [device newRenderPipelineStateWithDescriptor:descriptor error:&error];
    if (!pipeline) {
        fprintf(stderr, "create Metal pipeline: %s\n", error.localizedDescription.UTF8String ?: "no detail");
    }
    return pipeline;
}

static MTLRenderPassDescriptor *pass(id<MTLTexture> target, MTLLoadAction load) {
    MTLRenderPassDescriptor *descriptor = [MTLRenderPassDescriptor renderPassDescriptor];
    descriptor.colorAttachments[0].texture = target;
    descriptor.colorAttachments[0].loadAction = load;
    descriptor.colorAttachments[0].storeAction = MTLStoreActionStore;
    descriptor.colorAttachments[0].clearColor = MTLClearColorMake(0.0, 0.0, 0.0, 1.0);
    return descriptor;
}

static void draw(id<MTLRenderCommandEncoder> encoder, uint32_t phase, uint32_t seed) {
    const uint32_t args[] = {phase, seed};
    [encoder setFragmentBytes:args length:sizeof(args) atIndex:0];
    [encoder drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
}

static bool complete(id<MTLCommandBuffer> command, const char *label, uint64_t *elapsed) {
    dispatch_semaphore_t finished = dispatch_semaphore_create(0);
    [command addCompletedHandler:^(id<MTLCommandBuffer> completed) {
        (void)completed;
        dispatch_semaphore_signal(finished);
    }];
    uint64_t started = now();
    [command commit];
    if (dispatch_semaphore_wait(finished, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0) {
        fprintf(stderr, "%s command exceeded five-second completion wait\n", label);
        return false;
    }
    *elapsed = now() - started;
    if (command.status != MTLCommandBufferStatusCompleted) {
        fprintf(stderr, "%s command status %ld: %s\n", label, (long)command.status,
                command.error.localizedDescription.UTF8String ?: "no detail");
        return false;
    }
    return true;
}

static void expectPixels(uint8_t *expected, NSUInteger width, NSUInteger height, uint32_t seed) {
    for (NSUInteger y = 0; y < height; ++y) {
        for (NSUInteger x = 0; x < width; ++x) {
            uint8_t *pixel = expected + 4 * (y * width + x);
            uint8_t ramp = (uint8_t)((x * 17 + y * 37 + seed) % 256);
            pixel[0] = pixel[1] = pixel[2] = 0;
            pixel[3] = 255;
            if (x != 0 && x + 1 != width && y != 0 && y + 1 != height) {
                if ((x + y) % 2 == 0) {
                    pixel[0] = ramp;
                    pixel[2] = 255;
                } else {
                    pixel[0] = 255;
                    pixel[1] = ramp;
                }
            }
        }
    }
}

static NSDictionary *measure(id<MTLCommandQueue> queue, id<MTLRenderPipelineState> pipeline,
                             MTLRenderPassDescriptor *clear, MTLRenderPassDescriptor *load,
                             id<MTLBuffer> staging, const uint8_t *expected, bool split,
                             uint32_t seed) {
    id<MTLTexture> target = clear.colorAttachments[0].texture;
    NSUInteger width = target.width, height = target.height;
    MTLViewport viewport = {0, 0, (double)width, (double)height, 0, 1};
    MTLScissorRect scissor = {1, 1, width - 2, height - 2};

    uint64_t started = now();
    id<MTLCommandBuffer> render = [queue commandBuffer];
    render.label = split ? @"split render" : @"merged render";
    id<MTLRenderCommandEncoder> encoder = [render renderCommandEncoderWithDescriptor:clear];
    if (!encoder) {
        fputs("create first render encoder failed\n", stderr);
        return nil;
    }
    [encoder setRenderPipelineState:pipeline];
    [encoder setViewport:viewport];
    [encoder setScissorRect:scissor];
    draw(encoder, 0, seed);
    if (split) {
        [encoder endEncoding];
        encoder = [render renderCommandEncoderWithDescriptor:load];
        if (!encoder) {
            fputs("create second render encoder failed\n", stderr);
            return nil;
        }
        [encoder setRenderPipelineState:pipeline];
        [encoder setViewport:viewport];
        [encoder setScissorRect:scissor];
    }
    draw(encoder, 1, seed);
    [encoder endEncoding];
    uint64_t encodeNS = now() - started;
    uint64_t completionNS;
    if (!complete(render, "render", &completionNS)) return nil;
    double begin = render.GPUStartTime, end = render.GPUEndTime;
    id gpuNS = isfinite(begin) && isfinite(end) && begin > 0 && end > begin
        ? @((end - begin) * 1.0e9)
        : [NSNull null];

    // Verify a fresh copy. A different seed on each round also makes an old
    // render target fail the check. Each variant keeps its own target.
    memset(staging.contents, 0xA5, staging.length);
    started = now();
    id<MTLCommandBuffer> readback = [queue commandBuffer];
    readback.label = @"verification blit";
    id<MTLBlitCommandEncoder> blit = [readback blitCommandEncoder];
    if (!blit) {
        fputs("create readback blit encoder failed\n", stderr);
        return nil;
    }
    [blit copyFromTexture:target sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0)
                sourceSize:MTLSizeMake(width, height, 1) toBuffer:staging destinationOffset:0
    destinationBytesPerRow:4 * width destinationBytesPerImage:0];
    [blit endEncoding];
    uint64_t blitCompletionNS;
    if (!complete(readback, "verification blit", &blitCompletionNS)) return nil;
    uint64_t readbackNS = now() - started;

    const uint8_t *actual = staging.contents;
    if (memcmp(expected, actual, 4 * width * height) != 0) {
        for (NSUInteger i = 0; i < 4 * width * height; ++i) {
            if (expected[i] != actual[i]) {
                fprintf(stderr, "pixel check failed at (%lu,%lu), channel %lu: got %u, expected %u\n",
                        (unsigned long)((i / 4) % width), (unsigned long)((i / 4) / width),
                        (unsigned long)(i % 4), (unsigned)actual[i], (unsigned)expected[i]);
                break;
            }
        }
        return nil;
    }
    return @{@"record": @"sample", @"variant": split ? @"split" : @"merged",
             @"draws": @2, @"render_commands": @1, @"render_encoders": @(split ? 2 : 1),
             @"seed": @(seed), @"exact_output": @YES, @"encode_ns": @(encodeNS),
             @"commit_to_completion_ns": @(completionNS), @"render_gpu_ns": gpuNS,
             @"readback_blit_ns": @(readbackNS)};
}

static bool run(NSUInteger width, NSUInteger height, NSUInteger repetitions) {
    id<MTLDevice> device = MTLCreateSystemDefaultDevice();
    if (!device || !device.hasUnifiedMemory) {
        fputs("a unified-memory Metal device is required\n", stderr);
        return false;
    }
    id<MTLCommandQueue> queue = [device newCommandQueue];
    id<MTLRenderPipelineState> pipeline = makePipeline(device);
    MTLTextureDescriptor *texture = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm
                                                                                     width:width height:height mipmapped:NO];
    texture.storageMode = MTLStorageModePrivate;
    texture.usage = MTLTextureUsageRenderTarget;
    id<MTLTexture> splitTarget = [device newTextureWithDescriptor:texture];
    id<MTLTexture> mergedTarget = [device newTextureWithDescriptor:texture];
    NSUInteger bytes = 4 * width * height;
    id<MTLBuffer> staging = [device newBufferWithLength:bytes options:MTLResourceStorageModeShared];
    if (!queue || !pipeline || !splitTarget || !mergedTarget || !staging) {
        fputs("could not initialize Metal render-pass resources\n", stderr);
        return false;
    }

    MTLRenderPassDescriptor *splitClear = pass(splitTarget, MTLLoadActionClear);
    MTLRenderPassDescriptor *splitLoad = pass(splitTarget, MTLLoadActionLoad);
    MTLRenderPassDescriptor *mergedClear = pass(mergedTarget, MTLLoadActionClear);
    NSMutableData *expected = [NSMutableData dataWithLength:bytes];
    if (!expected || !emit(@{@"record": @"configuration", @"schema": @1, @"device": device.name,
                             @"os": NSProcessInfo.processInfo.operatingSystemVersionString,
                             @"width": @(width), @"height": @(height), @"readback_bytes": @(bytes),
                             @"repetitions": @(repetitions), @"warmup_pairs": @(Warmups),
                             @"api_validation_environment": setting("MTL_DEBUG_LAYER"),
                             @"shader_validation_environment": setting("MTL_SHADER_VALIDATION")})) {
        return false;
    }

    NSUInteger gpuSamples[2] = {0, 0};
    for (NSUInteger round = 0; round < repetitions + Warmups; ++round) {
        uint32_t seed = (uint32_t)round;
        expectPixels(expected.mutableBytes, width, height, seed);
        for (NSUInteger position = 0; position < 2; ++position) {
            @autoreleasepool {
                bool split = (position + round) % 2 == 0;
                NSDictionary *sample = measure(queue, pipeline, split ? splitClear : mergedClear,
                                               split ? splitLoad : nil, staging, expected.bytes, split, seed);
                if (!sample) return false;
                if (round < Warmups) continue;
                gpuSamples[split ? 0 : 1] += sample[@"render_gpu_ns"] != [NSNull null];
                NSMutableDictionary *row = [sample mutableCopy];
                row[@"pair"] = @(round - Warmups + 1);
                row[@"position"] = @(position + 1);
                if (!emit(row)) return false;
            }
        }
    }
    return emit(@{@"record": @"summary", @"checked_pairs": @(repetitions),
                  @"split_gpu_timestamp_samples": @(gpuSamples[0]),
                  @"merged_gpu_timestamp_samples": @(gpuSamples[1])});
}

static long number(const char *text, long min, long max) {
    char *end = NULL;
    errno = 0;
    long parsed = strtol(text, &end, 10);
    return !errno && end != text && !*end && parsed >= min && parsed <= max ? parsed : 0;
}

int main(int argc, char **argv) {
    if (argc != 4) {
        fputs("usage: perf-metal-render-pass <width 4..2048> <height 4..2048> <pairs 3..200>\n", stderr);
        return 2;
    }
    long width = number(argv[1], MinExtent, MaxExtent), height = number(argv[2], MinExtent, MaxExtent);
    long repetitions = number(argv[3], MinRepeats, MaxRepeats);
    if (!width || !height || !repetitions) {
        fputs("invalid extent or pair count\n", stderr);
        return 2;
    }
    @autoreleasepool {
        return run((NSUInteger)width, (NSUInteger)height, (NSUInteger)repetitions) ? 0 : 1;
    }
}
