// SPDX-License-Identifier: GPL-3.0-or-later
// Native offscreen tests of the authored Temporal Fixture comparison encoder.

import CoreGraphics
import Foundation
import ImageIO
import Metal
import MetalFX
import Testing
import UniformTypeIdentifiers
@testable import Xenora

private let comparisonTemporalScaleSupported: Bool = {
    guard let device = MTLCreateSystemDefaultDevice(), MTLFXTemporalScalerDescriptor.supportsDevice(device) else {
        return false
    }
    let low = MTLFXTemporalScalerDescriptor.supportedInputContentMinScale(device: device)
    let high = MTLFXTemporalScalerDescriptor.supportedInputContentMaxScale(device: device)
    return low <= 2 && 2 <= high
}()

struct TemporalComparisonLayoutTests {
    @Test func equalPanelsUseWholeDrawablePixels() throws {
        let even = try #require(TemporalComparisonLayout(drawable: PixelSize(width: 8, height: 6)))
        #expect(even.panelSize == PixelSize(width: 4, height: 6))
        #expect(even.leftX == 0)
        #expect(even.rightX == 4)

        let odd = try #require(TemporalComparisonLayout(drawable: PixelSize(width: 9, height: 7)))
        #expect(odd.panelSize == PixelSize(width: 4, height: 7))
        #expect(odd.leftX == 0)
        #expect(odd.rightX == 5)
    }

    @Test func tinyDrawablesNeedRoomForBothPanels() throws {
        let two = try #require(TemporalComparisonLayout(drawable: PixelSize(width: 2, height: 1)))
        #expect(two.panelSize == PixelSize(width: 1, height: 1))
        #expect(two.leftX == 0)
        #expect(two.rightX == 1)

        let three = try #require(TemporalComparisonLayout(drawable: PixelSize(width: 3, height: 1)))
        #expect(three.panelSize == PixelSize(width: 1, height: 1))
        #expect(three.leftX == 0)
        #expect(three.rightX == 2)
        for size in [PixelSize(width: 1, height: 1), PixelSize(width: 0, height: 8),
                     PixelSize(width: -1, height: 8), PixelSize(width: 8, height: 0),
                     PixelSize(width: 8, height: -1)] {
            #expect(TemporalComparisonLayout(drawable: size) == nil)
        }
    }
}

@MainActor
struct TemporalComparisonModelTests {
    @Test func comparisonIsOptInAndExcludesInterpolation() {
        let model = TemporalFixtureModel()
        #expect(!model.comparison)
        #expect(!model.interpolation)
        #expect(model.mode == .metalFXTemporal)
        #expect(model.quality == .performance)

        model.interpolation = true
        #expect(model.interpolation)
        #expect(!model.comparison)
        model.comparison = true
        #expect(model.comparison)
        #expect(!model.interpolation)
        model.comparison = false
        #expect(!model.interpolation)
        model.comparison = true
        model.interpolation = true
        #expect(model.interpolation)
        #expect(!model.comparison)
    }
}

@MainActor
@Suite(.enabled(if: MTLCreateSystemDefaultDevice() != nil, "needs a Metal device"))
struct TemporalComparisonPresentationTests {
    let device: MTLDevice
    let queue: MTLCommandQueue
    let pipeline: MTLRenderPipelineState
    let nearest: MTLSamplerState
    let linear: MTLSamplerState

