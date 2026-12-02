// SPDX-License-Identifier: GPL-3.0-or-later
//
// Temporal contract version 1, history resets, the authored temporal fixture
// and the MetalFX temporal stage.
//
// Expected values come from the scene descriptions and from Apple's header,
// not from the renderer: a quad moved by a known number of pixels must carry
// that motion with the sign Apple documents, and its depth is the depth it
// was given. Reconstruction is judged against a supersampled reference image
// of the same scene, not against MetalFX output.
//
// The GPU suites need a GPU that MetalFX temporal scaling supports and are
// disabled, not passed, elsewhere. Run them with MTL_DEBUG_LAYER=1
// MTL_SHADER_VALIDATION=1 for API and shader validation.

import Foundation
import Metal
import MetalFX
import Testing
@testable import Xenora

// MARK: - Contract

struct TemporalFrameContractTests {
    let render = PixelSize(width: 128, height: 72)
    let output = PixelSize(width: 256, height: 144)

    var metadata: TemporalFrameMetadata { TemporalFrameMetadata(renderSize: render, outputSize: output) }
    var color: TemporalTextureShape { TemporalTextureShape(size: render, format: .rgba16Float) }
    var depth: TemporalTextureShape { TemporalTextureShape(size: render, format: .depth32Float) }
    var motion: TemporalTextureShape { TemporalTextureShape(size: render, format: .rg16Float) }

    private func validate(
        _ metadata: TemporalFrameMetadata? = nil,
        color: TemporalTextureShape? = nil,
        depth: TemporalTextureShape?? = nil,
        motion: TemporalTextureShape?? = nil,
        scaleRange: ClosedRange<Float>? = 1...3
    ) throws(TemporalInputError) {
        let depthShape: TemporalTextureShape? = if let depth { depth } else { self.depth }
        let motionShape: TemporalTextureShape? = if let motion { motion } else { self.motion }
        try TemporalFrameContract.validate(
            metadata ?? self.metadata,
            color: color ?? self.color,
            depth: depthShape,
            motion: motionShape,
            scaleRange: scaleRange)
    }

    @Test func aCompleteFrameIsAccepted() throws {
        try validate()
        var jittered = metadata
        jittered.jitter = SIMD2(-0.5, 0.5)
        jittered.motionVectorScale = SIMD2(-1, 2)
        try validate(jittered, scaleRange: nil)
    }

    @Test func missingDepthOrMotionIsRefused() {
        #expect(throws: TemporalInputError.missingDepth) { try validate(depth: .some(nil)) }
        #expect(throws: TemporalInputError.missingMotionVectors) { try validate(motion: .some(nil)) }
    }

