// SPDX-License-Identifier: GPL-3.0-or-later
//
// Native Metal presentation of the latest genuine guest frame.
//
// The surface samples one shared `rgba8Unorm` texture that is reused across
// frames and only reallocated when the guest changes resolution. It performs no
// color conversion beyond the pixel format's own normalization and keeps no
// second frame, so memory use is fixed for a given guest resolution.
//
// Optional MetalFX spatial upscaling enlarges that texture to the on-screen
// size before the final draw. It is presentation-only: the guest still renders
// at the resolution it chose. See `PresentationScalingPlan`.

import AppKit
import Metal
import MetalKit
import SwiftUI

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

/// What one presentation did, reported to the window.
struct GuestPresentationReport: Equatable, Sendable {
    var plan: PresentationScalingPlan
    /// GPU time of the whole presentation command buffer (MetalFX, when used,
    /// plus the final draw), from Metal's `gpuStartTime` and `gpuEndTime`.
    /// `nil` when the command buffer did not complete successfully.
    var gpuMilliseconds: Double?
    /// Bytes allocated for the MetalFX output texture; zero when unused.
    var metalFXOutputBytes: Int
}

@MainActor
final class GuestSurfaceRenderer {
    private let device: MTLDevice
    private let queue: MTLCommandQueue
    private let pipeline: MTLRenderPipelineState
    private let sampler: MTLSamplerState
    private let capabilities: GraphicsCapabilities
    private var texture: MTLTexture?
    private var textureSize = (width: 0, height: 0)
    private var spatialStage: MetalFXSpatialStage?
    /// The last configuration MetalFX refused and why, so a refusal is not
    /// retried on every draw. Cleared when the sizes change.
    private var refusedSpatial: (configuration: MetalFXSpatialConfiguration, reason: String)?
    private var lastReport: GuestPresentationReport?
    private var lastReportTime = ContinuousClock.now

    /// The user's upscaling choice for subsequent draws.
    var scaling = UpscalingMode.off
    /// Receives presentation reports on the main actor: at once when the plan
    /// changes, otherwise at most four times a second.
    var onReport: ((GuestPresentationReport) -> Void)?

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
    }

    var frameSize: (width: Int, height: Int) { textureSize }

    /// Uploads one frame into the reused texture. Reallocates only on a
    /// resolution change.
    func update(frame: LiveGuestFrame) {
        if texture == nil || textureSize != (frame.width, frame.height) {
            let descriptor = MTLTextureDescriptor.texture2DDescriptor(
                pixelFormat: .rgba8Unorm,
                width: frame.width,
                height: frame.height,
                mipmapped: false
            )
            descriptor.usage = [.shaderRead]
            // Apple Silicon has unified memory, so the CPU writes directly into
            // the texture's backing store with no staging copy. Keep a managed
            // path for the theoretical non-unified device so the surface still
            // works rather than silently reading stale texels.
            descriptor.storageMode = device.hasUnifiedMemory ? .shared : .managed
            texture = device.makeTexture(descriptor: descriptor)
            textureSize = (frame.width, frame.height)
        }
        guard let texture else { return }
        frame.rgba.withUnsafeBytes { bytes in
            guard let base = bytes.baseAddress else { return }
            texture.replace(
                region: MTLRegion(
                    origin: MTLOrigin(x: 0, y: 0, z: 0),
                    size: MTLSize(width: frame.width, height: frame.height, depth: 1)
                ),
                mipmapLevel: 0,
                withBytes: base,
                bytesPerRow: frame.width * 4
            )
        }
    }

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
        command.present(drawable)
        if let plan { report(plan, when: command) }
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
        var plan: PresentationScalingPlan?
        var source: MTLTexture?
        var viewport: MTLViewport?
        if let texture {
            let input = PixelSize(width: textureSize.width, height: textureSize.height)
            let fit = Self.aspectFitPixels(content: input, into: target)
            var resolved = PresentationScalingPlan.resolve(
                requested: scaling,
                input: input,
                output: fit.size,
                capabilities: capabilities,
                liveResize: liveResize
            )
            let spatialConfiguration = MetalFXSpatialConfiguration(input: input, output: fit.size)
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
            if resolved.path == .conventional {
                // Hold MetalFX memory only while MetalFX is in use. Committed
                // command buffers keep their own references.
                spatialStage?.releaseResources()
                source = texture
                viewport = Self.aspectFit(content: textureSize, into: (target.width, target.height))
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
    var metalFXOutputBytes: Int { spatialStage?.outputTextureBytes ?? 0 }
    /// MetalFX scalers created by this renderer so far.
    var metalFXScalerCreations: Int { spatialStage?.scalerCreations ?? 0 }

    private func report(_ plan: PresentationScalingPlan, when command: MTLCommandBuffer) {
        let bytes = metalFXOutputBytes
        command.addCompletedHandler { [weak self] buffer in
            let gpu: Double? = buffer.status == .completed && buffer.gpuEndTime > buffer.gpuStartTime
                ? (buffer.gpuEndTime - buffer.gpuStartTime) * 1000
                : nil
            Task { @MainActor [weak self] in
                self?.deliver(GuestPresentationReport(plan: plan, gpuMilliseconds: gpu, metalFXOutputBytes: bytes))
            }
        }
    }

    private func deliver(_ report: GuestPresentationReport) {
        let now = ContinuousClock.now
        guard report.plan != lastReport?.plan || now - lastReportTime >= .milliseconds(250) else { return }
        lastReport = report
        lastReportTime = now
        onReport?(report)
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
        context.coordinator.renderer?.onReport = onReport
        return view
    }

    func updateNSView(_ view: GuestMetalView, context: Context) {
        view.onButton = onButton
        view.onPointer = onPointer
        view.onRendererError = onRendererError
        if let renderer = context.coordinator.renderer {
            renderer.onReport = onReport
            if renderer.scaling != scaling {
                renderer.scaling = scaling
                view.setNeedsDisplay(view.bounds)
            }
        }
        // SwiftUI calls this for every observable change, including the
        // statistics that update after each frame. Upload only real changes.
        guard let frame, frame.sequence != context.coordinator.uploadedSequence else { return }
        context.coordinator.uploadedSequence = frame.sequence
        context.coordinator.renderer?.update(frame: frame)
        view.setNeedsDisplay(view.bounds)
    }

    @MainActor
    final class Coordinator: NSObject, MTKViewDelegate {
        var renderer: GuestSurfaceRenderer?
        var uploadedSequence: UInt64?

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
