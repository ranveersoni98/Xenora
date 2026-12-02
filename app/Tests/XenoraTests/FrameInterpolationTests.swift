// SPDX-License-Identifier: GPL-3.0-or-later
//
// Frame interpolation: the input contract, pacing and frame accounting, and
// MetalFX frame interpolation on the authored fixture.
//
// A generated frame is judged against a reference rendered with the scene at
// the midpoint of its motion. Expected positions come from the scene
// descriptions, not from MetalFX output.
//
// The GPU suite needs macOS 26 or later and a GPU that MetalFX frame
// interpolation supports; elsewhere it is disabled, not passed.

import Foundation
import Metal
import MetalFX
import Testing
@testable import Xenora

struct FrameInterpolationContractTests {
    let render = PixelSize(width: 128, height: 128)
    let output = PixelSize(width: 256, height: 256)
    let parameters = FrameInterpolationParameters(deltaTime: 1.0 / 30, nearPlane: 0.1, farPlane: 100, fieldOfView: 60, aspectRatio: 1)

    var metadata: TemporalFrameMetadata { TemporalFrameMetadata(renderSize: render, outputSize: output) }
    var color: TemporalTextureShape { TemporalTextureShape(size: output, format: .rgba16Float) }
    var depth: TemporalTextureShape { TemporalTextureShape(size: render, format: .depth32Float) }
    var motion: TemporalTextureShape { TemporalTextureShape(size: render, format: .rg16Float) }

    @Test func aCompleteInterpolationIsAccepted() throws {
        try FrameInterpolationContract.validate(
            metadata, parameters: parameters, color: color, previousColor: color, depth: depth, motion: motion)
    }

    @Test func missingInputsAreRefused() {
        #expect(throws: FrameInterpolationError.missingPreviousColor) {
            try FrameInterpolationContract.validate(
                metadata, parameters: parameters, color: color, previousColor: nil, depth: depth, motion: motion)
        }
        #expect(throws: FrameInterpolationError.invalidInput(.missingDepth)) {
            try FrameInterpolationContract.validate(
                metadata, parameters: parameters, color: color, previousColor: color, depth: nil, motion: motion)
        }
        #expect(throws: FrameInterpolationError.invalidInput(.missingMotionVectors)) {
            try FrameInterpolationContract.validate(
                metadata, parameters: parameters, color: color, previousColor: color, depth: depth, motion: nil)
        }
    }

    @Test func colorMustBeAtOutputSizeInOneFormat() {
        let small = TemporalTextureShape(size: render, format: .rgba16Float)
        #expect(throws: FrameInterpolationError.self) {
            try FrameInterpolationContract.validate(
                metadata, parameters: parameters, color: small, previousColor: color, depth: depth, motion: motion)
        }
        let other = TemporalTextureShape(size: output, format: .rgba8Unorm)
        #expect(throws: FrameInterpolationError.self) {
            try FrameInterpolationContract.validate(
                metadata, parameters: parameters, color: color, previousColor: other, depth: depth, motion: motion)
        }
    }

    @Test func cameraParametersAreChecked() {
        var bad = [parameters, parameters, parameters, parameters]
        bad[0].deltaTime = 0
        bad[1].nearPlane = 0
        bad[2].farPlane = 0.05
        bad[3].fieldOfView = 180
        for parameters in bad {
            #expect(throws: FrameInterpolationError.self) {
                try FrameInterpolationContract.validate(
                    metadata, parameters: parameters, color: color, previousColor: color, depth: depth, motion: motion)
            }
        }
    }
}

struct InterpolationPacingTests {
    @Test func withoutInterpolationEveryRefreshRenders() {
        var pacer = InterpolationPacer()
        var counts = PresentedFrameCounts()
        for _ in 0..<4 { counts.record(pacer.next(interpolating: false, hasPreviousFrame: true)) }
        #expect(counts == PresentedFrameCounts(rendered: 4, generated: 0, presented: 4))
    }