    @Test func everyTextureMustMatchTheRenderSize() {
        let wrong = PixelSize(width: 127, height: 72)
        #expect(throws: TemporalInputError.sizeMismatch(texture: "color", actual: wrong, expected: render)) {
            try validate(color: TemporalTextureShape(size: wrong, format: .rgba16Float))
        }
        #expect(throws: TemporalInputError.sizeMismatch(texture: "depth", actual: wrong, expected: render)) {
            try validate(depth: TemporalTextureShape(size: wrong, format: .depth32Float))
        }
        #expect(throws: TemporalInputError.sizeMismatch(texture: "motion-vector", actual: wrong, expected: render)) {
            try validate(motion: TemporalTextureShape(size: wrong, format: .rg16Float))
        }
        #expect(throws: TemporalInputError.notTwoDimensional("depth")) {
            try validate(depth: TemporalTextureShape(size: render, format: .depth32Float, is2D: false))
        }
    }

    @Test func formatsOutsideTheContractAreRefused() {
        #expect(throws: TemporalInputError.unsupportedFormat(texture: "color", rawValue: MTLPixelFormat.rgba32Float.rawValue)) {
            try validate(color: TemporalTextureShape(size: render, format: .rgba32Float))
        }
        #expect(throws: TemporalInputError.unsupportedFormat(texture: "depth", rawValue: MTLPixelFormat.depth16Unorm.rawValue)) {
            try validate(depth: TemporalTextureShape(size: render, format: .depth16Unorm))
        }
        #expect(throws: TemporalInputError.unsupportedFormat(texture: "motion-vector", rawValue: MTLPixelFormat.rgba16Float.rawValue)) {
            try validate(motion: TemporalTextureShape(size: render, format: .rgba16Float))
        }
    }

    @Test func jitterAndMotionScaleMustBeFiniteAndInRange() {
        for jitter in [SIMD2<Float>(0.51, 0), SIMD2(0, -0.6), SIMD2(.nan, 0), SIMD2(0, .infinity)] {
            var bad = metadata
            bad.jitter = jitter
            #expect(throws: TemporalInputError.self) { try validate(bad) }
        }
        var bad = metadata
        bad.motionVectorScale = SIMD2(.infinity, 1)
        #expect(throws: TemporalInputError.self) { try validate(bad) }
    }

    @Test func sizesAndScaleRatiosAreChecked() {
        var shrink = metadata
        shrink.outputSize = PixelSize(width: 64, height: 36)
        #expect(throws: TemporalInputError.invalidDimensions(render: render, output: shrink.outputSize)) {
            try validate(shrink)
        }
        var tooFar = metadata
        tooFar.outputSize = PixelSize(width: 512, height: 288)
        #expect(throws: TemporalInputError.scaleOutOfRange(ratio: 4, range: 1...3)) { try validate(tooFar) }
        // Accepted when the device reports no range.
        #expect(throws: Never.self) { try validate(tooFar, scaleRange: nil) }

        var stretched = metadata
        stretched.outputSize = PixelSize(width: 256, height: 200)
        #expect(throws: TemporalInputError.unequalAxisScale(render: render, output: stretched.outputSize)) {
            try validate(stretched)
        }
        // Rounding the render size by a pixel is not a different aspect ratio.
        let rounded = TemporalFrameMetadata(renderSize: PixelSize(width: 128, height: 73), outputSize: output)
        let roundedShapes = PixelSize(width: 128, height: 73)
        #expect(throws: Never.self) {
            try TemporalFrameContract.validate(
                rounded,
                color: TemporalTextureShape(size: roundedShapes, format: .rgba16Float),
                depth: TemporalTextureShape(size: roundedShapes, format: .depth32Float),
                motion: TemporalTextureShape(size: roundedShapes, format: .rg16Float),
                scaleRange: 1...3)
        }
    }

    @Test func anotherContractVersionIsRefused() {
        var future = metadata
        future.contractVersion = 2
        #expect(throws: TemporalInputError.unsupportedContractVersion(2)) { try validate(future) }
    }
}

// MARK: - History

struct TemporalHistoryTrackerTests {
    let base = TemporalFrameMetadata(
        renderSize: PixelSize(width: 128, height: 128), outputSize: PixelSize(width: 256, height: 256))

    @Test func theFirstFrameResetsAndAnUnchangedFrameDoesNot() {
        var tracker = TemporalHistoryTracker()
        #expect(tracker.resets(for: base) == [.firstFrame])
        #expect(tracker.resets(for: base).isEmpty)
    }

    @Test func eachChangeIsReportedOnce() {
        func reasons(_ change: (inout TemporalFrameMetadata) -> Void) -> [TemporalHistoryReset] {
            var tracker = TemporalHistoryTracker()
            _ = tracker.resets(for: base)
            var next = base
            change(&next)
            let first = tracker.resets(for: next)
            #expect(tracker.resets(for: next).isEmpty, "a change must not reset twice")
            return first
        }
        #expect(reasons { $0.sessionID = 9 } == [.sessionStarted])
        #expect(reasons { $0.renderSize = PixelSize(width: 96, height: 96) } == [.renderSizeChanged])
        #expect(reasons { $0.outputSize = PixelSize(width: 192, height: 192) } == [.outputSizeChanged])
        #expect(reasons { $0.renderTargetGeneration = 4 } == [.renderTargetsRecreated])
        #expect(reasons {
            $0.renderSize = PixelSize(width: 64, height: 64)
            $0.outputSize = PixelSize(width: 128, height: 128)
        } == [.renderSizeChanged, .outputSizeChanged])
    }

    @Test func aCameraCutResetsOnlyItsOwnFrame() {
        var tracker = TemporalHistoryTracker()
        _ = tracker.resets(for: base)
        var cut = base
        cut.cameraCut = true
        #expect(tracker.resets(for: cut) == [.cameraCut])
        #expect(tracker.resets(for: base).isEmpty)
    }

    @Test func aModeChangeAppliesToTheNextFrame() {
        var tracker = TemporalHistoryTracker()
        _ = tracker.resets(for: base)
        tracker.invalidate(.scalingModeChanged)
        tracker.invalidate(.scalingModeChanged)
        #expect(tracker.resets(for: base) == [.scalingModeChanged])
        #expect(tracker.resets(for: base).isEmpty)
    }

    @Test func clearingStartsOver() {
        var tracker = TemporalHistoryTracker()
        _ = tracker.resets(for: base)
        tracker.clear()
        #expect(tracker.resets(for: base) == [.firstFrame])
    }
}

