// SPDX-License-Identifier: GPL-3.0-or-later
//
// The MetalFX Temporal Fixture window: the authored scene from
// `TemporalFixtureRenderer.swift`, rendered at a reduced resolution and
// enlarged to the window with conventional, MetalFX spatial or MetalFX
// temporal scaling, optionally with MetalFX frame interpolation between
// rendered frames.
//
// Unlike the Guest Presentation window, Xenora chooses this render size, so
// scaling here does reduce rendering work. The scene is Xenora's own test
// content and says nothing about game compatibility.

import Metal
import MetalFX
import MetalKit
import QuartzCore
import SwiftUI

/// What the fixture window shows about its last frames.
struct TemporalFixtureReport: Equatable, Sendable {
    var plan: PresentationScalingPlan?
    var comparing = false
    /// History resets so far, and the reasons for the latest one.
    var historyResets = 0
    var lastResetReasons: [TemporalHistoryReset] = []
    var scalerCreations = 0
    /// Without interpolation, GPU time of whole frames (scene, scaling and
    /// presentation). With it, GPU time of rendered frames up to the copy
    /// into the output history, without presentation.
    var gpuTime: FrameTimingSummary?
    var error: String?

    /// Whether frame interpolation can run on this Mac, and why not.
    var interpolationAvailability: FeatureAvailability?
    var interpolating = false
    /// Frames since interpolation was last switched on or off.
    var frameCounts = PresentedFrameCounts()
    var frameRates: FrameRates?
    /// GPU time of the interpolator's work alone.
    var generationGPUTime: FrameTimingSummary?
    /// From encoding a rendered frame to the system reporting that frame on
    /// screen. Generated frames are not included.
    var renderedFrameLatency: FrameTimingSummary?
    var interpolationResets = 0
    var lastInterpolationResetReasons: [TemporalHistoryReset] = []
    /// The interpolator's output texture and the two history textures.
    /// MetalFX's internal memory is not included.
    var interpolationBytes = 0
    var interpolationError: String?
}

@MainActor
@Observable
final class TemporalFixtureModel {
    static let windowID = "temporal-fixture"
    /// The modes this window offers. Automatic is the same as spatial here.
    static let modes: [UpscalingMode] = [.off, .metalFXSpatial, .metalFXTemporal]

    var mode = UpscalingMode.metalFXTemporal
    var quality = UpscalingQuality.performance
    /// Stops the scene's motion. Jitter continues, so temporal scaling keeps
    /// refining a still image.
    var paused = false
    /// Presents a generated frame between each pair of rendered frames.
    var interpolation = false {
        didSet { if interpolation && comparison { comparison = false } }
    }
    /// Shows the raw input beside the applied scaling result.
    var comparison = false {
        didSet { if comparison && interpolation { interpolation = false } }
    }
    private(set) var report = TemporalFixtureReport()
    /// Read and cleared by the renderer at its next frame.
    @ObservationIgnored var cutRequested = false

    func requestCut() { cutRequested = true }

    func publish(_ report: TemporalFixtureReport) {
        if report != self.report { self.report = report }
    }
}

enum TemporalFixtureViewError: Error, LocalizedError {
    case noMetalDevice
    case noCommandQueue
    case noCommandBuffer
    case presentPipeline(String)

    var errorDescription: String? {
        switch self {
        case .noMetalDevice: "This Mac has no Metal device."
        case .noCommandQueue: "Metal could not create a command queue."
        case .noCommandBuffer: "Metal could not create a command buffer."
        case .presentPipeline(let detail): "The fixture's presentation pipeline could not be built: \(detail)"
        }
    }
}

/// Draws the fixture into an `MTKView`. Main-thread only, like `MTKView`.
@MainActor
final class TemporalFixturePresenter {
    static let drawableFormat = MTLPixelFormat.bgra8Unorm_srgb
    static let reportInterval: CFTimeInterval = 0.25
    /// Camera values for the interpolator. The fixture is a flat scene with
    /// depth in 0...1, not a perspective camera, so these are nominal.
    static let nominalCamera = (nearPlane: Float(0.1), farPlane: Float(100), fieldOfView: Float(60))

