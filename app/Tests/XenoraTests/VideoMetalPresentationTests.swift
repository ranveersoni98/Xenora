// SPDX-License-Identifier: GPL-3.0-or-later

import CoreVideo
import Foundation
import Metal
import Testing
@testable import Xenora

@MainActor
struct VideoMetalPresentationTests {
    private let black: [UInt8] = [0, 0, 0, 255]

    private func buffer(format: VideoPixelFormat, width: Int, height: Int) throws -> CVPixelBuffer {
        var result: CVPixelBuffer?
        let attributes = [
            kCVPixelBufferIOSurfacePropertiesKey as String: [:] as [String: Any],
            kCVPixelBufferMetalCompatibilityKey as String: true,
        ] as CFDictionary
        try #require(CVPixelBufferCreate(kCFAllocatorDefault, width, height, format.coreVideo, attributes, &result) == kCVReturnSuccess)
        return try #require(result)
    }

    private func fill(_ image: CVPixelBuffer, plane: Int?, rows: [[UInt8]]) throws {
        try #require(CVPixelBufferLockBaseAddress(image, []) == kCVReturnSuccess)
        defer { CVPixelBufferUnlockBaseAddress(image, []) }
        let base: UnsafeMutableRawPointer?
        let stride: Int
        if let plane {
            base = CVPixelBufferGetBaseAddressOfPlane(image, plane)
            stride = CVPixelBufferGetBytesPerRowOfPlane(image, plane)
        } else {
            base = CVPixelBufferGetBaseAddress(image)
            stride = CVPixelBufferGetBytesPerRow(image)
        }
        let destination = try #require(base)
        for (index, row) in rows.enumerated() {
            try #require(stride >= row.count)
            row.withUnsafeBytes {
                destination.advanced(by: stride * index).copyMemory(from: $0.baseAddress!, byteCount: row.count)
            }
        }
    }

