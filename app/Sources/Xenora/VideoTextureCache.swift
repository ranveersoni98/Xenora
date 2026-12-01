// SPDX-License-Identifier: GPL-3.0-or-later

import CoreVideo
import Foundation
import Metal

/// Native output formats shared by the hardware decoder and texture importer.
enum VideoPixelFormat: Equatable {
    case bgra
    case nv12VideoRange
    case nv12FullRange

    var coreVideo: OSType {
        switch self {
        case .bgra: kCVPixelFormatType_32BGRA
        case .nv12VideoRange: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        case .nv12FullRange: kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        }
    }
}

enum VideoTextureCacheError: Error, Equatable {
    case noMetalDevice
    case cacheCreationFailed(CVReturn)
    case unsupportedPixelFormat
    case missingIOSurface
    case invalidDimensions
    case invalidPlanes
    case textureCreationFailed(CVReturn)
    case missingMetalTexture
    case missingPixelBuffer
    case wrongDevice
    case commandCreationFailed
    case commandFailed
    case conversionBusy
    case missingKernel
}

/// Owns the live Core Video bindings and the backing buffer. Keep this object
/// alive until every command buffer that uses its textures has completed.
@MainActor
final class ImportedVideoTextures {
    let format: VideoPixelFormat
    let textures: [MTLTexture]
    private let pixelBuffer: CVPixelBuffer
    private let bindings: [CVMetalTexture]

    fileprivate init(format: VideoPixelFormat, pixelBuffer: CVPixelBuffer, bindings: [CVMetalTexture], textures: [MTLTexture]) {
        self.format = format
        self.pixelBuffer = pixelBuffer
        self.bindings = bindings
        self.textures = textures
    }
}

/// Imports IOSurface-backed buffers using Core Video's live Metal bindings.
/// A failure is returned to the caller; the copy uploader is a separate API.
@MainActor
final class VideoTextureCache {
    let device: MTLDevice
    private let cache: CVMetalTextureCache

    init() throws {
        guard let device = MTLCreateSystemDefaultDevice() else {
            throw VideoTextureCacheError.noMetalDevice
        }
        self.device = device
        var cache: CVMetalTextureCache?
        let status = CVMetalTextureCacheCreate(kCFAllocatorDefault, nil, device, nil, &cache)
        guard status == kCVReturnSuccess, let cache else {
            throw VideoTextureCacheError.cacheCreationFailed(status)
        }
        self.cache = cache
    }

    func importFrame(_ frame: VideoFrame) throws -> ImportedVideoTextures {
        guard let buffer = frame.pixelBuffer else {
            throw VideoTextureCacheError.missingPixelBuffer
        }
        return try importBuffer(buffer)
    }

    func importBuffer(_ buffer: CVPixelBuffer) throws -> ImportedVideoTextures {
        let format: VideoPixelFormat
        switch CVPixelBufferGetPixelFormatType(buffer) {
        case kCVPixelFormatType_32BGRA: format = .bgra
        case kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange: format = .nv12VideoRange
        case kCVPixelFormatType_420YpCbCr8BiPlanarFullRange: format = .nv12FullRange
        default: throw VideoTextureCacheError.unsupportedPixelFormat
        }
        guard CVPixelBufferGetIOSurface(buffer) != nil else {
            throw VideoTextureCacheError.missingIOSurface
        }
        let width = CVPixelBufferGetWidth(buffer)
        let height = CVPixelBufferGetHeight(buffer)
        guard width > 0, height > 0, width <= 4096, height <= 4096 else {
            throw VideoTextureCacheError.invalidDimensions
        }

        let planes: [(MTLPixelFormat, Int, Int)]
        if format == .bgra {
            guard !CVPixelBufferIsPlanar(buffer) else {
                throw VideoTextureCacheError.invalidPlanes
            }
            planes = [(.bgra8Unorm, width, height)]
        } else {
            guard CVPixelBufferGetPlaneCount(buffer) == 2,
                  CVPixelBufferGetWidthOfPlane(buffer, 0) == width,
                  CVPixelBufferGetHeightOfPlane(buffer, 0) == height,
                  CVPixelBufferGetWidthOfPlane(buffer, 1) == (width + 1) / 2,
                  CVPixelBufferGetHeightOfPlane(buffer, 1) == (height + 1) / 2 else {
                throw VideoTextureCacheError.invalidPlanes
            }
            planes = [(.r8Unorm, width, height),
                      (.rg8Unorm, CVPixelBufferGetWidthOfPlane(buffer, 1), CVPixelBufferGetHeightOfPlane(buffer, 1))]
        }

        var bindings: [CVMetalTexture] = []
        var textures: [MTLTexture] = []
        for (index, plane) in planes.enumerated() {
            var binding: CVMetalTexture?
            let status = CVMetalTextureCacheCreateTextureFromImage(
                kCFAllocatorDefault, cache, buffer, nil, plane.0, plane.1, plane.2, index, &binding
            )
            guard status == kCVReturnSuccess, let binding else {
                throw VideoTextureCacheError.textureCreationFailed(status)
            }
            guard let texture = CVMetalTextureGetTexture(binding) else {
                throw VideoTextureCacheError.missingMetalTexture
            }
            bindings.append(binding)
            textures.append(texture)
        }
        return ImportedVideoTextures(format: format, pixelBuffer: buffer, bindings: bindings, textures: textures)
    }