    @Test func generatedFramesAlternateWithHeldRenderedFrames() {
        var pacer = InterpolationPacer()
        var steps: [InterpolationPacer.Step] = []
        var hasPrevious = false
        for _ in 0..<5 {
            let step = pacer.next(interpolating: true, hasPreviousFrame: hasPrevious)
            if step != .presentHeld { hasPrevious = true }
            steps.append(step)
        }
        // The first frame has nothing to interpolate from.
        #expect(steps == [.render, .renderAndPresentGenerated, .presentHeld, .renderAndPresentGenerated, .presentHeld])
        var counts = PresentedFrameCounts()
        steps.forEach { counts.record($0) }
        #expect(counts == PresentedFrameCounts(rendered: 3, generated: 2, presented: 5))
    }

    @Test func turningInterpolationOffStillShowsTheHeldFrame() {
        var pacer = InterpolationPacer()
        #expect(pacer.next(interpolating: true, hasPreviousFrame: true) == .renderAndPresentGenerated)
        #expect(pacer.next(interpolating: false, hasPreviousFrame: true) == .presentHeld)
        #expect(pacer.next(interpolating: false, hasPreviousFrame: true) == .render)
        pacer = InterpolationPacer()
        _ = pacer.next(interpolating: true, hasPreviousFrame: true)
        pacer.reset()
        #expect(pacer.next(interpolating: false, hasPreviousFrame: true) == .render)
    }

    @Test func ratesCountEachKindSeparately() {
        var meter = FrameRateMeter(window: 1)
        // 60 refreshes in one second, alternating generated and held frames.
        for index in 0..<60 {
            meter.record(index.isMultiple(of: 2) ? .renderAndPresentGenerated : .presentHeld, at: Double(index) / 60)
        }
        let rates = meter.rates(at: 59.0 / 60)
        #expect(rates?.rendered == 30)
        #expect(rates?.generated == 30)
        #expect(rates?.presented == 60)
        // Events older than the window are dropped.
        meter.record(.render, at: 5)
        #expect(meter.rates(at: 5) == nil)
    }
}

// MARK: - GPU

private let interpolationDevice = MTLCreateSystemDefaultDevice()
private let interpolationSupported = FrameInterpolationSupport.availability(device: interpolationDevice).isAvailable

@MainActor
@Suite(.enabled(if: interpolationSupported, "needs macOS 26 and a GPU that MetalFX frame interpolation supports"))
struct MetalFXFrameInterpolationTests {
    let size = PixelSize(width: 256, height: 256)
    let parameters = FrameInterpolationParameters(deltaTime: 1.0 / 30, nearPlane: 0.1, farPlane: 100, fieldOfView: 60, aspectRatio: 1)

    func quad(at x: Float) -> FixtureQuad {
        FixtureQuad(center: SIMD2(x, 0.5), halfSize: SIMD2(0.12, 0.12), depth: 0.3, stripes: 3,
                    colorA: SIMD3(0.9, 0.1, 0.1), colorB: SIMD3(1, 0.8, 0.2))
    }

    func frame(quadAt x: Float, camera: Float = 0) -> TemporalFixtureFrame {
        TemporalFixtureFrame(camera: SIMD2(camera, 0), zonePlateRate: 60, quads: [quad(at: x)])
    }

