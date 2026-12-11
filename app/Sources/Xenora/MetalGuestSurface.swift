// SPDX-License-Identifier: GPL-3.0-or-later
//
// Native Metal presentation of the latest genuine guest frame.
//
// Frames are uploaded into a bounded ring of shared `rgba8Unorm` textures
// (`GuestFrameUploadRing`), never into a texture that submitted GPU work still
// samples. The newest frame replaces one still waiting to be uploaded. The
// surface performs no color conversion beyond the pixel format's own
// normalization, and memory use is bounded for a given guest resolution.
//
// Optional MetalFX spatial upscaling enlarges that texture to the on-screen
// size before the final draw. It is presentation-only: the guest still renders
// at the resolution it chose. See `PresentationScalingPlan`.
//
// MetalFX temporal upscaling runs here only when the renderer supplies depth,
// motion vectors and jitter with the frame (`GuestTemporalFrameInputs`); the
// live guest stream carries color only, so temporal mode falls back to spatial
// scaling with a visible note and a logged reason, never a guessed input.

import AppKit
import Metal
import MetalKit
import SwiftUI
import os.log

private let guestSurfaceShader = """
#include <metal_stdlib>
using namespace metal;

struct GuestVertexOut {
    float4 position [[position]];
    float2 uv;
};

vertex GuestVertexOut guest_vertex(uint vid [[vertex_id]]) {
    const float2 positions[4] = {
        float2(-1.0, -1.0), float2(1.0, -1.0),
        float2(-1.0,  1.0), float2(1.0,  1.0)
    };
    const float2 uvs[4] = {
        float2(0.0, 1.0), float2(1.0, 1.0),
        float2(0.0, 0.0), float2(1.0, 0.0)
    };
    GuestVertexOut out;
    out.position = float4(positions[vid], 0.0, 1.0);
    out.uv = uvs[vid];
    return out;
}

fragment float4 guest_fragment(
    GuestVertexOut in [[stage_in]],
    texture2d<float> frame [[texture(0)]],
    sampler linear [[sampler(0)]]
) {
    return frame.sample(linear, in.uv);
}
"""

/// How the guest frame is fitted to the session window.
enum GuestAspectMode: String, CaseIterable, Identifiable, Sendable {
    case preserve
    case stretch

    var id: String { rawValue }
    var title: String {
        switch self {
        case .preserve: "Preserve aspect"
        case .stretch: "Stretch to window"
        }
    }
}

/// What one presentation did, reported to the window.
struct GuestPresentationReport: Equatable, Sendable {
    /// The scaling plan of the latest presentation; `nil` before the first.
    var plan: PresentationScalingPlan?
    /// GPU time of the whole presentation command buffer (MetalFX, when used,
    /// plus the final draw), from Metal's `gpuStartTime` and `gpuEndTime`.
    /// `nil` when the command buffer did not complete successfully.
    var gpuMilliseconds: Double?
    /// Bytes allocated for the MetalFX output texture; zero when unused.
    var metalFXOutputBytes: Int
    var transport = GuestFrameTransportStatistics()
}

/// Depth, motion-vector and jitter inputs for MetalFX temporal upscaling of
/// one guest frame, supplied by a renderer that produces them (temporal
/// contract version 1 in `TemporalFrameInputs.swift`). The live guest
/// presentation stream carries color only, so the guest surface leaves this
/// `nil` and temporal mode falls back to spatial scaling with a visible note;
/// Xenora's authored temporal fixture supplies real inputs of its own.
/// Xenora never derives depth or motion vectors from color.
struct GuestTemporalFrameInputs {
    var depth: MTLTexture
    var motion: MTLTexture
    /// Where the renderer sampled color, in render pixels. MetalFX takes the
    /// opposite offset and `MetalFXTemporalStage` converts. Zero is the
    /// unjittered sample position.
    var jitter: SIMD2<Float> = .zero
    /// Multiplies stored motion values to give render pixels.
    var motionVectorScale: SIMD2<Float> = SIMD2(1, 1)
    var depthReversed = false
    var cameraCut = false
    var sessionID: UInt64 = 0
    var renderTargetGeneration: UInt64 = 0
}