struct TemporalJitterSequenceTests {
    @Test func offsetsFollowTheHaltonSequence() {
        // Halton base 2 from index 1: 1/2, 1/4, 3/4; base 3: 1/3, 2/3, 1/9.
        #expect(TemporalJitterSequence.offset(0) == SIMD2(0, Float(1) / 3 - 0.5))
        #expect(TemporalJitterSequence.offset(1) == SIMD2(-0.25, Float(2) / 3 - 0.5))
        #expect(TemporalJitterSequence.offset(2) == SIMD2(0.25, Float(1) / 9 - 0.5))
    }

    @Test func theSequenceRepeatsAndStaysWithinHalfAPixel() {
        let period = TemporalJitterSequence.period
        #expect(TemporalJitterSequence.offset(period) == TemporalJitterSequence.offset(0))
        #expect(TemporalJitterSequence.offset(-1) == TemporalJitterSequence.offset(period - 1))
        for index in 0..<period {
            let offset = TemporalJitterSequence.offset(index)
            #expect(abs(offset.x) < 0.5 && abs(offset.y) < 0.5)
        }
        #expect(Set((0..<period).map { "\(TemporalJitterSequence.offset($0))" }).count == period)
    }
}

struct TemporalScalingPlanTests {
    let render = PixelSize(width: 640, height: 360)
    let output = PixelSize(width: 1280, height: 720)

    func capabilities(temporal: FeatureAvailability = .available, range: ClosedRange<Float>? = 1...3) -> GraphicsCapabilities {
        GraphicsCapabilities(
            deviceName: "Test GPU", registryID: 1, operatingSystem: "27.2.1", appleGPUFamilies: [7],
            metal3: .available, metal4: .available, hasUnifiedMemory: true,
            recommendedMaxWorkingSetSize: 1 << 30, maxBufferLength: 1 << 30,
            spatialScaling: .available, temporalScaling: temporal, temporalInputScaleRange: range,
            frameInterpolation: .available, temporalDenoisedScaling: .available)
    }

    @Test func realTemporalInputsSelectTheTemporalPath() {
        let plan = PresentationScalingPlan.resolve(
            requested: .metalFXTemporal, input: render, output: output, capabilities: capabilities(),
            temporalInputs: true, workload: .reducedRenderResolution)
        #expect(plan.path == .metalFXTemporal)
        #expect(plan.note == nil)
        #expect(plan.workload == .reducedRenderResolution)
        #expect(plan.summary == "MetalFX temporal 640×360 → 1280×720")
    }

    @Test func temporalFallsBackToSpatialWithTheReason() {
        let unsupported = PresentationScalingPlan.resolve(
            requested: .metalFXTemporal, input: render, output: output,
            capabilities: capabilities(temporal: .unavailable("No temporal.")), temporalInputs: true)
        #expect(unsupported.path == .metalFXSpatial)
        #expect(unsupported.note == "No temporal. Using spatial scaling instead.")

        let outOfRange = PresentationScalingPlan.resolve(
            requested: .metalFXTemporal, input: render, output: output,
            capabilities: capabilities(range: 1...1.5), temporalInputs: true)
        #expect(outOfRange.path == .metalFXSpatial)
        #expect(outOfRange.note?.contains("2.00 times the render size") == true)

        let resizing = PresentationScalingPlan.resolve(
            requested: .metalFXTemporal, input: render, output: output, capabilities: capabilities(),
            temporalInputs: true, liveResize: true)
        #expect(resizing.path == .conventional)
    }