    /// Renders `frames` at full size and interpolates between each
    /// consecutive pair with one stage, as a presenter would. The first pair
    /// resets history, and MetalFX then returns the newer frame unchanged, so
    /// a sequence needs at least three frames. Returns the last generated
    /// frame, the two rendered frames around it and each pair's resets.
    @available(macOS 26.0, *)
    func interpolate(_ frames: [TemporalFixtureFrame], motionScale: SIMD2<Float> = SIMD2(1, 1),
                     cuts: Set<Int> = [], stage: MetalFXFrameInterpolationStage? = nil)
        throws -> (generated: [Float], previous: [Float], current: [Float], resets: [[TemporalHistoryReset]]) {
        let harness = try TemporalHarness()
        let stage = try stage ?? MetalFXFrameInterpolationStage(device: harness.device)
        var rendered = [try harness.render(frames[0], previous: nil, size: size)]
        var resets: [[TemporalHistoryReset]] = []
        var generated: [Float] = []
        for index in 1..<frames.count {
            rendered.append(try harness.render(frames[index], previous: frames[index - 1], size: size))
            let command = try #require(harness.queue.makeCommandBuffer())
            var metadata = TemporalFrameMetadata(renderSize: size, outputSize: size, motionVectorScale: motionScale)
            metadata.cameraCut = cuts.contains(index)
            let current = rendered[index]
            let result = try stage.encode(
                color: current.color, previousColor: rendered[index - 1].color, depth: current.depth,
                motion: current.motion, metadata: metadata, parameters: parameters, commandBuffer: command)
            command.commit()
            command.waitUntilCompleted()
            try #require(command.status == .completed, "\(command.error.map(String.init(describing:)) ?? "")")
            resets.append(result.resets)
            generated = try TemporalTestSupport.readFloats(result.output, queue: harness.queue)
        }
        return (generated,
                try TemporalTestSupport.readFloats(rendered[frames.count - 2].color, queue: harness.queue),
                try TemporalTestSupport.readFloats(rendered[frames.count - 1].color, queue: harness.queue),
                resets)
    }

    /// Errors of the generated frame and of both rendered frames against a
    /// reference at the midpoint of the last step.
    @available(macOS 26.0, *)
    func midpointErrors(_ frames: [TemporalFixtureFrame], midpoint: TemporalFixtureFrame,
                        motionScale: SIMD2<Float> = SIMD2(1, 1)) throws -> (generated: Double, previous: Double, current: Double) {
        let run = try interpolate(frames, motionScale: motionScale)
        #expect(run.generated.allSatisfy { $0.isFinite })
        let reference = try TemporalHarness().reference(midpoint, size: size)
        return (TemporalTestSupport.meanAbsoluteError(run.generated, reference),
                TemporalTestSupport.meanAbsoluteError(run.previous, reference),
                TemporalTestSupport.meanAbsoluteError(run.current, reference))
    }

    /// The quad moving `step` view units right per frame, from x = 0.35.
    func movingQuad(_ count: Int, step: Float) -> [TemporalFixtureFrame] {
        (0..<count).map { frame(quadAt: 0.35 + Float($0) * step) }
    }

    @Test func aGeneratedFrameLiesBetweenTheRenderedFrames() throws {
        guard #available(macOS 26.0, *) else { return }
        // The quad moves 16 output pixels right per frame. The last generated
        // frame belongs halfway between frames 2 and 3.
        let step: Float = 16.0 / 256
        let errors = try midpointErrors(movingQuad(4, step: step), midpoint: frame(quadAt: 0.35 + 2.5 * step))
        print("frame-interpolation quad: generated MAE \(errors.generated), previous MAE \(errors.previous), current MAE \(errors.current)")
        #expect(errors.generated < errors.previous)
        #expect(errors.generated < errors.current)
    }

    @Test func aPanningCameraIsInterpolatedToo() throws {
        guard #available(macOS 26.0, *) else { return }
        let step: Float = 12.0 / 256
        let frames = (0..<4).map { frame(quadAt: 0.5, camera: Float($0) * step) }
        let errors = try midpointErrors(frames, midpoint: frame(quadAt: 0.5, camera: 2.5 * step))
        print("frame-interpolation pan: generated MAE \(errors.generated), previous MAE \(errors.previous), current MAE \(errors.current)")
        #expect(errors.generated < errors.previous)
        #expect(errors.generated < errors.current)
    }

    @Test func reversedMotionVectorsDoWorse() throws {
        guard #available(macOS 26.0, *) else { return }
        let step: Float = 16.0 / 256
        let midpoint = frame(quadAt: 0.35 + 2.5 * step)
        let genuine = try midpointErrors(movingQuad(4, step: step), midpoint: midpoint)
        let reversed = try midpointErrors(movingQuad(4, step: step), midpoint: midpoint, motionScale: SIMD2(-1, -1))
        print("frame-interpolation vectors: genuine MAE \(genuine.generated), reversed MAE \(reversed.generated)")
        #expect(genuine.generated < reversed.generated)
    }