    private let device: MTLDevice
    private let queue: MTLCommandQueue
    private let capabilities: GraphicsCapabilities?
    private let renderer: TemporalFixtureRenderer
    private let presentPipeline: MTLRenderPipelineState
    private let sampler: MTLSamplerState
    private let nearestSampler: MTLSamplerState?
    private let interpolationAvailability: FeatureAvailability
    private var temporalStage: MetalFXTemporalStage?
    private var spatialStage: MetalFXSpatialStage?
    /// A `MetalFXFrameInterpolationStage` on macOS 26 or later.
    private var interpolationStorage: AnyObject?
    private var outputHistory: OutputFrameHistory?
    private var targets: TemporalFixtureTargets?
    private var previousFrame: TemporalFixtureFrame?
    private var lastPath: PresentationScalingPlan.Path?
    private var sceneIndex = 0
    private var jitterIndex = 0
    private var variant = TemporalFixtureScene.Variant.first
    private var report = TemporalFixtureReport()
    private var pacer = InterpolationPacer()
    private var meter = FrameRateMeter(window: 1)
    private var wasInterpolating = false
    private var lastRenderTime: CFTimeInterval?
    private var gpuTimes = FrameTimingHistory(capacity: 120)
    private var generationTimes = FrameTimingHistory(capacity: 120)
    private var latencies = FrameTimingHistory(capacity: 120)
    /// When the rendered frame held for the next refresh was encoded.
    private var heldRenderTime: CFTimeInterval?
    /// Changes when interpolation is switched, so GPU times from frames
    /// encoded before the switch are not mixed with later ones.
    private var timingEpoch = 0
    private var lastPublished: CFTimeInterval = 0

    init(device: MTLDevice, capabilities: GraphicsCapabilities?) throws {
        guard let queue = device.makeCommandQueue() else { throw TemporalFixtureViewError.noCommandQueue }
        self.device = device
        self.queue = queue
        self.capabilities = capabilities
        renderer = try TemporalFixtureRenderer(device: device)
        do {
            let library = try device.makeLibrary(source: Self.presentShader, options: nil)
            let descriptor = MTLRenderPipelineDescriptor()
            descriptor.label = "Xenora temporal fixture presentation"
            descriptor.vertexFunction = library.makeFunction(name: "fixture_present_vertex")
            descriptor.fragmentFunction = library.makeFunction(name: "fixture_present_fragment")
            descriptor.colorAttachments[0].pixelFormat = Self.drawableFormat
            presentPipeline = try device.makeRenderPipelineState(descriptor: descriptor)
        } catch {
            throw TemporalFixtureViewError.presentPipeline(error.localizedDescription)
        }
        let samplerDescriptor = MTLSamplerDescriptor()
        samplerDescriptor.minFilter = .linear
        samplerDescriptor.magFilter = .linear
        samplerDescriptor.sAddressMode = .clampToEdge
        samplerDescriptor.tAddressMode = .clampToEdge
        guard let sampler = device.makeSamplerState(descriptor: samplerDescriptor) else {
            throw TemporalFixtureViewError.presentPipeline("no sampler")
        }
        self.sampler = sampler
        samplerDescriptor.minFilter = .nearest
        samplerDescriptor.magFilter = .nearest
        self.nearestSampler = device.makeSamplerState(descriptor: samplerDescriptor)
        interpolationAvailability = FrameInterpolationSupport.availability(device: device)
        report.interpolationAvailability = interpolationAvailability
    }

