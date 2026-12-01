// SPDX-License-Identifier: GPL-3.0-or-later

import CoreVideo
import Foundation
import Metal
import Testing
@testable import Xenora

/// Read back actual GPU texture data through a Metal blit, including imported
/// textures whose storage mode may not permit CPU `getBytes` directly.
@MainActor
func videoTextureBytes(_ texture: MTLTexture, bytesPerPixel: Int) throws -> [UInt8] {
    let rowBytes = texture.width * bytesPerPixel
    let pitch = (rowBytes + 255) / 256 * 256
    let device = texture.device
    let buffer = try #require(device.makeBuffer(length: pitch * texture.height, options: .storageModeShared))
    let queue = try #require(device.makeCommandQueue())
    let command = try #require(queue.makeCommandBuffer())
    let encoder = try #require(command.makeBlitCommandEncoder())
    encoder.copy(from: texture, sourceSlice: 0, sourceLevel: 0,
                 sourceOrigin: MTLOrigin(x: 0, y: 0, z: 0),
                 sourceSize: MTLSize(width: texture.width, height: texture.height, depth: 1),
                 to: buffer, destinationOffset: 0, destinationBytesPerRow: pitch,
                 destinationBytesPerImage: pitch * texture.height)
    encoder.endEncoding()
    command.commit()
    command.waitUntilCompleted()
    try #require(command.status == .completed)
    return (0..<texture.height).flatMap { y in
        let row = buffer.contents().advanced(by: y * pitch).assumingMemoryBound(to: UInt8.self)
        return Array(UnsafeBufferPointer(start: row, count: rowBytes))
    }
}

@MainActor
struct VideoTextureCacheTests {
    // Distinct rows and four chroma groups exercise plane addressing, chroma
    // order, both neutral and colored values, and clipping near the limits.
    private let yBytes: [UInt8] = [16, 235, 84, 120, 0, 255, 51, 180, 100, 200, 48, 220, 125, 170, 205, 33]
    private let uvBytes: [UInt8] = [128, 128, 90, 240, 200, 40, 128, 180]

    private func makeBuffer(format: OSType, iosurface: Bool = true, width: Int = 4, height: Int = 4) throws -> CVPixelBuffer {
        var buffer: CVPixelBuffer?
        let attributes: CFDictionary? = iosurface ? [
            kCVPixelBufferIOSurfacePropertiesKey as String: [:] as [String: Any],
            kCVPixelBufferMetalCompatibilityKey as String: true,
        ] as CFDictionary : nil
        let status = CVPixelBufferCreate(kCFAllocatorDefault, width, height, format, attributes, &buffer)
        try #require(status == kCVReturnSuccess)
        return try #require(buffer)
    }