@MainActor
final class GuestSurfaceRenderer {
    private let device: MTLDevice
    private let queue: MTLCommandQueue
    private let pipeline: MTLRenderPipelineState
    private let sampler: MTLSamplerState
    private let capabilities: GraphicsCapabilities
    private let ring: GuestFrameUploadRing
    /// The newest frame not yet uploaded, and when the renderer received it.
    private var pending: (frame: LiveGuestFrame, receivedAt: CFTimeInterval)?
    private var lastAccepted: LiveGuestFrame.Identity?
    private var statistics = GuestFrameTransportStatistics()
    private var latency = FrameTimingHistory(capacity: GuestSurfaceRenderer.latencySamples)
    /// When the frame uploaded by the latest encode was received; `nil` when
    /// that encode drew an earlier frame again.
    private var encodedFrameReceivedAt: CFTimeInterval?
    private var spatialStage: MetalFXSpatialStage?
    /// The last configuration MetalFX refused and why, so a refusal is not
    /// retried on every draw. Cleared when the sizes change.
    private var refusedSpatial: (configuration: MetalFXSpatialConfiguration, reason: String)?
    private var temporalStage: MetalFXTemporalStage?
    /// The last temporal render/output sizes MetalFX refused and why, mirroring
    /// `refusedSpatial`, so a refusal is not retried on every draw.
    private var refusedTemporal: (render: PixelSize, output: PixelSize, reason: String)?
    /// The last temporal fallback reason sent to the log, so a continuing
    /// fallback is logged once rather than on every draw.
    private var lastLoggedTemporalFallback: String?
    private var latestReport: GuestPresentationReport?
    private var lastDelivered: GuestPresentationReport?
    private var lastDeliveryTime = ContinuousClock.now
    private var trailingDelivery: Task<Void, Never>?

    /// Display-latency samples kept for the summary.
    static let latencySamples = 120
    static let reportInterval = Duration.milliseconds(250)
    private static let metalFXLog = OSLog(subsystem: "org.xenora.app", category: "MetalFX")

    /// The user's upscaling choice for subsequent draws.
    var scaling = UpscalingMode.off
    /// Depth, motion-vector and jitter inputs for temporal scaling, when the
    /// renderer supplies them; `nil` for the color-only guest stream.
    var temporalInputs: GuestTemporalFrameInputs?
    /// How the guest frame is fitted to the drawable.
    var aspectMode = GuestAspectMode.preserve
    /// Receives presentation reports on the main actor: at once when the plan
    /// changes, otherwise at most every `reportInterval`, with a trailing
    /// report so the latest numbers always arrive.
    var onReport: ((GuestPresentationReport) -> Void)?
    /// Asks the view to draw again, for a frame that waited for a free texture.
    var onNeedsDisplay: (() -> Void)?

    init(device: MTLDevice, capabilities: GraphicsCapabilities? = nil) throws {
        guard let queue = device.makeCommandQueue() else {
            throw MetalGuestSurfaceError.noCommandQueue
        }
        let library = try device.makeLibrary(source: guestSurfaceShader, options: nil)
        guard let vertex = library.makeFunction(name: "guest_vertex"),
              let fragment = library.makeFunction(name: "guest_fragment") else {
            throw MetalGuestSurfaceError.missingShaderFunction
        }
        let descriptor = MTLRenderPipelineDescriptor()
        descriptor.vertexFunction = vertex
        descriptor.fragmentFunction = fragment
        descriptor.colorAttachments[0].pixelFormat = .bgra8Unorm
        self.pipeline = try device.makeRenderPipelineState(descriptor: descriptor)

        let samplerDescriptor = MTLSamplerDescriptor()
        samplerDescriptor.minFilter = .linear
        samplerDescriptor.magFilter = .linear
        samplerDescriptor.sAddressMode = .clampToEdge
        samplerDescriptor.tAddressMode = .clampToEdge
        guard let sampler = device.makeSamplerState(descriptor: samplerDescriptor) else {
            throw MetalGuestSurfaceError.noSampler
        }
        self.sampler = sampler
        self.queue = queue
        self.device = device
        self.capabilities = capabilities ?? GraphicsCapabilities.probe(device: device)
        self.ring = GuestFrameUploadRing(device: device)
    }

