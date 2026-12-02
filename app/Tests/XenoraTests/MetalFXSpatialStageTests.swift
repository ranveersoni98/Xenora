// SPDX-License-Identifier: GPL-3.0-or-later
//
// Native Metal checks of the MetalFX spatial stage and of the Guest
// Presentation encoder that uses it. They need an Apple GPU that MetalFX
// supports and are disabled, not passed, elsewhere. Run them with
// MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=1 for API and shader validation.
//
// Expected pixels come from the definition of an upscaler, not from MetalFX:
// a uniform image stays uniform, and pixels far from a hard edge keep the
// color of their side of it.

import Foundation
import Metal
import MetalFX
import Testing
@testable import Xenora

private let metalFXSpatialSupported =
    MTLCreateSystemDefaultDevice().map(MTLFXSpatialScalerDescriptor.supportsDevice) ?? false

enum MetalTestSupport {
    /// A shared texture holding `rgba` (tightly packed RGBA8 rows).
    static func texture(
        _ device: MTLDevice, width: Int, height: Int, rgba: [UInt8],
        format: MTLPixelFormat = .rgba8Unorm, usage: MTLTextureUsage = [.shaderRead]
    ) throws -> MTLTexture {
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: format, width: width, height: height, mipmapped: false)
        descriptor.usage = usage
        descriptor.storageMode = .shared
        let texture = try #require(device.makeTexture(descriptor: descriptor))
        rgba.withUnsafeBytes { bytes in
            texture.replace(
                region: MTLRegionMake2D(0, 0, width, height), mipmapLevel: 0,
                withBytes: bytes.baseAddress!, bytesPerRow: width * 4)
        }
        return texture
    }

    static func uniform(_ pixel: [UInt8], width: Int, height: Int) -> [UInt8] {
        Array([[UInt8]](repeating: pixel, count: width * height).joined())
    }

    /// Copies any 4-byte-per-pixel texture, including a private one, to the CPU.
    static func readBytes(_ texture: MTLTexture, queue: MTLCommandQueue) throws -> [UInt8] {
        let bytesPerRow = texture.width * 4
        let buffer = try #require(queue.device.makeBuffer(
            length: bytesPerRow * texture.height, options: .storageModeShared))
        let command = try #require(queue.makeCommandBuffer())
        let blit = try #require(command.makeBlitCommandEncoder())
        blit.copy(
            from: texture, sourceSlice: 0, sourceLevel: 0,
            sourceOrigin: MTLOrigin(x: 0, y: 0, z: 0),
            sourceSize: MTLSize(width: texture.width, height: texture.height, depth: 1),
            to: buffer, destinationOffset: 0,
            destinationBytesPerRow: bytesPerRow,
            destinationBytesPerImage: bytesPerRow * texture.height)
        blit.endEncoding()
        command.commit()
        command.waitUntilCompleted()
        #expect(command.status == .completed)
        let pointer = buffer.contents().bindMemory(to: UInt8.self, capacity: buffer.length)
        return Array(UnsafeBufferPointer(start: pointer, count: buffer.length))
    }

    static func pixel(_ bytes: [UInt8], width: Int, x: Int, y: Int) -> [UInt8] {
        let start = (y * width + x) * 4
        return Array(bytes[start..<start + 4])
    }

    static func within(_ actual: [UInt8], _ expected: [UInt8], tolerance: Int) -> Bool {
        zip(actual, expected).allSatisfy { abs(Int($0) - Int($1)) <= tolerance }
    }
}

@Suite(.enabled(if: metalFXSpatialSupported, "needs a GPU that MetalFX spatial scaling supports"))
struct MetalFXSpatialStageTests {
    let device: MTLDevice
    let queue: MTLCommandQueue

    init() throws {
        device = try #require(MTLCreateSystemDefaultDevice())
        queue = try #require(device.makeCommandQueue())
    }

    private func upscale(
        _ stage: MetalFXSpatialStage, rgba: [UInt8], input: PixelSize, output: PixelSize
    ) throws -> [UInt8] {
        let source = try MetalTestSupport.texture(device, width: input.width, height: input.height, rgba: rgba)
        let command = try #require(queue.makeCommandBuffer())
        let result = try stage.encode(
            input: source,
            configuration: MetalFXSpatialConfiguration(input: input, output: output),
            commandBuffer: command)
        command.commit()
        command.waitUntilCompleted()
        #expect(command.status == .completed, "\(String(describing: command.error))")
        #expect(result.width == output.width && result.height == output.height)
        #expect(result.storageMode == .private)
        return try MetalTestSupport.readBytes(result, queue: queue)
    }