    func draw(in view: MTKView, model: TemporalFixtureModel) {
        guard let width = Int(exactly: view.drawableSize.width.rounded(.towardZero)),
              let height = Int(exactly: view.drawableSize.height.rounded(.towardZero)) else { return }
        let drawableSize = PixelSize(width: width, height: height)
        guard !drawableSize.isEmpty,
              let drawable = view.currentDrawable,
              let pass = view.currentRenderPassDescriptor else { return }
        let comparison: TemporalComparisonLayout?
        if model.comparison {
            let size = PixelSize(width: drawable.texture.width, height: drawable.texture.height)
            guard let layout = TemporalComparisonLayout(drawable: size) else {
                report.comparing = false
                report.plan = nil
                report.error = "The comparison requires two nonempty drawable panels."
                model.publish(report)
                return
            }
            comparison = layout
        } else {
            comparison = nil
        }
        let output = comparison?.panelSize ?? drawableSize
        guard let render = UpscalingQuality.renderSize(forOutput: output, ratio: model.quality.outputToRenderRatio) else { return }
        let now = CACurrentMediaTime()

        let interpolating = comparison == nil && model.interpolation && interpolationAvailability.isAvailable
        if interpolating != wasInterpolating { switchInterpolation(on: interpolating) }
        let history = interpolating ? outputHistory : nil
        var step = pacer.next(interpolating: interpolating, hasPreviousFrame: history?.hasFrame(at: output) ?? false)

        if step == .presentHeld {
            // Show the rendered frame held back while the generated frame
            // before it was on screen. Nothing is rendered and the scene
            // does not advance.
            if let history, history.hasFrame(at: output), let held = history.newest,
               let commandBuffer = queue.makeCommandBuffer() {
                commandBuffer.label = "Xenora temporal fixture held frame"
                if encodePresentation(of: held, pass: pass, commandBuffer: commandBuffer) {
                    if let heldRenderTime { measureLatency(of: drawable, renderedAt: heldRenderTime) }
                    commandBuffer.present(drawable)
                }
                heldRenderTime = nil
                commandBuffer.commit()
                count(step, at: now, model: model)
                return
            }
            // The window changed size since: render instead.
            pacer.reset()
            step = .render
        }

        guard let commandBuffer = queue.makeCommandBuffer() else { return }
        commandBuffer.label = "Xenora temporal fixture"

        var plan = PresentationScalingPlan.resolve(
            requested: model.mode, input: render, output: output, capabilities: capabilities,
            temporalInputs: true, liveResize: view.inLiveResize, workload: .reducedRenderResolution)
        if lastPath == .metalFXTemporal, plan.path != .metalFXTemporal {
            temporalStage?.invalidateHistory(.scalingModeChanged)
        }
        if let lastPath, lastPath != plan.path, #available(macOS 26.0, *) {
            interpolationStage?.invalidateHistory(.scalingModeChanged)
        }

        let cut = model.cutRequested
        if cut {
            model.cutRequested = false
            variant = variant == .first ? .second : .first
            previousFrame = nil
        }
        let frame = TemporalFixtureScene.frame(sceneIndex, variant: variant)
        let jitter = plan.path == .metalFXTemporal ? TemporalJitterSequence.offset(jitterIndex) : .zero

        var source: MTLTexture?
        var raw: MTLTexture?
        do {
            if targets?.size != render {
                // MetalFX needs only shader reads on its inputs on the GPUs
                // tested; the stages check the actual requirement.
                targets = try renderer.makeTargets(size: render)
            }
            guard let targets else { return }
            try renderer.encode(frame, previous: previousFrame, jitter: jitter, into: targets, commandBuffer: commandBuffer)
            raw = targets.color
            switch plan.path {
            case .metalFXTemporal:
                source = try encodeTemporal(targets: targets, output: output, jitter: jitter, cut: cut, commandBuffer: commandBuffer)
            case .metalFXSpatial:
                source = try encodeSpatial(targets: targets, output: output, commandBuffer: commandBuffer)
            case .conventional:
                source = targets.color
            }
            report.error = nil
        } catch {
            let reason = (error as? LocalizedError)?.errorDescription ?? error.localizedDescription
            plan = plan.fallingBack(because: reason)
            report.error = reason
            source = targets?.color
        }
        if plan.path != .metalFXTemporal { temporalStage?.releaseResources() }
        if plan.path != .metalFXSpatial { spatialStage?.releaseResources() }
        lastPath = plan.path