    /// Accepts a frame from the session and returns whether the view should
    /// draw. The frame is uploaded at the next draw, so a newer frame that
    /// arrives first replaces it. A frame already accepted is ignored.
    @discardableResult
    func update(frame: LiveGuestFrame) -> Bool {
        let identity = frame.identity
        guard identity != lastAccepted else { return false }
        lastAccepted = identity
        statistics.received += 1
        do throws(GuestFrameError) {
            try frame.validateForUpload()
        } catch {
            statistics.rejected += 1
            statistics.lastRejection = error.errorDescription
            publishSoon()
            return false
        }
        if pending != nil { statistics.superseded += 1 }
        pending = (frame, CACurrentMediaTime())
        return true
    }

    /// Clears frame counts and display timing, for a new session.
    func resetStatistics() {
        statistics = GuestFrameTransportStatistics()
        latency = FrameTimingHistory(capacity: Self.latencySamples)
        publishSoon()
    }

    /// Frame counts, display timing and upload memory so far.
    var transport: GuestFrameTransportStatistics {
        var snapshot = statistics
        snapshot.displayLatency = latency.summary
        snapshot.uploadTextureBytes = ring.allocatedBytes
        return snapshot
    }

    /// Whether a received frame is still waiting for a free upload texture.
    var hasPendingFrame: Bool { pending != nil }
    /// Upload textures allocated so far.
    var uploadTextureAllocations: Int { ring.textureAllocations }

    func draw(in view: MTKView) {
        guard let drawable = view.currentDrawable,
              let descriptor = view.currentRenderPassDescriptor,
              let command = queue.makeCommandBuffer() else {
            return
        }
        let drawableSize = view.drawableSize
        let plan = encodePresentation(
            into: descriptor,
            target: PixelSize(width: Int(drawableSize.width), height: Int(drawableSize.height)),
            commandBuffer: command,
            liveResize: view.inLiveResize
        )
        if let receivedAt = encodedFrameReceivedAt {
            // `presentedTime` is host time in seconds, the same timebase as
            // `CACurrentMediaTime`, or zero when the drawable was never shown.
            drawable.addPresentedHandler { [weak self] presented in
                PerformanceSignposts.event("Drawable presentation")
                let presentedAt = presented.presentedTime
                Task { @MainActor [weak self] in
                    self?.recordPresentation(receivedAt: receivedAt, presentedAt: presentedAt)
                }
            }
        }
        let completionSignpost = PerformanceSignposts.identifier()
        PerformanceSignposts.begin("GPU completion", id: completionSignpost)
        command.addCompletedHandler { _ in
            PerformanceSignposts.end("GPU completion", id: completionSignpost)
        }
        command.present(drawable)
        if let plan { report(plan, when: command) }
        if pending != nil {
            // Every other upload texture was still in use. Draw again once
            // this command buffer, the newest user of the ring, completes.
            command.addCompletedHandler { [weak self] _ in
                Task { @MainActor [weak self] in self?.onNeedsDisplay?() }
            }
        }
        command.commit()
    }