    @Test func theFirstPairReturnsTheNewerFrameUnchanged() throws {
        guard #available(macOS 26.0, *) else { return }
        let run = try interpolate(movingQuad(2, step: 16.0 / 256))
        #expect(run.resets == [[.firstFrame]])
        #expect(TemporalTestSupport.meanAbsoluteError(run.generated, run.current) < 1e-3)
    }

    @Test func aCameraCutReturnsTheNewerFrameInsteadOfBlendingScenes() throws {
        guard #available(macOS 26.0, *) else { return }
        let step: Float = 8.0 / 256
        var frames = movingQuad(4, step: step)
        // The last pair crosses a large scene change. With the reported cut,
        // MetalFX must return frame 3 rather than blend it with frame 2.
        frames[3] = frame(quadAt: 0.78)
        let run = try interpolate(frames, cuts: [3])
        let error = TemporalTestSupport.meanAbsoluteError(run.generated, run.current)
        print("frame-interpolation cut: generated-vs-current MAE \(error)")
        #expect(run.resets.last == [.cameraCut])
        #expect(error < 1e-3)
    }

    @Test func historyResetsFollowTheTracker() throws {
        guard #available(macOS 26.0, *) else { return }
        let harness = try TemporalHarness()
        let stage = try MetalFXFrameInterpolationStage(device: harness.device)
        let run = try interpolate(movingQuad(5, step: 8.0 / 256), cuts: [3], stage: stage)
        #expect(run.resets == [[.firstFrame], [], [.cameraCut], []])
        #expect(stage.interpolatorCreations == 1)
        stage.releaseResources()
        #expect(stage.outputTextureBytes == 0)
    }