        // With interpolation, the scaled frame is copied into the output
        // history, rendered work is committed on its own so its GPU time is
        // known, and the generated frame is encoded in a second buffer.
        var shown = source
        var renderedCommitted = false
        if let history, let scaled = source, let targets {
            let deltaTime = lastRenderTime.map { now - $0 } ?? 2.0 / 60
            do {
                let current = try history.push(scaled, outputSize: output, commandBuffer: commandBuffer)
                shown = current
                commit(commandBuffer, timing: .rendered)
                renderedCommitted = true
                if step == .renderAndPresentGenerated, let previous = history.previous {
                    shown = try generate(
                        current: current, previous: previous, targets: targets, output: output,
                        jitter: jitter, cut: cut, deltaTime: deltaTime)
                }
                report.interpolationError = nil
            } catch {
                report.interpolationError = (error as? LocalizedError)?.errorDescription ?? error.localizedDescription
                // Start again from a fresh pair; show the rendered frame now.
                history.clear()
                if #available(macOS 26.0, *) { interpolationStage?.releaseResources() }
                pacer.reset()
                step = .render
                if !renderedCommitted { shown = source }
            }
            report.interpolationBytes = history.allocatedBytes + interpolationOutputBytes
        }
        lastRenderTime = now

        let presentBuffer = renderedCommitted ? queue.makeCommandBuffer() : commandBuffer
        var comparisonPresented = false
        if let shown, let presentBuffer {
            presentBuffer.label = renderedCommitted ? "Xenora temporal fixture presentation" : commandBuffer.label
            let encoded: Bool
            if let comparison {
                if let raw, let nearestSampler {
                    encoded = TemporalComparisonPresentation.encode(
                        raw: raw, applied: shown, layout: comparison, pipeline: presentPipeline,
                        nearestSampler: nearestSampler, linearSampler: sampler, pass: pass,
                        commandBuffer: presentBuffer)
                } else {
                    // A new raw frame and nearest sampler are required.
                    encoded = false
                }
            } else {
                encoded = encodePresentation(of: shown, pass: pass, commandBuffer: presentBuffer)
            }
            if encoded {
                comparisonPresented = comparison != nil
                // A generated frame is on screen now; the rendered frame
                // follows at the next refresh.
                if step == .renderAndPresentGenerated {
                    heldRenderTime = now
                } else {
                    measureLatency(of: drawable, renderedAt: now)
                }
                presentBuffer.present(drawable)
            }
            if renderedCommitted {
                presentBuffer.commit()
            } else {
                commit(presentBuffer, timing: .wholeFrame)
            }
        } else if !renderedCommitted {
            commandBuffer.commit()
        }