    private func target(
        device: MTLDevice, width: Int, height: Int,
        format: MTLPixelFormat = .bgra8Unorm, usage: MTLTextureUsage = .renderTarget
    ) throws -> MTLTexture {
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: format, width: width, height: height, mipmapped: false)
        descriptor.usage = usage
        descriptor.storageMode = .private
        return try #require(device.makeTexture(descriptor: descriptor))
    }

    @Test func bgraOrientationAndAspectFitBothAxes() async throws {
        let cache = try VideoTextureCache()
        let renderer = try VideoMetalRenderer(device: cache.device)
        let image = try buffer(format: .bgra, width: 2, height: 2)
        // Four distinct corners, including distinct alpha values. The bytes
        // are in Core Video BGRA order and must be preserved by nearest sampling.
        let a: [UInt8] = [31, 51, 71, 255]
        let b: [UInt8] = [96, 64, 32, 192]
        let c: [UInt8] = [11, 22, 33, 128]
        let d: [UInt8] = [80, 70, 60, 96]
        try fill(image, plane: nil, rows: [a + b, c + d])
        let imported = try cache.importBuffer(image)
        let top = a + a + b + b
        let bottom = c + c + d + d
        let letterbox = try target(device: cache.device, width: 4, height: 6)
        try await renderer.render(imported, matrix: nil, into: letterbox)
        let bar = black + black + black + black
        let expectedLetterbox = bar + top + top + bottom + bottom + bar
        #expect(try videoTextureBytes(letterbox, bytesPerPixel: 4) == expectedLetterbox)

        let pillarbox = try target(device: cache.device, width: 6, height: 4)
        try await renderer.render(imported, matrix: .bt709, into: pillarbox)
        let leftRightTop = black + top + black
        let leftRightBottom = black + bottom + black
        let expectedPillarbox = leftRightTop + leftRightTop + leftRightBottom + leftRightBottom
        #expect(try videoTextureBytes(pillarbox, bytesPerPixel: 4) == expectedPillarbox)

        // Clearing a previously used target must remove both image and bars.
        try await renderer.render(nil, matrix: nil, into: letterbox)
        #expect(try videoTextureBytes(letterbox, bytesPerPixel: 4) == Array(repeating: black, count: 24).flatMap { $0 })
    }

    @Test func nv12KnownAnswerMatricesRangesAndChromaQuadrants() async throws {
        let cache = try VideoTextureCache()
        let renderer = try VideoMetalRenderer(device: cache.device)
        let output = try target(device: cache.device, width: 8, height: 10)
        // Inverse Y'CbCr matrix controls independently evaluated in decimal
        // arithmetic from ITU-R BT.601-7 / BT.709-6 (Kr,Kb: 0.299,0.114 and
        // 0.2126,0.0722). CoreVideo CVPixelBuffer.h defines 420v code
        // ranges [16,235] and [16,240], and 420f full-range codes. All values
        // below are quantized/clipped BGRA bytes, with opaque alpha.
        let cases: [(VideoPixelFormat, VideoColorMatrix, [[UInt8]])] = [
            (.nv12VideoRange, .bt601, [
                [0,0,0,255], [21,70,181,255], [255,255,255,255], [44,94,204,255],
                [255,178,0,255], [161,66,0,255], [255,238,12,255], [255,225,154,255],
            ]),
            (.nv12FullRange, .bt601, [
                [16,16,16,255], [33,76,173,255], [235,235,235,255], [53,96,193,255],
                [255,169,0,255], [156,73,11,255], [255,221,23,255], [255,209,147,255],
            ]),
            (.nv12VideoRange, .bt709, [
                [0,0,0,255], [18,78,191,255], [255,255,255,255], [41,101,214,255],
                [255,166,0,255], [166,65,0,255], [255,227,0,255], [255,223,146,255],
            ]),
            (.nv12FullRange, .bt709, [
                [16,16,16,255], [29,83,182,255], [235,235,235,255], [49,103,202,255],
                [255,159,0,255], [160,72,4,255], [255,211,4,255], [255,208,140,255],
            ]),
        ]
        for (format, matrix, colors) in cases {
            let image = try buffer(format: format, width: 4, height: 4)
            try fill(image, plane: 0, rows: [[16,16,100,100], [235,235,120,120], [128,128,64,64], [180,180,200,200]])
            try fill(image, plane: 1, rows: [[128,128,90,180], [240,16,180,90]])
            let imported = try cache.importBuffer(image)
            try await renderer.render(imported, matrix: matrix, into: output)
            let actual = try videoTextureBytes(output, bytesPerPixel: 4)
            let bar = Array(repeating: black, count: 8).flatMap { $0 }
            var expected = bar
            for row in 0..<4 {
                let left = Array(repeating: colors[row * 2], count: 4).flatMap { $0 }
                let right = Array(repeating: colors[row * 2 + 1], count: 4).flatMap { $0 }
                expected += left + right + left + right
            }
            expected += bar
            try #require(actual.count == expected.count)
            for index in expected.indices {
                // One unit of UNORM quantization tolerance for color within
                // the image. Letterboxing and opaque alpha must be exact.
                let isBar = index < bar.count || index >= expected.count - bar.count
                let tolerance = isBar || index % 4 == 3 ? 0 : 1
                #expect(abs(Int(actual[index]) - Int(expected[index])) <= tolerance,
                        "\(format), \(matrix), byte \(index)")
            }
        }
    }

    @Test func invalidTargetsAndMissingMatrixDoNotPreventLaterPresentation() async throws {
        let cache = try VideoTextureCache()
        let renderer = try VideoMetalRenderer(device: cache.device)
        let image = try buffer(format: .nv12VideoRange, width: 2, height: 2)
        try fill(image, plane: 0, rows: [[235,235], [235,235]])
        try fill(image, plane: 1, rows: [[128,128]])
        let imported = try cache.importBuffer(image)
        let valid = try target(device: cache.device, width: 2, height: 2)
        let wrongFormat = try target(device: cache.device, width: 2, height: 2, format: .rgba8Unorm)
        let noRenderUsage = try target(device: cache.device, width: 2, height: 2, usage: .shaderRead)
        await #expect(throws: VideoMetalPresentationError.missingColorMatrix) {
            try await renderer.render(imported, matrix: nil, into: valid)
        }
        await #expect(throws: VideoMetalPresentationError.invalidTarget) {
            try await renderer.render(imported, matrix: .bt601, into: wrongFormat)
        }
        await #expect(throws: VideoMetalPresentationError.invalidTarget) {
            try await renderer.render(imported, matrix: .bt601, into: noRenderUsage)
        }
        let bgra = try cache.importBuffer(buffer(format: .bgra, width: 2, height: 2))
        await #expect(throws: VideoMetalPresentationError.invalidTarget) {
            try await renderer.render(bgra, matrix: nil, into: bgra.textures[0])
        }
        let surface = try #require(bgra.textures[0].iosurface)
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .bgra8Unorm, width: 2, height: 2, mipmapped: false)
        descriptor.storageMode = .shared
        descriptor.usage = .renderTarget
        let alias = try #require(cache.device.makeTexture(descriptor: descriptor, iosurface: surface, plane: bgra.textures[0].iosurfacePlane))
        #expect(alias !== bgra.textures[0])
        await #expect(throws: VideoMetalPresentationError.invalidTarget) {
            try await renderer.render(bgra, matrix: nil, into: alias)
        }
        try await renderer.render(imported, matrix: .bt601, into: valid)
        #expect(try videoTextureBytes(valid, bytesPerPixel: 4) == Array(repeating: UInt8(255), count: 16))
    }

    @Test func importedBackingSurvivesCallerReleaseAndCacheFlush() async throws {
        var cache: VideoTextureCache? = try VideoTextureCache()
        let device = try #require(cache).device
        let renderer = try VideoMetalRenderer(device: device)
        var image: CVPixelBuffer? = try buffer(format: .bgra, width: 2, height: 2)
        let old: [UInt8] = [1,2,3,255, 4,5,6,255]
        let new: [UInt8] = [45,67,89,255, 123,145,167,255]
        try fill(try #require(image), plane: nil, rows: [old, old])
        var imported: ImportedVideoTextures? = try #require(cache).importBuffer(try #require(image))
        let output = try target(device: device, width: 2, height: 2)
        try await renderer.render(imported, matrix: nil, into: output)
        #expect(try videoTextureBytes(output, bytesPerPixel: 4) == old + old)

        // Apple CVMetalTextureCache.h identifies the CVMetalTexture as the
        // live binding that prevents the image being recycled while in use.
        // Update the existing image after GPU completion, then release the
        // caller's pixel buffer and the cache before rendering that binding.
        try fill(try #require(image), plane: nil, rows: [new, old])
        image = nil
        cache?.flush()
        cache = nil
        try await renderer.render(imported, matrix: nil, into: output)
        imported = nil
        #expect(try videoTextureBytes(output, bytesPerPixel: 4) == new + old)
    }
}