    /// Encodes the current frame into `renderPass`, aspect-fitted to `target`
    /// and scaled as `scaling` asks. Returns the plan that ran, or `nil` when
    /// there is no frame yet. MetalFX work is encoded before the render pass,
    /// as MetalFX requires no other encoder to be open.
    @discardableResult
    func encodePresentation(
        into renderPass: MTLRenderPassDescriptor,
        target: PixelSize,
        commandBuffer: MTLCommandBuffer,
        liveResize: Bool
    ) -> PresentationScalingPlan? {
        let encodingSignpost = PerformanceSignposts.identifier()
        PerformanceSignposts.begin("Command encoding", id: encodingSignpost)
        defer { PerformanceSignposts.end("Command encoding", id: encodingSignpost) }
        encodedFrameReceivedAt = nil
        if let waiting = pending {
            do throws(GuestFrameError) {
                if try ring.upload(waiting.frame) {
                    pending = nil
                    statistics.shown += 1
                    encodedFrameReceivedAt = waiting.receivedAt
                } else {
                    statistics.waitsForFreeTexture += 1
                }
            } catch {
                // `update(frame:)` validated the frame; keep a failure visible anyway.
                pending = nil
                statistics.rejected += 1
                statistics.lastRejection = error.errorDescription
            }
        }
        var plan: PresentationScalingPlan?
        var source: MTLTexture?
        var viewport: MTLViewport?
        if let texture = ring.currentTexture, let input = ring.currentSize {
            // Conservatively mark the texture as read by this command buffer
            // before anything is encoded; the caller must commit it.
            ring.markCurrentUsed(by: commandBuffer)
            let fit = Self.presentationFrame(content: input, into: target, mode: aspectMode)
            var resolved = PresentationScalingPlan.resolve(
                requested: scaling,
                input: input,
                output: fit.size,
                capabilities: capabilities,
                temporalInputs: temporalInputs != nil,
                liveResize: liveResize
            )
            let spatialConfiguration = MetalFXSpatialConfiguration(input: input, output: fit.size)
            if resolved.path == .metalFXTemporal, let refused = refusedTemporal,
               refused.render == input, refused.output == fit.size {
                resolved = resolved.fallingBackToSpatial(because: refused.reason)
            } else if resolved.path == .metalFXTemporal, let inputs = temporalInputs {
                do throws(MetalFXTemporalError) {
                    let stage: MetalFXTemporalStage
                    if let existing = temporalStage {
                        stage = existing
                    } else {
                        stage = try MetalFXTemporalStage(device: device)
                        temporalStage = stage
                    }
                    let metalFXSignpost = PerformanceSignposts.identifier()
                    PerformanceSignposts.begin("MetalFX execution", id: metalFXSignpost)
                    defer { PerformanceSignposts.end("MetalFX execution", id: metalFXSignpost) }
                    // Input is the guest frame size and output is the
                    // aspect-fitted drawable rectangle, exactly as for spatial
                    // scaling; there is no fixed scale factor. The stage
                    // checks the resulting ratio against the range MetalFX
                    // reports for this device before encoding.
                    let metadata = TemporalFrameMetadata(
                        renderSize: input,
                        outputSize: fit.size,
                        jitter: inputs.jitter,
                        motionVectorScale: inputs.motionVectorScale,
                        depthReversed: inputs.depthReversed,
                        cameraCut: inputs.cameraCut,
                        sessionID: inputs.sessionID,
                        renderTargetGeneration: inputs.renderTargetGeneration
                    )
                    let result = try stage.encode(
                        color: texture,
                        depth: inputs.depth,
                        motion: inputs.motion,
                        metadata: metadata,
                        commandBuffer: commandBuffer
                    )
                    refusedTemporal = nil
                    source = result.output
                    // The output matches the viewport pixel for pixel.
                    viewport = MTLViewport(
                        originX: Double(fit.x), originY: Double(fit.y),
                        width: Double(fit.size.width), height: Double(fit.size.height),
                        znear: 0, zfar: 1
                    )
                } catch {
                    let reason = error.errorDescription ?? "MetalFX temporal scaling failed."
                    refusedTemporal = (input, fit.size, reason)
                    // Degrade to spatial for this frame; the spatial block
                    // below runs now and itself falls back to conventional
                    // if it also fails.
                    resolved = resolved.fallingBackToSpatial(because: reason)
                }
            }
            if resolved.path == .metalFXSpatial, let refused = refusedSpatial,
               refused.configuration == spatialConfiguration {
                resolved = resolved.fallingBack(because: refused.reason)
            } else if resolved.path == .metalFXSpatial {
                do throws(MetalFXStageError) {
                    let stage: MetalFXSpatialStage
                    if let existing = spatialStage {
                        stage = existing
                    } else {
                        stage = try MetalFXSpatialStage(device: device)
                        spatialStage = stage
                    }
                    let metalFXSignpost = PerformanceSignposts.identifier()
                    PerformanceSignposts.begin("MetalFX execution", id: metalFXSignpost)
                    defer { PerformanceSignposts.end("MetalFX execution", id: metalFXSignpost) }
                    source = try stage.encode(
                        input: texture,
                        configuration: spatialConfiguration,
                        commandBuffer: commandBuffer
                    )
                    refusedSpatial = nil
                    // The output matches the viewport pixel for pixel.
                    viewport = MTLViewport(
                        originX: Double(fit.x), originY: Double(fit.y),
                        width: Double(fit.size.width), height: Double(fit.size.height),
                        znear: 0, zfar: 1
                    )
                } catch {
                    let reason = error.errorDescription ?? "MetalFX failed."
                    refusedSpatial = (spatialConfiguration, reason)
                    resolved = resolved.fallingBack(because: reason)
                }
            }
            // MetalFX stages are retained across frames and mode switches:
            // scaler creation is expensive, so stages are released only
            // when this renderer (and its device) goes away, never per frame.
            if scaling == .metalFXTemporal, resolved.path != .metalFXTemporal,
               let reason = resolved.note, reason != lastLoggedTemporalFallback {
                // The window shows this reason too; log it once per distinct
                // reason instead of on every draw.
                lastLoggedTemporalFallback = reason
                os_log("MetalFX temporal upscaling fell back: %{public}@",
                       log: Self.metalFXLog, type: .error, reason)
            } else if scaling == .metalFXTemporal {
                lastLoggedTemporalFallback = nil
            }
            if resolved.path == .conventional {
                source = texture
                viewport = Self.aspectFit(content: (input.width, input.height), into: (target.width, target.height))
            }
            plan = resolved
        }
        guard let encoder = commandBuffer.makeRenderCommandEncoder(descriptor: renderPass) else {
            return plan
        }
        if let source, let viewport {
            encoder.setViewport(viewport)
            encoder.setRenderPipelineState(pipeline)
            encoder.setFragmentTexture(source, index: 0)
            encoder.setFragmentSamplerState(sampler, index: 0)
            encoder.drawPrimitives(type: .triangleStrip, vertexStart: 0, vertexCount: 4)
        }
        encoder.endEncoding()
        return plan
    }

