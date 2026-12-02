// SPDX-License-Identifier: GPL-3.0-or-later
//
// The MetalFX Temporal Fixture window: the authored scene from
// `TemporalFixtureRenderer.swift`, rendered at a reduced resolution and
// enlarged to the window with conventional, MetalFX spatial or MetalFX
// temporal scaling.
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
    /// History resets so far, and the reasons for the latest one.
    var historyResets = 0
    var lastResetReasons: [TemporalHistoryReset] = []
    var scalerCreations = 0
    /// GPU time of whole frames (scene, scaling and presentation).
    var gpuTime: FrameTimingSummary?
    var error: String?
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
    case presentPipeline(String)

    var errorDescription: String? {
        switch self {
        case .noMetalDevice: "This Mac has no Metal device."
        case .noCommandQueue: "Metal could not create a command queue."
        case .presentPipeline(let detail): "The fixture's presentation pipeline could not be built: \(detail)"
        }
    }
}

/// Draws the fixture into an `MTKView`. Main-thread only, like `MTKView`.
@MainActor
final class TemporalFixturePresenter {
    static let drawableFormat = MTLPixelFormat.bgra8Unorm_srgb
    static let reportInterval: CFTimeInterval = 0.25

    private let device: MTLDevice
    private let queue: MTLCommandQueue
    private let capabilities: GraphicsCapabilities?
    private let renderer: TemporalFixtureRenderer
    private let presentPipeline: MTLRenderPipelineState
    private let sampler: MTLSamplerState
    private var temporalStage: MetalFXTemporalStage?
    private var spatialStage: MetalFXSpatialStage?
    private var targets: TemporalFixtureTargets?
    private var previousFrame: TemporalFixtureFrame?
    private var lastPath: PresentationScalingPlan.Path?
    private var sceneIndex = 0
    private var jitterIndex = 0
    private var variant = TemporalFixtureScene.Variant.first
    private var report = TemporalFixtureReport()
    private var gpuTimes = FrameTimingHistory(capacity: 120)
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
    }

    func draw(in view: MTKView, model: TemporalFixtureModel) {
        let output = PixelSize(width: Int(view.drawableSize.width), height: Int(view.drawableSize.height))
        guard !output.isEmpty,
              let render = UpscalingQuality.renderSize(forOutput: output, ratio: model.quality.outputToRenderRatio),
              let drawable = view.currentDrawable,
              let pass = view.currentRenderPassDescriptor,
              let commandBuffer = queue.makeCommandBuffer() else { return }
        commandBuffer.label = "Xenora temporal fixture"

        var plan = PresentationScalingPlan.resolve(
            requested: model.mode, input: render, output: output, capabilities: capabilities,
            temporalInputs: true, liveResize: view.inLiveResize, workload: .reducedRenderResolution)
        if lastPath == .metalFXTemporal, plan.path != .metalFXTemporal {
            temporalStage?.invalidateHistory(.scalingModeChanged)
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
        do {
            if targets?.size != render {
                // MetalFX needs only shader reads on its inputs on the GPUs
                // tested; the stage checks the scaler's actual requirement.
                targets = try renderer.makeTargets(size: render)
            }
            guard let targets else { return }
            try renderer.encode(frame, previous: previousFrame, jitter: jitter, into: targets, commandBuffer: commandBuffer)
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

        guard let source, let encoder = commandBuffer.makeRenderCommandEncoder(descriptor: pass) else { return }
        encoder.label = "Xenora temporal fixture presentation"
        encoder.setRenderPipelineState(presentPipeline)
        encoder.setFragmentTexture(source, index: 0)
        encoder.setFragmentSamplerState(sampler, index: 0)
        encoder.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3)
        encoder.endEncoding()
        commandBuffer.present(drawable)
        commandBuffer.addCompletedHandler { [weak self] buffer in
            let milliseconds = (buffer.gpuEndTime - buffer.gpuStartTime) * 1000
            let completed = buffer.status == .completed
            Task { @MainActor in
                guard completed else { return }
                self?.recordGPUTime(milliseconds, model: model)
            }
        }
        commandBuffer.commit()

        previousFrame = frame
        jitterIndex += 1
        if !model.paused { sceneIndex += 1 }
        report.plan = plan
        report.scalerCreations = (temporalStage?.scalerCreations ?? 0) + (spatialStage?.scalerCreations ?? 0)
        publishIfDue(model: model)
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

    private func recordGPUTime(_ milliseconds: Double, model: TemporalFixtureModel) {
        gpuTimes.append(milliseconds)
        report.gpuTime = gpuTimes.summary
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
    @State private var model = TemporalFixtureModel()
    @State private var surfaceError: String?

    var body: some View {
        VStack(spacing: 0) {
            controls
            Divider()
            if let surfaceError {
                ContentUnavailableView("The fixture cannot run", systemImage: "exclamationmark.triangle",
                                       description: Text(surfaceError))
            } else {
                TemporalFixtureSurface(model: model, capabilities: capabilities) { surfaceError = $0 }
            }
            Divider()
            TemporalFixtureStatus(report: model.report, temporal: capabilities?.temporalScaling)
        }
        .frame(minWidth: 480, minHeight: 360)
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
            Button("Camera Cut") { model.requestCut() }
                .help("Switch scenes and reset temporal history.")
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
                    Text(String(format: "GPU frame time: median %.2f ms, p95 %.2f ms", gpu.medianMilliseconds, gpu.p95Milliseconds))
                }
            }
            .font(.caption.monospacedDigit())
            if let reason = temporal?.reason {
                Text(reason).font(.caption).foregroundStyle(.orange)
            }
            if let error = report.error {
                Text(error).font(.caption).foregroundStyle(.red)
            }
            Text("Xenora's own animated test scene with real depth and motion vectors. Scaling here lowers the render resolution Xenora chooses; it is not guest content.")
                .font(.caption2).foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(10)
    }
}