        // If comparison rendering failed before new scene targets were
        // encoded, leave the scene at its previous frame. The original full
        // presentation mode retains its established behavior.
        if comparison == nil || raw != nil {
            previousFrame = frame
            jitterIndex += 1
            if !model.paused { sceneIndex += 1 }
        }
        report.scalerCreations = (temporalStage?.scalerCreations ?? 0) + (spatialStage?.scalerCreations ?? 0)
        if comparison != nil && !comparisonPresented {
            report.comparing = false
            report.plan = nil
            if report.error == nil { report.error = "Could not encode the two comparison panels." }
            model.publish(report)
        } else {
            report.plan = plan
            report.comparing = comparisonPresented
            count(step, at: now, model: model)
        }
    }

    @available(macOS 26.0, *)
    private var interpolationStage: MetalFXFrameInterpolationStage? {
        get { interpolationStorage as? MetalFXFrameInterpolationStage }
        set { interpolationStorage = newValue }
    }

    private var interpolationOutputBytes: Int {
        guard #available(macOS 26.0, *) else { return 0 }
        return interpolationStage?.outputTextureBytes ?? 0
    }

    private func switchInterpolation(on: Bool) {
        wasInterpolating = on
        pacer.reset()
        meter = FrameRateMeter(window: 1)
        gpuTimes = FrameTimingHistory(capacity: 120)
        generationTimes = FrameTimingHistory(capacity: 120)
        latencies = FrameTimingHistory(capacity: 120)
        heldRenderTime = nil
        timingEpoch += 1
        lastRenderTime = nil
        report.interpolating = on
        report.frameCounts = PresentedFrameCounts()
        report.frameRates = nil
        report.gpuTime = nil
        report.generationGPUTime = nil
        report.renderedFrameLatency = nil
        report.interpolationError = nil
        if on {
            do {
                outputHistory = try OutputFrameHistory(device: device)
            } catch {
                report.interpolationError = error.errorDescription
            }
        } else {
            outputHistory?.releaseResources()
            outputHistory = nil
            interpolationStorage = nil
            report.interpolationBytes = 0
        }
    }

    /// Encodes the frame between `previous` and `current` in its own command
    /// buffer and returns it.
    private func generate(
        current: MTLTexture, previous: MTLTexture, targets: TemporalFixtureTargets, output: PixelSize,
        jitter: SIMD2<Float>, cut: Bool, deltaTime: CFTimeInterval
    ) throws -> MTLTexture {
        guard #available(macOS 26.0, *) else {
            throw FrameInterpolationError.requiresNewerMacOS(ProcessInfo.processInfo.operatingSystemVersionString)
        }
        let stage: MetalFXFrameInterpolationStage
        if let interpolationStage {
            stage = interpolationStage
        } else {
            stage = try MetalFXFrameInterpolationStage(device: device)
            interpolationStage = stage
        }
        guard let commandBuffer = queue.makeCommandBuffer() else { throw TemporalFixtureViewError.noCommandBuffer }
        commandBuffer.label = "Xenora temporal fixture generated frame"
        let metadata = TemporalFrameMetadata(
            renderSize: targets.size, outputSize: output, jitter: jitter,
            cameraCut: cut, renderTargetGeneration: targets.generation)
        let parameters = FrameInterpolationParameters(
            deltaTime: Float(min(max(deltaTime, 1.0 / 480), 0.25)),
            nearPlane: Self.nominalCamera.nearPlane, farPlane: Self.nominalCamera.farPlane,
            fieldOfView: Self.nominalCamera.fieldOfView,
            aspectRatio: Float(output.width) / Float(output.height))
        let result = try stage.encode(
            color: current, previousColor: previous, depth: targets.depth, motion: targets.motion,
            metadata: metadata, parameters: parameters, commandBuffer: commandBuffer)
        if !result.resets.isEmpty {
            report.interpolationResets += 1
            report.lastInterpolationResetReasons = result.resets
        }
        commit(commandBuffer, timing: .generated)
        return result.output
    }

    private func encodeTemporal(
        targets: TemporalFixtureTargets, output: PixelSize, jitter: SIMD2<Float>, cut: Bool,
        commandBuffer: MTLCommandBuffer
    ) throws -> MTLTexture {
        let stage: MetalFXTemporalStage
        if let temporalStage {
            stage = temporalStage
        } else {
            stage = try MetalFXTemporalStage(device: device)
            temporalStage = stage
        }
        let metadata = TemporalFrameMetadata(
            renderSize: targets.size, outputSize: output, jitter: jitter,
            cameraCut: cut, renderTargetGeneration: targets.generation)
        let result = try stage.encode(
            color: targets.color, depth: targets.depth, motion: targets.motion,
            metadata: metadata, commandBuffer: commandBuffer)
        if !result.resets.isEmpty {
            report.historyResets += 1
            report.lastResetReasons = result.resets
        }
        return result.output
    }

    private func encodeSpatial(
        targets: TemporalFixtureTargets, output: PixelSize, commandBuffer: MTLCommandBuffer
    ) throws -> MTLTexture {
        let stage: MetalFXSpatialStage
        if let spatialStage {
            stage = spatialStage
        } else {
            stage = try MetalFXSpatialStage(device: device)
            spatialStage = stage
        }
        // The fixture's color is linear, not display-encoded like guest frames.
        let configuration = MetalFXSpatialConfiguration(
            input: targets.size, output: output, inputFormat: TemporalFixtureRenderer.colorFormat,
            outputFormat: TemporalFixtureRenderer.colorFormat, colorProcessing: .linear)
        return try stage.encode(input: targets.color, configuration: configuration, commandBuffer: commandBuffer)
    }

    /// Draws `texture` over the whole drawable. Returns false when Metal
    /// could not create the encoder.
    private func encodePresentation(of texture: MTLTexture, pass: MTLRenderPassDescriptor,
                                    commandBuffer: MTLCommandBuffer) -> Bool {
        guard let encoder = commandBuffer.makeRenderCommandEncoder(descriptor: pass) else { return false }
        encoder.label = "Xenora temporal fixture presentation"
        encoder.setRenderPipelineState(presentPipeline)
        encoder.setFragmentTexture(texture, index: 0)
        encoder.setFragmentSamplerState(sampler, index: 0)
        encoder.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3)
        encoder.endEncoding()
        return true
    }

    private enum TimedWork { case wholeFrame, rendered, generated }

    private func commit(_ commandBuffer: MTLCommandBuffer, timing: TimedWork) {
        let epoch = timingEpoch
        commandBuffer.addCompletedHandler { [weak self] buffer in
            let milliseconds = (buffer.gpuEndTime - buffer.gpuStartTime) * 1000
            let completed = buffer.status == .completed
            Task { @MainActor in
                guard completed, let self, epoch == self.timingEpoch else { return }
                switch timing {
                case .wholeFrame, .rendered:
                    self.gpuTimes.append(milliseconds)
                    self.report.gpuTime = self.gpuTimes.summary
                case .generated:
                    self.generationTimes.append(milliseconds)
                    self.report.generationGPUTime = self.generationTimes.summary
                }
            }
        }
        commandBuffer.commit()
    }

    /// Records the time from encoding a rendered frame to the system
    /// reporting it on screen. A drawable that was never shown reports a
    /// presented time of zero and is skipped.
    private func measureLatency(of drawable: CAMetalDrawable, renderedAt time: CFTimeInterval) {
        let epoch = timingEpoch
        drawable.addPresentedHandler { [weak self] presented in
            let presentedTime = presented.presentedTime
            Task { @MainActor in
                guard presentedTime > 0, let self, epoch == self.timingEpoch else { return }
                self.latencies.append((presentedTime - time) * 1000)
                self.report.renderedFrameLatency = self.latencies.summary
            }
        }
    }

    private func count(_ step: InterpolationPacer.Step, at time: CFTimeInterval, model: TemporalFixtureModel) {
        report.frameCounts.record(step)
        meter.record(step, at: time)
        report.frameRates = meter.rates(at: time)
        publishIfDue(model: model)
    }

    private func publishIfDue(model: TemporalFixtureModel) {
        let now = CACurrentMediaTime()
        guard now - lastPublished >= Self.reportInterval else { return }
        lastPublished = now
        model.publish(report)
    }

    static let presentShader = """
    #include <metal_stdlib>
    using namespace metal;

    struct PresentOut {
        float4 position [[position]];
        float2 uv;
    };

    vertex PresentOut fixture_present_vertex(uint vid [[vertex_id]]) {
        // One triangle that covers the view.
        float2 uv = float2((vid << 1) & 2, vid & 2);
        PresentOut out;
        out.position = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
        out.uv = uv;
        return out;
    }

    fragment float4 fixture_present_fragment(PresentOut in [[stage_in]],
                                             texture2d<float> source [[texture(0)]],
                                             sampler linear [[sampler(0)]]) {
        return float4(source.sample(linear, in.uv).rgb, 1.0);
    }
    """
}