    init() throws {
        device = try #require(MTLCreateSystemDefaultDevice())
        queue = try #require(device.makeCommandQueue())
        let library = try device.makeLibrary(source: TemporalFixturePresenter.presentShader, options: nil)
        let descriptor = MTLRenderPipelineDescriptor()
        let vertex: MTLFunction = try #require(library.makeFunction(name: "fixture_present_vertex"))
        let fragment: MTLFunction = try #require(library.makeFunction(name: "fixture_present_fragment"))
        descriptor.vertexFunction = vertex
        descriptor.fragmentFunction = fragment
        descriptor.colorAttachments[0].pixelFormat = TemporalFixturePresenter.drawableFormat
        pipeline = try device.makeRenderPipelineState(descriptor: descriptor)
        let filtering = MTLSamplerDescriptor()
        filtering.sAddressMode = .clampToEdge
        filtering.tAddressMode = .clampToEdge
        filtering.minFilter = .nearest
        filtering.magFilter = .nearest
        nearest = try #require(device.makeSamplerState(descriptor: filtering))
        filtering.minFilter = .linear
        filtering.magFilter = .linear
        linear = try #require(device.makeSamplerState(descriptor: filtering))
    }

    private func source(width: Int, height: Int, pixels: [SIMD4<Float16>]) throws -> MTLTexture {
        try #require(pixels.count == width * height)
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .rgba16Float, width: width, height: height, mipmapped: false)
        descriptor.storageMode = .shared
        descriptor.usage = .shaderRead
        let texture = try #require(device.makeTexture(descriptor: descriptor))
        pixels.withUnsafeBytes { bytes in
            texture.replace(region: MTLRegionMake2D(0, 0, width, height), mipmapLevel: 0,
                            withBytes: bytes.baseAddress!, bytesPerRow: width * 8)
        }
        return texture
    }

    private func pass(width: Int, height: Int) throws -> MTLRenderPassDescriptor {
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm_srgb, width: width, height: height, mipmapped: false)
        descriptor.storageMode = .shared
        descriptor.usage = .renderTarget
        let pass = MTLRenderPassDescriptor()
        let attachment: MTLTexture = try #require(device.makeTexture(descriptor: descriptor))
        pass.colorAttachments[0].texture = attachment
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        // Nonblack sentinels ensure the encoder itself clears untouched pixels.
        pass.colorAttachments[0].clearColor = MTLClearColor(red: 1, green: 0, blue: 1, alpha: 0)
        return pass
    }

    private func encode(raw: MTLTexture, applied: MTLTexture, layout: TemporalComparisonLayout,
                        pass: MTLRenderPassDescriptor, command: MTLCommandBuffer) -> Bool {
        TemporalComparisonPresentation.encode(raw: raw, applied: applied, layout: layout, pipeline: pipeline,
                                              nearestSampler: nearest, linearSampler: linear,
                                              pass: pass, commandBuffer: command)
    }

    private func present(raw: MTLTexture, applied: MTLTexture, width: Int, height: Int) throws -> [UInt8] {
        let layout = try #require(TemporalComparisonLayout(drawable: PixelSize(width: width, height: height)))
        let pass = try pass(width: width, height: height)
        let command = try #require(queue.makeCommandBuffer())
        try #require(encode(raw: raw, applied: applied, layout: layout, pass: pass, command: command))
        command.commit()
        command.waitUntilCompleted()
        try #require(command.status == .completed, "\(String(describing: command.error))")
        let texture = try #require(pass.colorAttachments[0].texture)
        return try MetalTestSupport.readBytes(texture, queue: queue)
    }

    // The linear source colors are at channel endpoints, which are exactly
    // representable both in the renderer's half-float format and sRGB bytes.
    @Test func comparesDistinctTexturesWithCorrectOrientationAndClearMargins() throws {
        let raw = try source(width: 2, height: 2, pixels: [
            SIMD4(1, 0, 0, 1), SIMD4(0, 1, 0, 1),
            SIMD4(0, 0, 1, 1), SIMD4(1, 1, 1, 1),
        ])
        let applied = try source(width: 4, height: 2, pixels: [
            SIMD4(0, 1, 1, 1), SIMD4(0, 1, 1, 1), SIMD4(1, 0, 1, 1), SIMD4(1, 0, 1, 1),
            SIMD4(1, 1, 0, 1), SIMD4(1, 1, 0, 1), SIMD4(0, 0, 0, 1), SIMD4(0, 0, 0, 1),
        ])
        let bytes = try present(raw: raw, applied: applied, width: 9, height: 6)
        let black: [UInt8] = [0, 0, 0, 255]
        let rawBGRA: [[UInt8]] = [[0, 0, 255, 255], [0, 255, 0, 255],
                                 [255, 0, 0, 255], [255, 255, 255, 255]]
        let appliedBGRA: [[UInt8]] = [[255, 255, 0, 255], [255, 0, 255, 255],
                                     [0, 255, 255, 255], black]
        for y in 0..<6 {
            for x in 0..<9 {
                // A 2×2 image fits as 4×4 in the left 4×6 panel (rows 1...4).
                // A 4×2 image fits as 4×2 on the right (rows 2...3).
                // Column 4 and all rows outside either viewport stay cleared.
                let expected: [UInt8]
                if x < 4 && (1...4).contains(y) {
                    expected = rawBGRA[((y - 1) / 2) * 2 + x / 2]
                } else if x >= 5 && (2...3).contains(y) {
                    expected = appliedBGRA[(y - 2) * 2 + (x - 5) / 2]
                } else {
                    expected = black
                }
                let actual = MetalTestSupport.pixel(bytes, width: 9, x: x, y: y)
                #expect(actual == expected, "pixel (\(x), \(y))")
            }
        }
    }

    @Test func conventionalComparisonUsesNearestOnLeftAndBilinearOnRight() throws {
        let source = try source(width: 2, height: 1, pixels: [SIMD4(0, 0, 0, 1), SIMD4(1, 1, 1, 1)])
        // Conventional scaling can pass the same raw texture to both panels.
        // In a 4×2 panel the linear texel weights are 0, 1/4, 3/4, 1.
        // Their sRGB bytes (IEC 61966-2-1 transfer function, times 255,
        // rounded to nearest) are 0, 137, 225, 255.
        let bytes = try present(raw: source, applied: source, width: 8, height: 2)
        let expected: [UInt8] = [0, 0, 255, 255, 0, 137, 225, 255]
        for y in 0..<2 {
            for x in 0..<8 {
                let gray = expected[x]
                let pixel = MetalTestSupport.pixel(bytes, width: 8, x: x, y: y)
                #expect(MetalTestSupport.within(pixel, [gray, gray, gray, 255], tolerance: 1), "pixel (\(x), \(y))")
            }
        }
    }

    @Test func aOnePixelPanelStillPresentsBothTextures() throws {
        let raw = try source(width: 1, height: 1, pixels: [SIMD4(1, 0, 0, 1)])
        let applied = try source(width: 1, height: 1, pixels: [SIMD4(0, 1, 0, 1)])
        let bytes = try present(raw: raw, applied: applied, width: 3, height: 1)
        #expect(bytes == [0, 0, 255, 255, 0, 0, 0, 255, 0, 255, 0, 255])
    }

    @Test(.enabled(if: MTLCreateSystemDefaultDevice().map(MTLFXSpatialScalerDescriptor.supportsDevice) ?? false,
                   "needs a GPU that supports MetalFX spatial scaling"))
    func authoredFixtureComparisonWithSpatialScaling() throws {
        let render = PixelSize(width: 128, height: 128)
        let output = PixelSize(width: 256, height: 256)
        let layout = try #require(TemporalComparisonLayout(drawable: PixelSize(width: 513, height: 256)))
        let renderer = try TemporalFixtureRenderer(device: device)
        let targets = try renderer.makeTargets(size: render)
        let stage = try MetalFXSpatialStage(device: device)
        let command = try #require(queue.makeCommandBuffer())
        let frame = TemporalFixtureScene.frame(0)
        try renderer.encode(frame, previous: nil, jitter: .zero, into: targets, commandBuffer: command)
        let configuration = MetalFXSpatialConfiguration(
            input: render, output: output, inputFormat: .rgba16Float,
            outputFormat: .rgba16Float, colorProcessing: .linear)
        let scaled = try stage.encode(input: targets.color, configuration: configuration, commandBuffer: command)
        #expect(scaled.width == 256 && scaled.height == 256)
        #expect(stage.scalerCreations == 1)
        let pass = try pass(width: 513, height: 256)
        try #require(encode(raw: targets.color, applied: scaled, layout: layout, pass: pass, command: command))
        command.commit()
        command.waitUntilCompleted()
        try #require(command.status == .completed, "\(String(describing: command.error))")
        let texture = try #require(pass.colorAttachments[0].texture)
        let bytes = try MetalTestSupport.readBytes(texture, queue: queue)
        try verifyAuthoredReadback(bytes, exportVariable: "XENORA_COMPARISON_READBACK_PATH")
    }

    @Test(.enabled(if: comparisonTemporalScaleSupported,
                   "needs a GPU whose MetalFX temporal scaler accepts a scale of 2"))
    func authoredFixtureComparisonWithTemporalScaling() throws {
        let render = PixelSize(width: 128, height: 128)
        let output = PixelSize(width: 256, height: 256)
        let layout = try #require(TemporalComparisonLayout(drawable: PixelSize(width: 513, height: 256)))
        let renderer = try TemporalFixtureRenderer(device: device)
        let targets = try renderer.makeTargets(size: render)
        let stage = try MetalFXTemporalStage(device: device, synchronousInitialization: true)
        let pass = try pass(width: 513, height: 256)
        var previous: TemporalFixtureFrame?
        // Carry real history through successive authored frames before presenting
        // the last frame and its scaled result together in the same command buffer.
        for index in 0..<16 {
            let command = try #require(queue.makeCommandBuffer())
            let frame = TemporalFixtureScene.frame(index)
            let jitter = TemporalJitterSequence.offset(index)
            try renderer.encode(frame, previous: previous, jitter: jitter, into: targets, commandBuffer: command)
            let metadata = TemporalFrameMetadata(
                renderSize: render, outputSize: output, jitter: jitter, motionVectorScale: SIMD2(1, 1),
                renderTargetGeneration: targets.generation)
            let result = try stage.encode(color: targets.color, depth: targets.depth, motion: targets.motion,
                                          metadata: metadata, commandBuffer: command)
            try #require(result.resets == (index == 0 ? [.firstFrame] : []))
            try #require(result.output.width == 256 && result.output.height == 256)
            if index == 15 {
                try #require(encode(raw: targets.color, applied: result.output, layout: layout, pass: pass, command: command))
            }
            command.commit()
            command.waitUntilCompleted()
            try #require(command.status == .completed, "\(String(describing: command.error))")
            previous = frame
        }
        try #require(stage.scalerCreations == 1)
        let texture = try #require(pass.colorAttachments[0].texture)
        let bytes = try MetalTestSupport.readBytes(texture, queue: queue)
        try verifyAuthoredReadback(bytes, exportVariable: "XENORA_TEMPORAL_COMPARISON_READBACK_PATH")
    }

    private func verifyAuthoredReadback(_ bytes: [UInt8], exportVariable: String) throws {
        try #require(bytes.count == 513 * 256 * 4)
        let black: [UInt8] = [0, 0, 0, 255]
        var left = Set<[UInt8]>()
        var right = Set<[UInt8]>()
        var differing = 0
        var incorrectRawPixels = 0
        for y in 0..<256 {
            try #require(MetalTestSupport.pixel(bytes, width: 513, x: 256, y: y) == black)
            for x in 0..<256 {
                let raw = MetalTestSupport.pixel(bytes, width: 513, x: x, y: y)
                let applied = MetalTestSupport.pixel(bytes, width: 513, x: x + 257, y: y)
                left.insert(raw)
                right.insert(applied)
                if raw != applied { differing += 1 }
                // A 2× nearest enlargement repeats each render pixel in a 2×2 block.
                let block = MetalTestSupport.pixel(bytes, width: 513, x: x - x % 2, y: y - y % 2)
                if raw != block { incorrectRawPixels += 1 }
            }
        }
        try #require(left.count > 1 && right.count > 1)
        try #require(differing > 0)
        try #require(incorrectRawPixels == 0)
        try #require(stride(from: 3, to: bytes.count, by: 4).allSatisfy { bytes[$0] == 255 })

        // Optional artifact from the same offscreen readback, not a window screenshot.
        if let path = ProcessInfo.processInfo.environment[exportVariable] {
            let provider = try #require(CGDataProvider(data: Data(bytes) as CFData))
            let space = try #require(CGColorSpace(name: CGColorSpace.sRGB))
            let image = try #require(CGImage(
                width: 513, height: 256, bitsPerComponent: 8, bitsPerPixel: 32,
                bytesPerRow: 513 * 4, space: space,
                bitmapInfo: [.byteOrder32Little, CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedFirst.rawValue)],
                provider: provider, decode: nil, shouldInterpolate: false, intent: .defaultIntent))
            let destination = try #require(CGImageDestinationCreateWithURL(
                URL(fileURLWithPath: path) as CFURL, UTType.png.identifier as CFString, 1, nil))
            CGImageDestinationAddImage(destination, image, nil)
            try #require(CGImageDestinationFinalize(destination))
        }
    }

    @Test func refusesArrayTexturesBeforeEncoding() throws {
        let source = try source(width: 1, height: 1, pixels: [SIMD4(1, 0, 0, 1)])
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .rgba16Float, width: 1, height: 1, mipmapped: false)
        descriptor.textureType = .type2DArray
        descriptor.arrayLength = 2
        descriptor.usage = .shaderRead
        let array = try #require(device.makeTexture(descriptor: descriptor))
        let layout = try #require(TemporalComparisonLayout(drawable: PixelSize(width: 4, height: 2)))
        let pass = try pass(width: 4, height: 2)
        let command = try #require(queue.makeCommandBuffer())
        #expect(!encode(raw: array, applied: source, layout: layout, pass: pass, command: command))
        #expect(!encode(raw: source, applied: array, layout: layout, pass: pass, command: command))
    }

    @Test func refusesNonFixtureColorAndDestinationFormats() throws {
        let raw = try source(width: 1, height: 1, pixels: [SIMD4(1, 0, 0, 1)])
        let layout = try #require(TemporalComparisonLayout(drawable: PixelSize(width: 2, height: 1)))
        let badColorDescriptor = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .rgba8Uint,
                                                                        width: 1, height: 1, mipmapped: false)
        badColorDescriptor.usage = .shaderRead
        let badColor = try #require(device.makeTexture(descriptor: badColorDescriptor))
        let destination = try pass(width: 2, height: 1)
        #expect(!encode(raw: badColor, applied: raw, layout: layout, pass: destination,
                        command: try #require(queue.makeCommandBuffer())))
        let badDestinationDescriptor = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .rgba8Unorm,
                                                                              width: 2, height: 1, mipmapped: false)
        badDestinationDescriptor.usage = .renderTarget
        let badDestination: MTLTexture = try #require(device.makeTexture(descriptor: badDestinationDescriptor))
        destination.colorAttachments[0].texture = badDestination
        #expect(!encode(raw: raw, applied: raw, layout: layout, pass: destination,
                        command: try #require(queue.makeCommandBuffer())))
    }

    @Test func refusesMismatchedOrMissingDrawableAttachment() throws {
        let source = try source(width: 1, height: 1, pixels: [SIMD4(1, 0, 0, 1)])
        let layout = try #require(TemporalComparisonLayout(drawable: PixelSize(width: 8, height: 4)))
        let wrongSize = try pass(width: 9, height: 4)
        let command = try #require(queue.makeCommandBuffer())
        #expect(!encode(raw: source, applied: source, layout: layout, pass: wrongSize, command: command))
        #expect(!encode(raw: source, applied: source, layout: layout, pass: MTLRenderPassDescriptor(), command: command))
    }
}