    func flush() {
        CVMetalTextureCacheFlush(cache, 0)
    }
}

/// The explicit Y'CbCr matrix for the source image (ITU-R BT.601 or BT.709).
enum VideoColorMatrix: UInt32 {
    case bt601 = 0
    case bt709 = 1
}

/// Native conversion to BGRA8. The caller can suspend while the GPU executes;
/// the Core Video bindings remain alive through GPU completion.
@MainActor
final class VideoColorConverter {
    private let device: MTLDevice
    private let queue: MTLCommandQueue
    private let pipeline: MTLComputePipelineState
    private var conversionInFlight = false

    init(device: MTLDevice) throws {
        self.device = device
        guard let queue = device.makeCommandQueue() else {
            throw VideoTextureCacheError.commandCreationFailed
        }
        self.queue = queue
        let library = try device.makeLibrary(source: Self.source, options: nil)
        guard let kernel = library.makeFunction(name: "nv12_to_bgra") else {
            throw VideoTextureCacheError.missingKernel
        }
        self.pipeline = try device.makeComputePipelineState(function: kernel)
    }

    func convert(_ input: ImportedVideoTextures, matrix: VideoColorMatrix) async throws -> MTLTexture {
        guard input.textures.allSatisfy({ $0.device === device }) else {
            throw VideoTextureCacheError.wrongDevice
        }
        guard input.format != .bgra else {
            throw VideoTextureCacheError.unsupportedPixelFormat
        }
        guard !conversionInFlight else { throw VideoTextureCacheError.conversionBusy }
        conversionInFlight = true
        defer { conversionInFlight = false }
        let luma = input.textures[0]
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm, width: luma.width, height: luma.height, mipmapped: false
        )
        descriptor.usage = [.shaderRead, .shaderWrite]
        descriptor.storageMode = .shared
        guard let output = device.makeTexture(descriptor: descriptor) else {
            throw VideoTextureCacheError.missingMetalTexture
        }
        guard let command = queue.makeCommandBuffer(), let encoder = command.makeComputeCommandEncoder() else {
            throw VideoTextureCacheError.commandCreationFailed
        }
        var flags = SIMD2<UInt32>(matrix.rawValue, input.format == .nv12FullRange ? 1 : 0)
        encoder.setComputePipelineState(pipeline)
        encoder.setTexture(luma, index: 0)
        encoder.setTexture(input.textures[1], index: 1)
        encoder.setTexture(output, index: 2)
        encoder.setBytes(&flags, length: MemoryLayout<SIMD2<UInt32>>.stride, index: 0)
        let groupWidth = pipeline.threadExecutionWidth
        let groupHeight = max(1, pipeline.maxTotalThreadsPerThreadgroup / groupWidth)
        encoder.dispatchThreads(MTLSize(width: luma.width, height: luma.height, depth: 1),
                                threadsPerThreadgroup: MTLSize(width: groupWidth, height: groupHeight, depth: 1))
        encoder.endEncoding()
        let completed = await withCheckedContinuation { continuation in
            command.addCompletedHandler { finished in
                continuation.resume(returning: finished.status == .completed)
            }
            command.commit()
        }
        withExtendedLifetime(input) {}
        guard completed else {
            throw VideoTextureCacheError.commandFailed
        }
        return output
    }

    private static let source = """
    #include <metal_stdlib>
    using namespace metal;
    kernel void nv12_to_bgra(texture2d<float, access::read> yPlane [[texture(0)]],
                             texture2d<float, access::read> uvPlane [[texture(1)]],
                             texture2d<float, access::write> output [[texture(2)]],
                             constant uint2& flags [[buffer(0)]],
                             uint2 position [[thread_position_in_grid]]) {
        if (position.x >= output.get_width() || position.y >= output.get_height()) return;
        float yByte = yPlane.read(position).r * 255.0f;
        float2 uvBytes = uvPlane.read(position / 2).rg * 255.0f;
        bool fullRange = flags.y != 0;
        float y = fullRange ? yByte / 255.0f : (yByte - 16.0f) / 219.0f;
        float2 chroma = (uvBytes - 128.0f) / (fullRange ? 255.0f : 224.0f);
        float kr = flags.x == 0 ? 0.299f : 0.2126f;
        float kb = flags.x == 0 ? 0.114f : 0.0722f;
        float kg = 1.0f - kr - kb;
        float r = y + 2.0f * (1.0f - kr) * chroma.y;
        float b = y + 2.0f * (1.0f - kb) * chroma.x;
        float g = (y - kr * r - kb * b) / kg;
        output.write(float4(clamp(float3(r, g, b), 0.0f, 1.0f), 1.0f), position);
    }
    """
}