struct TemporalFixtureSurface: NSViewRepresentable {
    let model: TemporalFixtureModel
    let capabilities: GraphicsCapabilities?
    let onError: (String) -> Void

    func makeCoordinator() -> Coordinator { Coordinator(model: model) }

    func makeNSView(context: Context) -> MTKView {
        let view = MTKView(frame: .zero, device: MTLCreateSystemDefaultDevice())
        view.colorPixelFormat = TemporalFixturePresenter.drawableFormat
        view.framebufferOnly = true
        view.preferredFramesPerSecond = 60
        view.autoResizeDrawable = true
        view.clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 1)
        guard let device = view.device else {
            onError(TemporalFixtureViewError.noMetalDevice.errorDescription ?? "")
            view.isPaused = true
            return view
        }
        do {
            context.coordinator.presenter = try TemporalFixturePresenter(device: device, capabilities: capabilities)
            view.delegate = context.coordinator
        } catch {
            onError((error as? LocalizedError)?.errorDescription ?? error.localizedDescription)
            view.isPaused = true
        }
        return view
    }

    func updateNSView(_ view: MTKView, context: Context) {}

    @MainActor
    final class Coordinator: NSObject, MTKViewDelegate {
        let model: TemporalFixtureModel
        var presenter: TemporalFixturePresenter?

        init(model: TemporalFixtureModel) { self.model = model }

        func mtkView(_ view: MTKView, drawableSizeWillChange size: CGSize) {}

        func draw(in view: MTKView) {
            presenter?.draw(in: view, model: model)
        }
    }
}