    @Test func colorOnlyRenderersNeverGetTemporal() {
        let plan = PresentationScalingPlan.resolve(
            requested: .metalFXTemporal, input: render, output: output, capabilities: capabilities())
        #expect(plan.path == .metalFXSpatial)
        #expect(plan.note?.contains("supplies color only") == true)
    }
}

// MARK: - GPU support

private let temporalDevice = MTLCreateSystemDefaultDevice()
private let temporalSupported = temporalDevice.map(MTLFXTemporalScalerDescriptor.supportsDevice) ?? false
/// The GPU tests upscale by 2, which the device must accept.
private let twoTimesSupported: Bool = {
    guard let device = temporalDevice, temporalSupported else { return false }
    let low = MTLFXTemporalScalerDescriptor.supportedInputContentMinScale(device: device)
    let high = MTLFXTemporalScalerDescriptor.supportedInputContentMaxScale(device: device)
    return low <= 2 && 2 <= high
}()

@MainActor
enum TemporalTestSupport {
    /// Reads a float, half-float or depth texture, private or not, as floats,
    /// `channels` per pixel.
    static func readFloats(_ texture: MTLTexture, queue: MTLCommandQueue) throws -> [Float] {
        let (bytesPerPixel, channels, half): (Int, Int, Bool) = switch texture.pixelFormat {
        case .rgba16Float: (8, 4, true)
        case .rg16Float: (4, 2, true)
        case .depth32Float: (4, 1, false)
        default: (0, 0, false)
        }
        try #require(bytesPerPixel > 0, "unexpected format \(texture.pixelFormat.rawValue)")
        let bytesPerRow = texture.width * bytesPerPixel
        let buffer = try #require(queue.device.makeBuffer(length: bytesPerRow * texture.height, options: .storageModeShared))
        let command = try #require(queue.makeCommandBuffer())
        let blit = try #require(command.makeBlitCommandEncoder())
        blit.copy(from: texture, sourceSlice: 0, sourceLevel: 0, sourceOrigin: MTLOrigin(x: 0, y: 0, z: 0),
                  sourceSize: MTLSize(width: texture.width, height: texture.height, depth: 1),
                  to: buffer, destinationOffset: 0, destinationBytesPerRow: bytesPerRow,
                  destinationBytesPerImage: bytesPerRow * texture.height)
        blit.endEncoding()
        command.commit()
        command.waitUntilCompleted()
        try #require(command.status == .completed)
        let count = texture.width * texture.height * channels
        if half {
            let pointer = buffer.contents().bindMemory(to: Float16.self, capacity: count)
            return UnsafeBufferPointer(start: pointer, count: count).map(Float.init)
        }
        let pointer = buffer.contents().bindMemory(to: Float.self, capacity: count)
        return Array(UnsafeBufferPointer(start: pointer, count: count))
    }

    /// Mean absolute difference over the RGB channels of two RGBA images.
    static func meanAbsoluteError(_ a: [Float], _ b: [Float]) -> Double {
        precondition(a.count == b.count && a.count % 4 == 0)
        var sum = 0.0
        for pixel in stride(from: 0, to: a.count, by: 4) {
            for channel in 0..<3 { sum += Double(abs(a[pixel + channel] - b[pixel + channel])) }
        }
        return sum / Double(a.count / 4 * 3)
    }

    /// Bilinear enlargement with pixel centers at +0.5, edges clamped.
    static func bilinear(_ source: [Float], from: PixelSize, to: PixelSize) -> [Float] {
        var result = [Float](repeating: 0, count: to.width * to.height * 4)
        func at(_ x: Int, _ y: Int, _ c: Int) -> Float {
            source[(min(max(y, 0), from.height - 1) * from.width + min(max(x, 0), from.width - 1)) * 4 + c]
        }
        for y in 0..<to.height {
            let v = (Float(y) + 0.5) * Float(from.height) / Float(to.height) - 0.5
            let y0 = Int(v.rounded(.down)), fy = v - Float(y0)
            for x in 0..<to.width {
                let u = (Float(x) + 0.5) * Float(from.width) / Float(to.width) - 0.5
                let x0 = Int(u.rounded(.down)), fx = u - Float(x0)
                for c in 0..<4 {
                    let top = at(x0, y0, c) * (1 - fx) + at(x0 + 1, y0, c) * fx
                    let bottom = at(x0, y0 + 1, c) * (1 - fx) + at(x0 + 1, y0 + 1, c) * fx
                    result[(y * to.width + x) * 4 + c] = top * (1 - fy) + bottom * fy
                }
            }
        }
        return result
    }
}