    /// Bytes currently allocated for MetalFX output; zero when unused.
    var metalFXOutputBytes: Int {
        (spatialStage?.outputTextureBytes ?? 0) + (temporalStage?.outputTextureBytes ?? 0)
    }
    /// MetalFX scalers created by this renderer so far.
    var metalFXScalerCreations: Int {
        (spatialStage?.scalerCreations ?? 0) + (temporalStage?.scalerCreations ?? 0)
    }

    private func report(_ plan: PresentationScalingPlan, when command: MTLCommandBuffer) {
        let bytes = metalFXOutputBytes
        command.addCompletedHandler { [weak self] buffer in
            let gpu: Double? = buffer.status == .completed && buffer.gpuEndTime > buffer.gpuStartTime
                ? (buffer.gpuEndTime - buffer.gpuStartTime) * 1000
                : nil
            Task { @MainActor [weak self] in
                self?.latestReport = GuestPresentationReport(
                    plan: plan, gpuMilliseconds: gpu, metalFXOutputBytes: bytes)
                self?.publish()
            }
        }
    }

    private func recordPresentation(receivedAt: CFTimeInterval, presentedAt: CFTimeInterval) {
        if presentedAt > 0 {
            latency.append((presentedAt - receivedAt) * 1000)
        } else {
            statistics.presentationsNotDisplayed += 1
        }
        publish()
    }

    /// Publishes on the next main-actor turn. SwiftUI calls `update(frame:)`
    /// and `resetStatistics()` while it updates views, when the window's
    /// state must not change.
    private func publishSoon() {
        Task { @MainActor [weak self] in self?.publish() }
    }

    /// Sends the latest report with current frame statistics.
    private func publish() {
        var report = latestReport ?? GuestPresentationReport(plan: nil, gpuMilliseconds: nil, metalFXOutputBytes: 0)
        report.transport = transport
        let now = ContinuousClock.now
        if report.plan != lastDelivered?.plan || now - lastDeliveryTime >= Self.reportInterval {
            trailingDelivery?.cancel()
            trailingDelivery = nil
            lastDelivered = report
            lastDeliveryTime = now
            onReport?(report)
        } else if trailingDelivery == nil {
            let delay = Self.reportInterval - (now - lastDeliveryTime)
            trailingDelivery = Task { @MainActor [weak self] in
                try? await Task.sleep(for: delay)
                guard !Task.isCancelled, let self else { return }
                self.trailingDelivery = nil
                self.publish()
            }
        }
    }

    /// A centered viewport that preserves the guest's pixel aspect ratio.
    nonisolated static func aspectFit(
        content: (width: Int, height: Int), into target: (width: Int, height: Int)
    ) -> MTLViewport {
        guard content.width > 0, content.height > 0,
              target.width > 0, target.height > 0 else {
            return MTLViewport(originX: 0, originY: 0,
                               width: Double(target.width), height: Double(target.height),
                               znear: 0, zfar: 1)
        }
        let scale = min(
            Double(target.width) / Double(content.width),
            Double(target.height) / Double(content.height)
        )
        let width = Double(content.width) * scale
        let height = Double(content.height) * scale
        return MTLViewport(
            originX: (Double(target.width) - width) / 2,
            originY: (Double(target.height) - height) / 2,
            width: width,
            height: height,
            znear: 0,
            zfar: 1
        )
    }