    private func fill(_ buffer: CVPixelBuffer, plane: Int?, bytes: [UInt8], rowBytes: Int, rows: Int) throws {
        try #require(CVPixelBufferLockBaseAddress(buffer, []) == kCVReturnSuccess)
        defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
        let base: UnsafeMutableRawPointer?
        let stride: Int
        if let plane {
            base = CVPixelBufferGetBaseAddressOfPlane(buffer, plane)
            stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, plane)
        } else {
            base = CVPixelBufferGetBaseAddress(buffer)
            stride = CVPixelBufferGetBytesPerRow(buffer)
        }
        let destination = try #require(base)
        try #require(stride >= rowBytes)
        bytes.withUnsafeBytes { source in
            for row in 0..<rows {
                destination.advanced(by: row * stride).copyMemory(
                    from: source.baseAddress!.advanced(by: row * rowBytes), byteCount: rowBytes)
            }
        }
    }

    @Test func bgraImportSharesLiveStorageAndSurvivesCacheFlush() throws {
        var buffer: CVPixelBuffer? = try makeBuffer(format: kCVPixelFormatType_32BGRA)
        let initial = (0..<64).map { UInt8($0) }
        let updated = initial.map { 255 - $0 }
        try fill(try #require(buffer), plane: nil, bytes: initial, rowBytes: 16, rows: 4)
        var cache: VideoTextureCache? = try VideoTextureCache()
        let imported = try #require(cache).importBuffer(try #require(buffer))
        #expect(imported.format == .bgra)
        #expect(imported.textures.count == 1)
        let texture = try #require(imported.textures.first)
        #expect(texture.pixelFormat == .bgra8Unorm)
        #expect(texture.width == 4)
        #expect(texture.height == 4)
        #expect(try videoTextureBytes(texture, bytesPerPixel: 4) == initial)

        // The previous blit completed. A new CPU write is visible through the
        // existing imported texture, which an independent upload could not do.
        try fill(try #require(buffer), plane: nil, bytes: updated, rowBytes: 16, rows: 4)
        buffer = nil
        cache?.flush()
        cache = nil
        #expect(try videoTextureBytes(texture, bytesPerPixel: 4) == updated)
        withExtendedLifetime(imported) {}
    }

    @Test func nv12PlanesAndConversionMatchIndependentControls() async throws {
        let cache = try VideoTextureCache()
        let converter = try VideoColorConverter(device: cache.device)
        for format: VideoPixelFormat in [.nv12VideoRange, .nv12FullRange] {
            var buffer: CVPixelBuffer? = try makeBuffer(format: format.coreVideo)
            try fill(try #require(buffer), plane: 0, bytes: yBytes, rowBytes: 4, rows: 4)
            try fill(try #require(buffer), plane: 1, bytes: uvBytes, rowBytes: 4, rows: 2)
            let imported = try cache.importBuffer(try #require(buffer))
            #expect(imported.format == format)
            #expect(imported.textures.count == 2)
            let y = imported.textures[0]
            let uv = imported.textures[1]
            #expect(y.pixelFormat == .r8Unorm)
            #expect(uv.pixelFormat == .rg8Unorm)
            #expect(y.width == 4 && y.height == 4)
            #expect(uv.width == 2 && uv.height == 2)
            #expect(try videoTextureBytes(y, bytesPerPixel: 1) == yBytes)
            #expect(try videoTextureBytes(uv, bytesPerPixel: 2) == uvBytes)
            // Independently change both planes, then release the caller's
            // reference. The cache owner must retain both live bindings.
            let updatedY = Array(yBytes.reversed())
            let updatedUV = Array(uvBytes.reversed())
            try fill(try #require(buffer), plane: 0, bytes: updatedY, rowBytes: 4, rows: 4)
            try fill(try #require(buffer), plane: 1, bytes: updatedUV, rowBytes: 4, rows: 2)
            buffer = nil
            cache.flush()
            #expect(try videoTextureBytes(y, bytesPerPixel: 1) == updatedY)
            #expect(try videoTextureBytes(uv, bytesPerPixel: 2) == updatedUV)
            for matrix: VideoColorMatrix in [.bt601, .bt709] {
                let converted = try await converter.convert(imported, matrix: matrix)
                #expect(converted.pixelFormat == .bgra8Unorm)
                let actual = try videoTextureBytes(converted, bytesPerPixel: 4)
                let expected = expectedBGRA(luma: updatedY, chroma: updatedUV, fullRange: format == .nv12FullRange, matrix: matrix)
                #expect(actual.count == expected.count)
                for index in 0..<expected.count {
                    let difference = abs(Int(actual[index]) - Int(expected[index]))
                    // One quantization unit allows Float vs Double rounding of
                    // the UNORM result. Alpha is required to be exact.
                    #expect(difference <= (index % 4 == 3 ? 0 : 1))
                }
            }
        }
    }

    @Test func independentKnownColorVectors() async throws {
        let cache = try VideoTextureCache()
        let converter = try VideoColorConverter(device: cache.device)
        // Two controls per row: a nonsaturated chromatic value and one with
        // clipped red and blue. RGB literals were independently derived from
        // the published standard coefficients and are ordered here as BGRA.
        let y: [UInt8] = [100, 100, 128, 128]
        let uv: [UInt8] = [90, 180, 240, 16]
        let cases: [(VideoPixelFormat, VideoColorMatrix, [UInt8], [UInt8])] = [
            (.nv12VideoRange, .bt601, [21, 70, 181, 255], [255, 178, 0, 255]),
            (.nv12FullRange, .bt601, [33, 76, 173, 255], [255, 169, 0, 255]),
            (.nv12VideoRange, .bt709, [18, 78, 191, 255], [255, 166, 0, 255]),
            (.nv12FullRange, .bt709, [29, 83, 182, 255], [255, 159, 0, 255]),
        ]
        for (format, matrix, first, second) in cases {
            let buffer = try makeBuffer(format: format.coreVideo)
            try fill(buffer, plane: 0, bytes: Array(repeating: y, count: 4).flatMap { $0 }, rowBytes: 4, rows: 4)
            try fill(buffer, plane: 1, bytes: uv + uv, rowBytes: 4, rows: 2)
            let imported = try cache.importBuffer(buffer)
            let output = try await converter.convert(imported, matrix: matrix)
            let actual = try videoTextureBytes(output, bytesPerPixel: 4)
            let row = first + first + second + second
            let expected = row + row + row + row
            try #require(actual.count == expected.count)
            for index in expected.indices {
                #expect(abs(Int(actual[index]) - Int(expected[index])) <= (index % 4 == 3 ? 0 : 1))
            }
        }
    }

    @Test func invalidPixelBuffersAreExplicitlyRejected() async throws {
        let cache = try VideoTextureCache()
        let wrongFormat = try makeBuffer(format: kCVPixelFormatType_32ARGB, iosurface: false)
        let noSurface = try makeBuffer(format: kCVPixelFormatType_32BGRA, iosurface: false)
        #expect(throws: VideoTextureCacheError.unsupportedPixelFormat) { try cache.importBuffer(wrongFormat) }
        #expect(throws: VideoTextureCacheError.missingIOSurface) { try cache.importBuffer(noSurface) }
        let oversized = try makeBuffer(format: kCVPixelFormatType_32BGRA, width: 4097, height: 1)
        #expect(throws: VideoTextureCacheError.invalidDimensions) { try cache.importBuffer(oversized) }
        let bgra = try cache.importBuffer(makeBuffer(format: kCVPixelFormatType_32BGRA))
        let converter = try VideoColorConverter(device: cache.device)
        await #expect(throws: VideoTextureCacheError.unsupportedPixelFormat) { _ = try await converter.convert(bgra, matrix: .bt709) }
    }

    /// Independent CPU oracle using published inverse Y'CbCr coefficients in
    /// byte space. The shader uses normalized inputs and derives green from
    /// luminance; this test directly expands the matrix in Double precision.
    private func expectedBGRA(luma: [UInt8], chroma: [UInt8], fullRange: Bool, matrix: VideoColorMatrix) -> [UInt8] {
        let coefficients: (redV: Double, greenU: Double, greenV: Double, blueU: Double)
        switch matrix {
        case .bt601: coefficients = (1.402, -0.344136, -0.714136, 1.772)
        case .bt709: coefficients = (1.5748, -0.187324, -0.468124, 1.8556)
        }
        func quantize(_ value: Double) -> UInt8 {
            UInt8(min(255, max(0, value.rounded())))
        }
        var pixels: [UInt8] = []
        for row in 0..<4 {
            for column in 0..<4 {
                let y = Double(luma[row * 4 + column])
                let chromaOffset = (row / 2 * 2 + column / 2) * 2
                let u = Double(chroma[chromaOffset]) - 128
                let v = Double(chroma[chromaOffset + 1]) - 128
                let brightness = fullRange ? y : (y - 16) * 255 / 219
                let scale = fullRange ? 1.0 : 255.0 / 224.0
                pixels.append(quantize(brightness + coefficients.blueU * u * scale))
                pixels.append(quantize(brightness + (coefficients.greenU * u + coefficients.greenV * v) * scale))
                pixels.append(quantize(brightness + coefficients.redV * v * scale))
                pixels.append(255)
            }
        }
        return pixels
    }
}