struct TemporalFixtureView: View {
    static let windowID = TemporalFixtureModel.windowID

    let capabilities: GraphicsCapabilities?
    @ViewState private var model = TemporalFixtureModel()
    @ViewState private var surfaceError: String?

    var body: some View {
        VStack(spacing: 0) {
            controls
            Divider()
            if let surfaceError {
                ContentUnavailableView("The fixture cannot run", systemImage: "exclamationmark.triangle",
                                       description: Text(surfaceError))
            } else {
                if model.comparison { comparisonLabels }
                TemporalFixtureSurface(model: model, capabilities: capabilities) { surfaceError = $0 }
            }
            Divider()
            TemporalFixtureStatus(report: model.report, temporal: capabilities?.temporalScaling)
        }
        .frame(minWidth: 480, minHeight: 360)
    }

    private var comparisonLabels: some View {
        let plan = model.report.comparing ? model.report.plan : nil
        let applied = plan.map {
            $0.path == .conventional ? "Bilinear \($0.input) → \($0.output)" : $0.summary
        }
        return HStack(spacing: 0) {
            Text(verbatim: plan.map { "Raw input \($0.input) (nearest)" } ?? "Raw input (nearest)")
                .frame(maxWidth: .infinity)
            Text(verbatim: applied.map { "Applied: \($0)" } ?? "Applied scaling")
                .frame(maxWidth: .infinity)
        }
        .font(.caption.monospacedDigit())
        .padding(.vertical, 6)
    }