    /// The destination rectangle for the requested aspect behavior. Preserve
    /// uses the centered aspect fit; stretch deliberately uses the whole
    /// drawable and therefore may distort the guest image, as its label says.
    nonisolated static func presentationFrame(
        content: PixelSize, into target: PixelSize, mode: GuestAspectMode
    ) -> (x: Int, y: Int, size: PixelSize) {
        switch mode {
        case .preserve:
            aspectFitPixels(content: content, into: target)
        case .stretch:
            (0, 0, target)
        }
    }

    /// The same centered fit in whole pixels, for an output texture that must
    /// cover its viewport exactly. Each side is at least one pixel.
    nonisolated static func aspectFitPixels(
        content: PixelSize, into target: PixelSize
    ) -> (x: Int, y: Int, size: PixelSize) {
        guard !content.isEmpty, !target.isEmpty else {
            return (0, 0, PixelSize(width: 0, height: 0))
        }
        let scale = min(
            Double(target.width) / Double(content.width),
            Double(target.height) / Double(content.height)
        )
        let width = min(target.width, max(1, Int((Double(content.width) * scale).rounded())))
        let height = min(target.height, max(1, Int((Double(content.height) * scale).rounded())))
        return ((target.width - width) / 2, (target.height - height) / 2, PixelSize(width: width, height: height))
    }
}

enum MetalGuestSurfaceError: LocalizedError {
    case noMetalDevice
    case noCommandQueue
    case missingShaderFunction
    case noSampler

    var errorDescription: String? {
        switch self {
        case .noMetalDevice: "No Metal device is available."
        case .noCommandQueue: "Could not create a Metal command queue."
        case .missingShaderFunction: "The guest presentation shader is incomplete."
        case .noSampler: "Could not create the guest presentation sampler."
        }
    }
}

// MARK: - Input view

/// An `MTKView` that forwards keyboard, mouse, and pointer input to the session.
final class GuestMetalView: MTKView {
    var onButton: ((UInt32, Bool) -> Void)?
    var onPointer: ((Double, Double) -> Void)?
    var onRendererError: ((String) -> Void)?

    private var tracking: NSTrackingArea?

    override var acceptsFirstResponder: Bool { true }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        window?.makeFirstResponder(self)
    }

    override func viewDidEndLiveResize() {
        super.viewDidEndLiveResize()
        // Live resizing presents with conventional filtering; redraw once at
        // the final size so the chosen upscaling path resumes.
        setNeedsDisplay(bounds)
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        if let tracking { removeTrackingArea(tracking) }
        let area = NSTrackingArea(
            rect: bounds,
            options: [.activeInKeyWindow, .mouseMoved, .mouseEnteredAndExited, .inVisibleRect],
            owner: self,
            userInfo: nil
        )
        addTrackingArea(area)
        tracking = area
    }

    private func keyBit(for event: NSEvent) -> UInt32? {
        switch event.keyCode {
        case 123: LiveGuestInputState.left
        case 124: LiveGuestInputState.right
        case 125: LiveGuestInputState.down
        case 126: LiveGuestInputState.up
        case 0, 49: LiveGuestInputState.actionA   // A, Space
        case 1, 36: LiveGuestInputState.actionB   // S, Return
        default: nil
        }
    }

    override func keyDown(with event: NSEvent) {
        guard !event.isARepeat, let bit = keyBit(for: event) else {
            super.keyDown(with: event)
            return
        }
        onButton?(bit, true)
    }

    override func keyUp(with event: NSEvent) {
        guard let bit = keyBit(for: event) else {
            super.keyUp(with: event)
            return
        }
        onButton?(bit, false)
    }

    override func mouseDown(with event: NSEvent) {
        window?.makeFirstResponder(self)
        onButton?(LiveGuestInputState.primaryMouse, true)
        forwardPointer(event)
    }

    override func mouseUp(with event: NSEvent) {
        onButton?(LiveGuestInputState.primaryMouse, false)
        forwardPointer(event)
    }

    override func rightMouseDown(with event: NSEvent) {
        onButton?(LiveGuestInputState.secondaryMouse, true)
        forwardPointer(event)
    }

    override func rightMouseUp(with event: NSEvent) {
        onButton?(LiveGuestInputState.secondaryMouse, false)
        forwardPointer(event)
    }

    override func mouseMoved(with event: NSEvent) {
        forwardPointer(event)
    }

    private func forwardPointer(_ event: NSEvent) {
        let point = convert(event.locationInWindow, from: nil)
        guard bounds.width > 0, bounds.height > 0 else { return }
        onPointer?(Double(point.x / bounds.width), Double(1 - point.y / bounds.height))
    }
}