    /// Runs `frames` the way the fixture window does: render at `render`
    /// size, enlarge to `output` bilinearly or with MetalFX temporal scaling,
    /// copy into the output history, and interpolate each consecutive pair.
    /// `interpolationJitter` maps the render jitter to the jitter reported to
    /// the interpolator. Returns the last generated frame and the two
    /// enlarged frames around it.
    @available(macOS 26.0, *)
    func windowPath(_ frames: [TemporalFixtureFrame], render: PixelSize, output: PixelSize, temporal: Bool,
                    interpolationJitter: (SIMD2<Float>) -> SIMD2<Float> = { $0 },
                    motionScale: SIMD2<Float> = SIMD2(1, 1))
        throws -> (generated: [Float], previous: [Float], current: [Float]) {
        let harness = try TemporalHarness()
        let history = try OutputFrameHistory(device: harness.device)
        let interpolation = try MetalFXFrameInterpolationStage(device: harness.device)
        let scaler = temporal ? try MetalFXTemporalStage(device: harness.device, synchronousInitialization: true) : nil
        let targets = try harness.renderer.makeTargets(size: render)
        let parameters = FrameInterpolationParameters(
            deltaTime: 1.0 / 30, nearPlane: 0.1, farPlane: 100, fieldOfView: 60,
            aspectRatio: Float(output.width) / Float(output.height))
        var generated: MTLTexture?
        for (index, frame) in frames.enumerated() {
            let jitter = temporal ? TemporalJitterSequence.offset(index) : .zero
            let command = try #require(harness.queue.makeCommandBuffer())
            try harness.renderer.encode(frame, previous: index == 0 ? nil : frames[index - 1], jitter: jitter,
                                        into: targets, commandBuffer: command)
            var metadata = TemporalFrameMetadata(renderSize: render, outputSize: output, jitter: jitter,
                                                 motionVectorScale: motionScale, renderTargetGeneration: targets.generation)
            var source: MTLTexture = targets.color
            if let scaler {
                source = try scaler.encode(color: targets.color, depth: targets.depth, motion: targets.motion,
                                           metadata: metadata, commandBuffer: command).output
            }
            let current = try history.push(source, outputSize: output, commandBuffer: command)
            if let previous = history.previous {
                metadata.jitter = interpolationJitter(jitter)
                generated = try interpolation.encode(
                    color: current, previousColor: previous, depth: targets.depth, motion: targets.motion,
                    metadata: metadata, parameters: parameters, commandBuffer: command).output
            }
            command.commit()
            command.waitUntilCompleted()
            try #require(command.status == .completed, "\(command.error.map(String.init(describing:)) ?? "")")
        }
        return (try TemporalTestSupport.readFloats(try #require(generated), queue: harness.queue),
                try TemporalTestSupport.readFloats(try #require(history.previous), queue: harness.queue),
                try TemporalTestSupport.readFloats(try #require(history.newest), queue: harness.queue))
    }

    @Test func aReducedRenderSizeIsInterpolatedAtOutputSize() throws {
        guard #available(macOS 26.0, *) else { return }
        // Rendered at 128 × 128 and enlarged bilinearly to 256 × 256, as the
        // window's Bilinear choice does. The quad moves 16 output pixels per
        // frame.
        let step: Float = 16.0 / 256
        let run = try windowPath(movingQuad(4, step: step), render: PixelSize(width: 128, height: 128),
                                 output: size, temporal: false)
        let reference = try TemporalHarness().reference(frame(quadAt: 0.35 + 2.5 * step), size: size)
        let outputUnits = try windowPath(movingQuad(4, step: step), render: PixelSize(width: 128, height: 128),
                                         output: size, temporal: false, motionScale: SIMD2(2, 2))
        let errors = (TemporalTestSupport.meanAbsoluteError(run.generated, reference),
                      TemporalTestSupport.meanAbsoluteError(run.previous, reference),
                      TemporalTestSupport.meanAbsoluteError(run.current, reference))
        let outputUnitError = TemporalTestSupport.meanAbsoluteError(outputUnits.generated, reference)
        print("frame-interpolation bilinear 128->256: generated MAE \(errors.0), output-unit scale MAE \(outputUnitError), previous MAE \(errors.1), current MAE \(errors.2)")
        #expect(errors.0 < errors.1)
        #expect(errors.0 < errors.2)
        // MetalFX already accounts for the declared render-to-output size
        // change; passing output-pixel units double-applies it on this Mac.
        #expect(errors.0 < outputUnitError)
    }

    @Test func temporalOutputIsInterpolatedToo() throws {
        guard #available(macOS 26.0, *) else { return }
        // The window's MetalFX Temporal choice: jittered 128 × 128 frames,
        // reconstructed at 256 × 256, then interpolated. The quad moves 8
        // output pixels per frame; twelve frames give the scaler history.
        let step: Float = 8.0 / 256
        let frames = movingQuad(12, step: step)
        let midpoint = frame(quadAt: 0.35 + 10.5 * step)
        let render = PixelSize(width: 128, height: 128)
        let reference = try TemporalHarness().reference(midpoint, size: size)
        let reported = try windowPath(frames, render: render, output: size, temporal: true)
        let zero = try windowPath(frames, render: render, output: size, temporal: true, interpolationJitter: { _ in .zero })
        let errors = (TemporalTestSupport.meanAbsoluteError(reported.generated, reference),
                      TemporalTestSupport.meanAbsoluteError(reported.previous, reference),
                      TemporalTestSupport.meanAbsoluteError(reported.current, reference),
                      TemporalTestSupport.meanAbsoluteError(zero.generated, reference))
        print("frame-interpolation temporal 128->256: generated MAE \(errors.0) (render jitter reported), \(errors.3) (zero jitter), previous MAE \(errors.1), current MAE \(errors.2)")
        #expect(errors.0 < errors.1)
        #expect(errors.0 < errors.2)
    }

    @Test func missingPreviousColorIsRefusedBeforeMetalFX() throws {
        guard #available(macOS 26.0, *) else { return }
        let harness = try TemporalHarness()
        let stage = try MetalFXFrameInterpolationStage(device: harness.device)
        let targets = try harness.render(frame(quadAt: 0.5), previous: nil, size: size)
        let command = try #require(harness.queue.makeCommandBuffer())
        #expect(throws: FrameInterpolationError.missingPreviousColor) {
            _ = try stage.encode(color: targets.color, previousColor: nil, depth: targets.depth, motion: targets.motion,
                                 metadata: TemporalFrameMetadata(renderSize: size, outputSize: size),
                                 parameters: parameters, commandBuffer: command)
        }
        #expect(stage.interpolatorCreations == 0)
    }
}

@MainActor
@Suite(.enabled(if: interpolationDevice != nil, "needs a Metal device"))
struct OutputFrameHistoryTests {
    let size = PixelSize(width: 64, height: 64)

    func frame(quadAt x: Float) -> TemporalFixtureFrame {
        TemporalFixtureFrame(camera: .zero, zonePlateRate: 60, quads: [
            FixtureQuad(center: SIMD2(x, 0.5), halfSize: SIMD2(0.2, 0.2), depth: 0.3, stripes: 3,
                        colorA: SIMD3(0.9, 0.1, 0.1), colorB: SIMD3(1, 0.8, 0.2)),
        ])
    }

    func push(_ texture: MTLTexture, into history: OutputFrameHistory, output: PixelSize, harness: TemporalHarness) throws {
        let command = try #require(harness.queue.makeCommandBuffer())
        try history.push(texture, outputSize: output, commandBuffer: command)
        command.commit()
        command.waitUntilCompleted()
        try #require(command.status == .completed)
    }

    @Test func anEqualSizeCopyKeepsEveryPixel() throws {
        let harness = try TemporalHarness()
        let history = try OutputFrameHistory(device: harness.device)
        let rendered = try harness.render(frame(quadAt: 0.4), previous: nil, size: size)
        try push(rendered.color, into: history, output: size, harness: harness)
        let source = try TemporalTestSupport.readFloats(rendered.color, queue: harness.queue)
        let copy = try TemporalTestSupport.readFloats(try #require(history.newest), queue: harness.queue)
        // Alpha is written as 1; compare color channels.
        let rgb = { (pixels: [Float]) in pixels.enumerated().filter { $0.offset % 4 != 3 }.map(\.element) }
        #expect(rgb(source) == rgb(copy))
        #expect(history.previous == nil)
    }

    @Test func theNewestTwoFramesRotate() throws {
        let harness = try TemporalHarness()
        let history = try OutputFrameHistory(device: harness.device)
        let first = try harness.render(frame(quadAt: 0.3), previous: nil, size: size)
        let second = try harness.render(frame(quadAt: 0.5), previous: nil, size: size)
        let third = try harness.render(frame(quadAt: 0.7), previous: nil, size: size)
        try push(first.color, into: history, output: size, harness: harness)
        try push(second.color, into: history, output: size, harness: harness)
        try push(third.color, into: history, output: size, harness: harness)
        let read = { (texture: MTLTexture?) in try TemporalTestSupport.readFloats(try #require(texture), queue: harness.queue) }
        #expect(TemporalTestSupport.meanAbsoluteError(try read(history.newest), try read(third.color)) < 1e-6)
        #expect(TemporalTestSupport.meanAbsoluteError(try read(history.previous), try read(second.color)) < 1e-6)
        #expect(history.hasFrame(at: size))
    }

    @Test func aNewOutputSizeDiscardsBothFrames() throws {
        let harness = try TemporalHarness()
        let history = try OutputFrameHistory(device: harness.device)
        let rendered = try harness.render(frame(quadAt: 0.4), previous: nil, size: size)
        try push(rendered.color, into: history, output: size, harness: harness)
        try push(rendered.color, into: history, output: size, harness: harness)
        let larger = PixelSize(width: 128, height: 128)
        #expect(!history.hasFrame(at: larger))
        try push(rendered.color, into: history, output: larger, harness: harness)
        #expect(history.previous == nil)
        #expect(history.newest?.width == 128)
        history.releaseResources()
        #expect(history.allocatedBytes == 0)
        #expect(!history.hasFrame(at: larger))
    }
}