    /// Tolerance for 8-bit color passing through MetalFX's perceptual processing:
    /// one step of rounding in each direction.
    private let roundingTolerance = 1

    @Test func uniformColorStaysUniform() throws {
        let stage = try MetalFXSpatialStage(device: device)
        let color: [UInt8] = [51, 102, 204, 255]
        let output = try upscale(
            stage, rgba: MetalTestSupport.uniform(color, width: 64, height: 64),
            input: PixelSize(width: 64, height: 64), output: PixelSize(width: 128, height: 128))
        var worst = 0
        for start in stride(from: 0, to: output.count, by: 4) {
            for channel in 0..<3 {
                worst = max(worst, abs(Int(output[start + channel]) - Int(color[channel])))
            }
        }
        #expect(worst <= roundingTolerance, "largest channel difference \(worst)")
    }

    @Test func pixelsAwayFromAHardEdgeKeepTheirSide() throws {
        let stage = try MetalFXSpatialStage(device: device)
        let black: [UInt8] = [0, 0, 0, 255], white: [UInt8] = [255, 255, 255, 255]
        var rgba: [UInt8] = []
        for _ in 0..<64 { for x in 0..<64 { rgba += x < 32 ? black : white } }
        let output = try upscale(
            stage, rgba: rgba,
            input: PixelSize(width: 64, height: 64), output: PixelSize(width: 128, height: 128))
        // The edge maps to output column 64. Stay 8 output pixels clear of it,
        // past any filter footprint a 2x spatial upscaler would plausibly use.
        for y in stride(from: 0, to: 128, by: 7) {
            for x in Array(0..<56) + Array(72..<128) {
                let expected = x < 64 ? black : white
                let actual = MetalTestSupport.pixel(output, width: 128, x: x, y: y)
                #expect(MetalTestSupport.within(Array(actual[0..<3]), Array(expected[0..<3]), tolerance: roundingTolerance),
                        "pixel (\(x), \(y)) = \(actual)")
            }
        }
    }

    @Test func theScalerIsReusedUntilTheConfigurationChanges() throws {
        let stage = try MetalFXSpatialStage(device: device)
        let rgba = MetalTestSupport.uniform([10, 20, 30, 255], width: 32, height: 32)
        let input = PixelSize(width: 32, height: 32)
        for _ in 0..<3 {
            _ = try upscale(stage, rgba: rgba, input: input, output: PixelSize(width: 64, height: 64))
        }
        #expect(stage.scalerCreations == 1)
        _ = try upscale(stage, rgba: rgba, input: input, output: PixelSize(width: 96, height: 64))
        #expect(stage.scalerCreations == 2)
        _ = try upscale(stage, rgba: rgba, input: input, output: PixelSize(width: 96, height: 64))
        #expect(stage.scalerCreations == 2)
    }

    @Test(arguments: [
        (PixelSize(width: 0, height: 8), PixelSize(width: 16, height: 16)),
        (PixelSize(width: 8, height: 8), PixelSize(width: 16_385, height: 16)),
    ])
    func invalidDimensionsAreRefusedBeforeMetalFX(input: PixelSize, output: PixelSize) throws {
        let stage = try MetalFXSpatialStage(device: device)
        #expect(throws: MetalFXStageError.invalidDimensions(input: input, output: output)) {
            try stage.prepare(MetalFXSpatialConfiguration(input: input, output: output))
        }
        #expect(stage.scalerCreations == 0)
    }

    @Test(arguments: [PixelSize(width: 32, height: 32), PixelSize(width: 16, height: 64)])
    func nonEnlargingOutputIsRefused(output: PixelSize) throws {
        let stage = try MetalFXSpatialStage(device: device)
        let input = PixelSize(width: 32, height: 32)
        #expect(throws: MetalFXStageError.notAnUpscale(input: input, output: output)) {
            try stage.prepare(MetalFXSpatialConfiguration(input: input, output: output))
        }
        #expect(stage.scalerCreations == 0)
    }

    @Test func unsupportedPixelFormatsAreRefused() throws {
        let stage = try MetalFXSpatialStage(device: device)
        var configuration = MetalFXSpatialConfiguration(
            input: PixelSize(width: 8, height: 8), output: PixelSize(width: 16, height: 16))
        configuration.inputFormat = .r8Uint
        #expect(throws: MetalFXStageError.unsupportedPixelFormat(MTLPixelFormat.r8Uint.rawValue)) {
            try stage.prepare(configuration)
        }
        #expect(stage.scalerCreations == 0)
    }

    @Test func aMismatchedInputTextureIsRefused() throws {
        let stage = try MetalFXSpatialStage(device: device)
        let wrongSize = try MetalTestSupport.texture(
            device, width: 16, height: 16, rgba: MetalTestSupport.uniform([0, 0, 0, 255], width: 16, height: 16))
        let command = try #require(queue.makeCommandBuffer())
        #expect(throws: MetalFXStageError.self) {
            _ = try stage.encode(
                input: wrongSize,
                configuration: MetalFXSpatialConfiguration(
                    input: PixelSize(width: 32, height: 32), output: PixelSize(width: 64, height: 64)),
                commandBuffer: command)
        }
        let writeOnly = try MetalTestSupport.texture(
            device, width: 32, height: 32, rgba: MetalTestSupport.uniform([0, 0, 0, 255], width: 32, height: 32),
            usage: [.shaderWrite])
        #expect(throws: MetalFXStageError.self) {
            _ = try stage.encode(
                input: writeOnly,
                configuration: MetalFXSpatialConfiguration(
                    input: PixelSize(width: 32, height: 32), output: PixelSize(width: 64, height: 64)),
                commandBuffer: command)
        }
    }

    @Test func halfFloatLinearConfigurationCreatesAScaler() throws {
        let stage = try MetalFXSpatialStage(device: device)
        try stage.prepare(MetalFXSpatialConfiguration(
            input: PixelSize(width: 64, height: 36), output: PixelSize(width: 128, height: 72),
            inputFormat: .rgba16Float, outputFormat: .rgba16Float, colorProcessing: .linear))
        #expect(stage.scalerCreations == 1)
        // 128 × 72 pixels at 8 bytes each, before any allocator padding.
        #expect(stage.outputTextureBytes >= 128 * 72 * 8)
    }

    @Test func repeatedCreationAndReleaseLeavesNothingAllocated() throws {
        let stage = try MetalFXSpatialStage(device: device)
        let input = PixelSize(width: 48, height: 27)
        for cycle in 0..<24 {
            let output = PixelSize(width: 96 + (cycle % 3) * 16, height: 54)
            try stage.prepare(MetalFXSpatialConfiguration(input: input, output: output))
            #expect(stage.outputTextureBytes >= output.width * output.height * 4)
            stage.releaseResources()
            #expect(stage.outputTextureBytes == 0)
            #expect(stage.configuration == nil)
        }
        #expect(stage.scalerCreations == 24)
    }
}