/// Drives the fixture and the temporal stage the way the window does.
@MainActor
struct TemporalHarness {
    let device: MTLDevice
    let queue: MTLCommandQueue
    let renderer: TemporalFixtureRenderer

    init() throws {
        device = try #require(temporalDevice)
        queue = try #require(device.makeCommandQueue())
        renderer = try TemporalFixtureRenderer(device: device)
    }

    /// Renders one frame and returns its targets after the GPU finishes.
    func render(_ frame: TemporalFixtureFrame, previous: TemporalFixtureFrame?, jitter: SIMD2<Float> = .zero,
                size: PixelSize) throws -> TemporalFixtureTargets {
        let targets = try renderer.makeTargets(size: size)
        let command = try #require(queue.makeCommandBuffer())
        try renderer.encode(frame, previous: previous, jitter: jitter, into: targets, commandBuffer: command)
        command.commit()
        command.waitUntilCompleted()
        try #require(command.status == .completed)
        return targets
    }

    /// The frame at `size`, averaged over an 8 × 8 grid of sample positions
    /// in each pixel: the antialiased image an ideal upscaler would approach.
    func reference(_ frame: TemporalFixtureFrame, size: PixelSize) throws -> [Float] {
        var sum = [Float](repeating: 0, count: size.width * size.height * 4)
        let grid = 8
        for j in 0..<grid {
            for i in 0..<grid {
                let jitter = SIMD2((Float(i) + 0.5) / Float(grid) - 0.5, (Float(j) + 0.5) / Float(grid) - 0.5)
                let targets = try render(frame, previous: nil, jitter: jitter, size: size)
                let pixels = try TemporalTestSupport.readFloats(targets.color, queue: queue)
                for index in sum.indices { sum[index] += pixels[index] }
            }
        }
        return sum.map { $0 / Float(grid * grid) }
    }

    /// One unjittered frame at `render` size, enlarged bilinearly to `output`.
    func bilinear(_ frame: TemporalFixtureFrame, render: PixelSize, output: PixelSize) throws -> [Float] {
        let targets = try self.render(frame, previous: nil, size: render)
        return TemporalTestSupport.bilinear(
            try TemporalTestSupport.readFloats(targets.color, queue: queue), from: render, to: output)
    }

    struct Options {
        /// Multiplies the jitter Xenora reports to MetalFX; -1 is the wrong sign.
        var reportedJitterSign: Float = 1
        var motionVectorScale = SIMD2<Float>(1, 1)
        /// Renders every frame as its own previous frame, so motion vectors are zero.
        var zeroMotion = false
        /// Frame indices that are camera cuts.
        var cuts: Set<Int> = []
        /// Frame indices whose metadata does not report their cut.
        var unreportedCuts: Set<Int> = []
    }