    private var controls: some View {
        @Bindable var model = model
        return HStack(spacing: 16) {
            Picker("Scaling", selection: $model.mode) {
                ForEach(TemporalFixtureModel.modes) { mode in
                    Text(mode == .off ? "Bilinear" : mode.title).tag(mode)
                }
            }
            .fixedSize()
            Picker("Quality", selection: $model.quality) {
                ForEach(UpscalingQuality.allCases) { quality in
                    Text(String(format: "%@ (%.1f×)", quality.title, quality.outputToRenderRatio)).tag(quality)
                }
            }
            .fixedSize()
            Toggle("Pause motion", isOn: $model.paused)
            Toggle("Frame interpolation", isOn: $model.interpolation)
                .disabled(model.report.interpolationAvailability?.isAvailable != true)
                .help(model.report.interpolationAvailability?.reason
                    ?? "Present a MetalFX-generated frame between each pair of rendered frames.")
            Toggle("Compare scaling", isOn: $model.comparison)
                .help("Show the same authored frame's raw color (nearest) beside its applied scaling result.")
            Button("Camera Cut") { model.requestCut() }
                .help("Switch scenes and reset temporal and interpolation history.")
            Spacer()
        }
        .padding(10)
    }
}

private struct TemporalFixtureStatus: View {
    let report: TemporalFixtureReport
    let temporal: FeatureAvailability?

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            if let plan = report.plan {
                Text(plan.summary).font(.callout.monospacedDigit())
                if let note = plan.note {
                    Text(note).font(.caption).foregroundStyle(.secondary)
                }
            }
            HStack(spacing: 16) {
                Text("History resets: \(report.historyResets)")
                if !report.lastResetReasons.isEmpty {
                    Text("Last: " + report.lastResetReasons.map(\.title).joined(separator: ", "))
                }
                Text("Scalers created: \(report.scalerCreations)")
                if let gpu = report.gpuTime {
                    Text(String(format: report.interpolating
                                ? "Rendered-frame GPU time: median %.2f ms, p95 %.2f ms"
                                : "GPU frame time: median %.2f ms, p95 %.2f ms",
                                gpu.medianMilliseconds, gpu.p95Milliseconds))
                }
            }
            .font(.caption.monospacedDigit())
            HStack(spacing: 16) {
                if let rates = report.frameRates {
                    Text(String(format: "Presented %.0f fps = rendered %.0f + generated %.0f",
                                rates.presented, rates.rendered, rates.generated))
                }
                Text("Frames: \(report.frameCounts.rendered) rendered, \(report.frameCounts.generated) generated, \(report.frameCounts.presented) presented")
                if let latency = report.renderedFrameLatency {
                    Text(String(format: "Rendered-frame latency: median %.1f ms, p95 %.1f ms",
                                latency.medianMilliseconds, latency.p95Milliseconds))
                        .help("From encoding a rendered frame to the system reporting it on screen. Generated frames are not included.")
                }
                if report.interpolating {
                    if let gpu = report.generationGPUTime {
                        Text(String(format: "Generated-frame GPU time: median %.2f ms, p95 %.2f ms",
                                    gpu.medianMilliseconds, gpu.p95Milliseconds))
                    }
                    Text("Interpolation resets: \(report.interpolationResets)")
                    Text(String(format: "Interpolation textures: %.1f MiB", Double(report.interpolationBytes) / 1_048_576))
                        .help("The interpolator's output and two output-resolution history frames. MetalFX does not report its internal memory.")
                }
            }
            .font(.caption.monospacedDigit())
            if let reason = temporal?.reason {
                Text(reason).font(.caption).foregroundStyle(.orange)
            }
            if let reason = report.interpolationAvailability?.reason {
                Text(reason).font(.caption).foregroundStyle(.orange)
            }
            if let error = report.error {
                Text(error).font(.caption).foregroundStyle(.red)
            }
            if let error = report.interpolationError {
                Text(error).font(.caption).foregroundStyle(.red)
            }
            Text("Xenora's own animated test scene with real depth and motion vectors. Scaling here lowers the render resolution Xenora chooses, and generated frames are presentation only: the scene advances on rendered frames. It is not guest content.")
                .font(.caption2).foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(10)
    }
}