/// The real Guest Presentation encoder, drawing into an offscreen target.
@MainActor
@Suite(.enabled(if: metalFXSpatialSupported, "needs a GPU that MetalFX spatial scaling supports"))
struct GuestPresentationScalingTests {
    let device: MTLDevice
    let queue: MTLCommandQueue
    let renderer: GuestSurfaceRenderer

    init() throws {
        device = try #require(MTLCreateSystemDefaultDevice())
        queue = try #require(device.makeCommandQueue())
        renderer = try GuestSurfaceRenderer(device: device)
    }

    private func frame(_ size: PixelSize, color: [UInt8], sequence: UInt64 = 1) -> LiveGuestFrame {
        LiveGuestFrame(
            sequence: sequence, width: size.width, height: size.height, presentedNanoseconds: 0,
            rgba: Data(MetalTestSupport.uniform(color, width: size.width, height: size.height)),
            sha256: [UInt8](repeating: 0, count: 32))
    }

    /// Presents into a BGRA8 target like the drawable and returns its bytes.
    private func present(
        target: PixelSize, liveResize: Bool = false
    ) throws -> (plan: PresentationScalingPlan?, bgra: [UInt8]) {
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm, width: target.width, height: target.height, mipmapped: false)
        descriptor.usage = [.renderTarget, .shaderRead]
        descriptor.storageMode = .shared
        let texture = try #require(device.makeTexture(descriptor: descriptor))
        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = texture
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        pass.colorAttachments[0].clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 1)
        let command = try #require(queue.makeCommandBuffer())
        let plan = renderer.encodePresentation(
            into: pass, target: target, commandBuffer: command, liveResize: liveResize)
        command.commit()
        command.waitUntilCompleted()
        #expect(command.status == .completed, "\(String(describing: command.error))")
        return (plan, try MetalTestSupport.readBytes(texture, queue: queue))
    }

    private let rgba: [UInt8] = [200, 100, 50, 255]
    private var bgra: [UInt8] { [rgba[2], rgba[1], rgba[0], rgba[3]] }
    private let black: [UInt8] = [0, 0, 0, 255]

    @Test func offDrawsConventionallyWithPillarboxes() throws {
        renderer.scaling = .off
        renderer.update(frame: frame(PixelSize(width: 4, height: 4), color: rgba))
        let (plan, pixels) = try present(target: PixelSize(width: 16, height: 8))
        #expect(plan?.path == .conventional)
        #expect(plan?.note == nil)
        #expect(MetalTestSupport.pixel(pixels, width: 16, x: 1, y: 4) == black)
        #expect(MetalTestSupport.pixel(pixels, width: 16, x: 8, y: 4) == bgra)
        #expect(renderer.metalFXOutputBytes == 0)
    }

    @Test func metalFXSpatialFillsTheFittedRectangle() throws {
        renderer.scaling = .metalFXSpatial
        renderer.update(frame: frame(PixelSize(width: 32, height: 32), color: rgba))
        let target = PixelSize(width: 128, height: 64)
        let (plan, pixels) = try present(target: target)
        #expect(plan?.path == .metalFXSpatial, "\(String(describing: plan?.note))")
        #expect(plan?.output == PixelSize(width: 64, height: 64))
        #expect(renderer.metalFXOutputBytes >= 64 * 64 * 4)
        // Pillarboxes occupy columns 0..<32 and 96..<128.
        for y in stride(from: 0, to: 64, by: 9) {
            for x in [0, 31, 96, 127] {
                #expect(MetalTestSupport.pixel(pixels, width: 128, x: x, y: y) == black, "(\(x), \(y))")
            }
            for x in stride(from: 32, to: 96, by: 5) {
                let actual = MetalTestSupport.pixel(pixels, width: 128, x: x, y: y)
                #expect(MetalTestSupport.within(actual, bgra, tolerance: 1), "(\(x), \(y)) = \(actual)")
            }
        }
    }

    @Test func liveResizeUsesConventionalFilteringAndReleasesMetalFXMemory() throws {
        renderer.scaling = .metalFXSpatial
        renderer.update(frame: frame(PixelSize(width: 32, height: 32), color: rgba))
        _ = try present(target: PixelSize(width: 64, height: 64))
        #expect(renderer.metalFXOutputBytes > 0)
        let (plan, _) = try present(target: PixelSize(width: 80, height: 64), liveResize: true)
        #expect(plan?.path == .conventional)
        #expect(plan?.note?.contains("resized") == true)
        #expect(renderer.metalFXOutputBytes == 0)
    }

    @Test func automaticDoesNotUseMetalFXToShrink() throws {
        renderer.scaling = .automatic
        renderer.update(frame: frame(PixelSize(width: 64, height: 64), color: rgba))
        let (plan, pixels) = try present(target: PixelSize(width: 32, height: 32))
        #expect(plan?.path == .conventional)
        #expect(plan?.note?.contains("only enlarges") == true)
        #expect(MetalTestSupport.pixel(pixels, width: 32, x: 16, y: 16) == bgra)
    }

    @Test func scalerIsRecreatedOnlyWhenTheOutputSizeChanges() throws {
        renderer.scaling = .metalFXSpatial
        renderer.update(frame: frame(PixelSize(width: 32, height: 32), color: rgba))
        for sequence in 2...4 {
            renderer.update(frame: frame(PixelSize(width: 32, height: 32), color: rgba, sequence: UInt64(sequence)))
            _ = try present(target: PixelSize(width: 96, height: 96))
        }
        #expect(renderer.metalFXScalerCreations == 1)
        _ = try present(target: PixelSize(width: 128, height: 128))
        #expect(renderer.metalFXScalerCreations == 2)
    }

    @Test func switchingOffReleasesMetalFXMemory() throws {
        renderer.scaling = .metalFXSpatial
        renderer.update(frame: frame(PixelSize(width: 32, height: 32), color: rgba))
        _ = try present(target: PixelSize(width: 64, height: 64))
        #expect(renderer.metalFXOutputBytes > 0)
        renderer.scaling = .off
        let (plan, _) = try present(target: PixelSize(width: 64, height: 64))
        #expect(plan?.path == .conventional)
        #expect(renderer.metalFXOutputBytes == 0)
    }

    @Test func noFrameMeansNoPlan() throws {
        renderer.scaling = .metalFXSpatial
        let (plan, pixels) = try present(target: PixelSize(width: 8, height: 8))
        #expect(plan == nil)
        #expect(MetalTestSupport.pixel(pixels, width: 8, x: 4, y: 4) == black)
    }
}