    /// Runs `frames` through the fixture and one temporal stage and returns
    /// the last frame's output, with the resets each frame reported.
    func temporal(_ frames: [TemporalFixtureFrame], render: PixelSize, output: PixelSize,
                  options: Options = Options()) throws -> (pixels: [Float], resets: [[TemporalHistoryReset]], stage: MetalFXTemporalStage) {
        let stage = try MetalFXTemporalStage(device: device, synchronousInitialization: true)
        let targets = try renderer.makeTargets(size: render)
        var resets: [[TemporalHistoryReset]] = []
        var last: MTLTexture?
        var commands: [MTLCommandBuffer] = []
        for (index, frame) in frames.enumerated() {
            let jitter = TemporalJitterSequence.offset(index)
            let cut = options.cuts.contains(index) || options.unreportedCuts.contains(index)
            let previous: TemporalFixtureFrame? = options.zeroMotion ? frame : (cut || index == 0 ? nil : frames[index - 1])
            let command = try #require(queue.makeCommandBuffer())
            try renderer.encode(frame, previous: previous, jitter: jitter, into: targets, commandBuffer: command)
            let metadata = TemporalFrameMetadata(
                renderSize: render, outputSize: output, jitter: jitter * options.reportedJitterSign,
                motionVectorScale: options.motionVectorScale, cameraCut: options.cuts.contains(index),
                renderTargetGeneration: targets.generation)
            let result = try stage.encode(color: targets.color, depth: targets.depth, motion: targets.motion,
                                          metadata: metadata, commandBuffer: command)
            resets.append(result.resets)
            last = result.output
            command.commit()
            commands.append(command)
        }
        commands.last?.waitUntilCompleted()
        for command in commands { try #require(command.status == .completed, "\(command.error.map(String.init(describing:)) ?? "")") }
        return (try TemporalTestSupport.readFloats(try #require(last), queue: queue), resets, stage)
    }
}

// MARK: - Fixture

@MainActor
@Suite(.enabled(if: temporalDevice != nil, "needs a Metal device"))
struct TemporalFixtureRendererTests {
    let size = PixelSize(width: 128, height: 128)

    func quad(at center: SIMD2<Float>, depth: Float) -> FixtureQuad {
        FixtureQuad(center: center, halfSize: SIMD2(0.2, 0.2), depth: depth, stripes: 4,
                    colorA: SIMD3(1, 0, 0), colorB: SIMD3(0, 0, 1))
    }

    /// Reads the two channels of a motion texel and the depth at render pixel (x, y).
    func sample(_ targets: TemporalFixtureTargets, queue: MTLCommandQueue, x: Int, y: Int) throws -> (SIMD2<Float>, Float) {
        let motion = try TemporalTestSupport.readFloats(targets.motion, queue: queue)
        let depth = try TemporalTestSupport.readFloats(targets.depth, queue: queue)
        let index = y * size.width + x
        return (SIMD2(motion[index * 2], motion[index * 2 + 1]), depth[index])
    }

    @Test func motionVectorsPointToThePreviousPositionInRenderPixels() throws {
        let harness = try TemporalHarness()
        // The quad moves 4 pixels right and 2 down; Apple's convention gives (-4, -2).
        let before = TemporalFixtureFrame(quads: [quad(at: SIMD2(0.5, 0.5), depth: 0.25)])
        let after = TemporalFixtureFrame(quads: [quad(at: SIMD2(0.5 + 4.0 / 128, 0.5 + 2.0 / 128), depth: 0.25)])
        let targets = try harness.render(after, previous: before, size: size)

        let (inside, insideDepth) = try sample(targets, queue: harness.queue, x: 68, y: 66)
        #expect(abs(inside.x + 4) < 0.01 && abs(inside.y + 2) < 0.01, "quad motion \(inside)")
        #expect(abs(insideDepth - 0.25) < 1e-6)

        let (background, backgroundDepth) = try sample(targets, queue: harness.queue, x: 4, y: 4)
        #expect(background == .zero, "static background motion \(background)")
        #expect(backgroundDepth == 1)
    }

    @Test func aPanningCameraMovesTheBackgroundTheOtherWay() throws {
        let harness = try TemporalHarness()
        // The camera moves 3 pixels right, so the world appears to move 3
        // pixels left, and each background pixel was 3 pixels to the right.
        let before = TemporalFixtureFrame(camera: .zero)
        let after = TemporalFixtureFrame(camera: SIMD2(3.0 / 128, 0))
        let targets = try harness.render(after, previous: before, size: size)
        let (motion, depth) = try sample(targets, queue: harness.queue, x: 40, y: 90)
        #expect(abs(motion.x - 3) < 0.01 && abs(motion.y) < 0.01, "background motion \(motion)")
        #expect(depth == 1)
    }

    @Test func theNearerQuadWinsWhereQuadsOverlap() throws {
        let harness = try TemporalHarness()
        let frame = TemporalFixtureFrame(quads: [quad(at: SIMD2(0.5, 0.5), depth: 0.6), quad(at: SIMD2(0.55, 0.5), depth: 0.3)])
        let targets = try harness.render(frame, previous: frame, size: size)
        let (_, depth) = try sample(targets, queue: harness.queue, x: 66, y: 64)
        #expect(abs(depth - 0.3) < 1e-6)
    }

    @Test func aChangedQuadCountIsRefused() throws {
        let one = TemporalFixtureFrame(quads: [quad(at: SIMD2(0.5, 0.5), depth: 0.5)])
        #expect(throws: TemporalFixtureError.quadCountChanged(previous: 0, current: 1)) {
            _ = try TemporalFixtureRenderer.vertices(one, previous: TemporalFixtureFrame())
        }
    }
}

// MARK: - MetalFX temporal stage

@MainActor
@Suite(.enabled(if: twoTimesSupported, "needs a GPU whose MetalFX temporal scaler accepts a scale of 2"))
struct MetalFXTemporalStageTests {
    let render = PixelSize(width: 128, height: 128)
    let output = PixelSize(width: 256, height: 256)

    /// The scene with every moving part frozen at frame 0.
    var still: TemporalFixtureFrame { TemporalFixtureScene.frame(0) }

    /// The still scene under a camera panning 0.7 render pixels per frame.
    func panning(_ count: Int) -> [TemporalFixtureFrame] {
        (0..<count).map { index in
            var frame = still
            frame.camera = SIMD2(Float(index) * 0.7 / Float(render.width), 0)
            return frame
        }
    }

    @Test func historyResetsOnTheFirstFrameOnly() throws {
        let harness = try TemporalHarness()
        let run = try harness.temporal(Array(repeating: still, count: 3), render: render, output: output)
        #expect(run.resets == [[.firstFrame], [], []])
        #expect(run.stage.scalerCreations == 1)
        #expect(run.pixels.count == output.width * output.height * 4)
        #expect(run.pixels.allSatisfy { $0.isFinite })
    }

    @Test func aStillSceneConvergesCloserToTheReferenceThanBilinear() throws {
        let harness = try TemporalHarness()
        let reference = try harness.reference(still, size: output)
        let bilinear = TemporalTestSupport.meanAbsoluteError(try harness.bilinear(still, render: render, output: output), reference)
        let temporal = TemporalTestSupport.meanAbsoluteError(
            try harness.temporal(Array(repeating: still, count: 32), render: render, output: output).pixels, reference)
        print("temporal-fixture still: bilinear MAE \(bilinear), temporal MAE \(temporal)")
        #expect(temporal < bilinear * 0.8)
    }

    @Test func theContractsJitterSignBeatsTheOppositeSign() throws {
        let harness = try TemporalHarness()
        let reference = try harness.reference(still, size: output)
        let frames = Array(repeating: still, count: 32)
        let correct = TemporalTestSupport.meanAbsoluteError(
            try harness.temporal(frames, render: render, output: output).pixels, reference)
        var flipped = TemporalHarness.Options()
        flipped.reportedJitterSign = -1
        let opposite = TemporalTestSupport.meanAbsoluteError(
            try harness.temporal(frames, render: render, output: output, options: flipped).pixels, reference)
        print("temporal-fixture jitter: contract sign MAE \(correct), opposite sign MAE \(opposite)")
        #expect(correct < opposite)
    }

    @Test func motionVectorsBeatZeroAndReversedVectorsWhileTheCameraPans() throws {
        let harness = try TemporalHarness()
        let frames = panning(32)
        let reference = try harness.reference(frames[frames.count - 1], size: output)
        let genuine = TemporalTestSupport.meanAbsoluteError(
            try harness.temporal(frames, render: render, output: output).pixels, reference)
        var zero = TemporalHarness.Options()
        zero.zeroMotion = true
        let withoutMotion = TemporalTestSupport.meanAbsoluteError(
            try harness.temporal(frames, render: render, output: output, options: zero).pixels, reference)
        var reversed = TemporalHarness.Options()
        reversed.motionVectorScale = SIMD2(-1, -1)
        let withReversed = TemporalTestSupport.meanAbsoluteError(
            try harness.temporal(frames, render: render, output: output, options: reversed).pixels, reference)
        print("temporal-fixture pan: genuine MAE \(genuine), zero-motion MAE \(withoutMotion), reversed MAE \(withReversed)")
        #expect(genuine < withoutMotion)
        #expect(genuine < withReversed)
    }

    @Test func aReportedCameraCutDropsTheOldScene() throws {
        let harness = try TemporalHarness()
        let second = TemporalFixtureScene.frame(0, variant: .second)
        let frames = Array(repeating: still, count: 24) + [second]
        let reference = try harness.reference(second, size: output)
        var reported = TemporalHarness.Options()
        reported.cuts = [24]
        let withReset = try harness.temporal(frames, render: render, output: output, options: reported)
        #expect(withReset.resets[24] == [.cameraCut])
        var unreported = TemporalHarness.Options()
        unreported.unreportedCuts = [24]
        let withoutReset = try harness.temporal(frames, render: render, output: output, options: unreported)
        #expect(withoutReset.resets[24].isEmpty)
        let resetError = TemporalTestSupport.meanAbsoluteError(withReset.pixels, reference)
        let staleError = TemporalTestSupport.meanAbsoluteError(withoutReset.pixels, reference)
        print("temporal-fixture cut: reset MAE \(resetError), unreported cut MAE \(staleError)")
        #expect(resetError < staleError)
    }

    @Test func resizingRecreatesTheScalerAndResetsHistory() throws {
        let harness = try TemporalHarness()
        let stage = try MetalFXTemporalStage(device: harness.device, synchronousInitialization: true)
        var resets: [[TemporalHistoryReset]] = []
        for (renderSize, outputSize) in [(render, output), (render, output),
                                         (PixelSize(width: 96, height: 96), PixelSize(width: 192, height: 192)),
                                         (render, output)] {
            let targets = try harness.render(still, previous: still, size: renderSize)
            let command = try #require(harness.queue.makeCommandBuffer())
            let result = try stage.encode(
                color: targets.color, depth: targets.depth, motion: targets.motion,
                metadata: TemporalFrameMetadata(renderSize: renderSize, outputSize: outputSize,
                                                renderTargetGeneration: 1),
                commandBuffer: command)
            #expect(result.output.width == outputSize.width && result.output.height == outputSize.height)
            command.commit()
            command.waitUntilCompleted()
            #expect(command.status == .completed)
            resets.append(result.resets)
        }
        #expect(resets == [[.firstFrame], [], [.renderSizeChanged, .outputSizeChanged], [.renderSizeChanged, .outputSizeChanged]])
        #expect(stage.scalerCreations == 3)
        #expect(stage.outputTextureBytes >= output.width * output.height * 8)
    }

    @Test func missingInputsAreRefusedBeforeMetalFX() throws {
        let harness = try TemporalHarness()
        let stage = try MetalFXTemporalStage(device: harness.device)
        let targets = try harness.render(still, previous: still, size: render)
        let command = try #require(harness.queue.makeCommandBuffer())
        let metadata = TemporalFrameMetadata(renderSize: render, outputSize: output)
        #expect(throws: MetalFXTemporalError.invalidInput(.missingDepth)) {
            _ = try stage.encode(color: targets.color, depth: nil, motion: targets.motion, metadata: metadata, commandBuffer: command)
        }
        #expect(throws: MetalFXTemporalError.invalidInput(.missingMotionVectors)) {
            _ = try stage.encode(color: targets.color, depth: targets.depth, motion: nil, metadata: metadata, commandBuffer: command)
        }
        #expect(stage.scalerCreations == 0)
    }

    @Test func repeatedCreationAndReleaseKeepsWorking() throws {
        let harness = try TemporalHarness()
        let targets = try harness.render(still, previous: still, size: render)
        for cycle in 0..<10 {
            let stage = try MetalFXTemporalStage(device: harness.device)
            let command = try #require(harness.queue.makeCommandBuffer())
            let result = try stage.encode(
                color: targets.color, depth: targets.depth, motion: targets.motion,
                metadata: TemporalFrameMetadata(renderSize: render, outputSize: output, sessionID: UInt64(cycle)),
                commandBuffer: command)
            #expect(result.resets == [.firstFrame])
            command.commit()
            stage.releaseResources()
            #expect(stage.outputTextureBytes == 0)
            command.waitUntilCompleted()
            #expect(command.status == .completed, "cycle \(cycle): \(command.error.map(String.init(describing:)) ?? "no error")")
        }
    }
}