struct MetalGuestSurface: NSViewRepresentable {
    let frame: LiveGuestFrame?
    var scaling = UpscalingMode.off
    var aspectMode = GuestAspectMode.preserve
    /// Temporal inputs for the next draw, when the renderer supplies them;
    /// `nil` for the color-only guest stream.
    var temporalInputs: GuestTemporalFrameInputs?
    /// Changes when a new session starts, which clears frame statistics.
    var sessionGeneration = 0
    let onButton: (UInt32, Bool) -> Void
    let onPointer: (Double, Double) -> Void
    let onRendererError: (String) -> Void
    var onReport: (GuestPresentationReport) -> Void = { _ in }

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeNSView(context: Context) -> GuestMetalView {
        let view = GuestMetalView(frame: .zero, device: MTLCreateSystemDefaultDevice())
        view.colorPixelFormat = .bgra8Unorm
        view.framebufferOnly = true
        view.isPaused = true
        view.enableSetNeedsDisplay = true
        view.autoResizeDrawable = true
        view.clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 1)
        view.delegate = context.coordinator
        view.onButton = onButton
        view.onPointer = onPointer
        view.onRendererError = onRendererError
        context.coordinator.attach(view)
        context.coordinator.renderer?.scaling = scaling
        context.coordinator.renderer?.aspectMode = aspectMode
        context.coordinator.renderer?.temporalInputs = temporalInputs
        context.coordinator.renderer?.onReport = onReport
        context.coordinator.renderer?.onNeedsDisplay = { [weak view] in
            guard let view else { return }
            view.setNeedsDisplay(view.bounds)
        }
        context.coordinator.sessionGeneration = sessionGeneration
        return view
    }

    func updateNSView(_ view: GuestMetalView, context: Context) {
        view.onButton = onButton
        view.onPointer = onPointer
        view.onRendererError = onRendererError
        if let renderer = context.coordinator.renderer {
            renderer.onReport = onReport
            renderer.temporalInputs = temporalInputs
            if renderer.scaling != scaling {
                renderer.scaling = scaling
                view.setNeedsDisplay(view.bounds)
            }
            if renderer.aspectMode != aspectMode {
                renderer.aspectMode = aspectMode
                view.setNeedsDisplay(view.bounds)
            }
        }
        if context.coordinator.sessionGeneration != sessionGeneration {
            context.coordinator.sessionGeneration = sessionGeneration
            context.coordinator.renderer?.resetStatistics()
        }
        // SwiftUI calls this for every observable change, including the
        // statistics that update after each frame. The renderer ignores a
        // frame it has already accepted.
        if let frame, context.coordinator.renderer?.update(frame: frame) == true {
            view.setNeedsDisplay(view.bounds)
        }
    }

    @MainActor
    final class Coordinator: NSObject, MTKViewDelegate {
        var renderer: GuestSurfaceRenderer?
        var sessionGeneration = 0

        func attach(_ view: GuestMetalView) {
            guard let device = view.device else {
                view.onRendererError?(MetalGuestSurfaceError.noMetalDevice.errorDescription ?? "")
                return
            }
            do {
                renderer = try GuestSurfaceRenderer(device: device)
                view.delegate = self
            } catch {
                view.onRendererError?(error.localizedDescription)
            }
        }

        func mtkView(_ view: MTKView, drawableSizeWillChange size: CGSize) {
            view.setNeedsDisplay(view.bounds)
        }

        func draw(in view: MTKView) {
            renderer?.draw(in: view)
        }
    }
}
