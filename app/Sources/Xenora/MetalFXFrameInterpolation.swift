// SPDX-License-Identifier: GPL-3.0-or-later
//
// MetalFX frame interpolation, and the accounting that keeps generated frames
// apart from rendered ones.
//
// `MTLFXFrameInterpolator` (macOS 26 or later) builds an extra frame between
// two rendered frames from their color, the newer frame's depth and motion
// vectors, and camera parameters. It needs the same depth and motion-vector
// conventions as temporal scaling (`TemporalFrameInputs.swift`), plus the
// previous frame's color at output resolution.
//
// A generated frame is presentation only. It never advances the renderer's
// scene or a guest's simulation, and the counters report rendered, generated
// and presented frames separately.

import Foundation
import Metal
import MetalFX

/// Camera and timing inputs the interpolator asks for besides textures.
struct FrameInterpolationParameters: Equatable, Sendable {
    /// Seconds between the previous and the current rendered frame.
    var deltaTime: Float
    var nearPlane: Float
    var farPlane: Float
    /// Vertical field of view in degrees.
    var fieldOfView: Float
    /// Width divided by height.
    var aspectRatio: Float
}

enum FrameInterpolationError: Error, Equatable, LocalizedError {
    case requiresNewerMacOS(String)
    case unsupportedDevice
    case missingPreviousColor
    case invalidInput(TemporalInputError)
    case colorMismatch(String)
    case invalidParameters(String)
    case creationFailed
    case outputTextureCreationFailed(PixelSize)
    case usageMismatch(texture: String)
    case historyCopyFailed(String)

    var errorDescription: String? {
        switch self {
        case .requiresNewerMacOS(let release):
            "MetalFX frame interpolation requires macOS 26 or later; this Mac runs macOS \(release)."
        case .unsupportedDevice:
            "MetalFX reports that this GPU does not support frame interpolation."
        case .missingPreviousColor:
            "Frame interpolation needs the previous rendered frame, and there is none yet."
        case .invalidInput(let error):
            error.errorDescription
        case .colorMismatch(let detail):
            "The interpolation color textures do not match: \(detail)."
        case .invalidParameters(let detail):
            "Frame interpolation parameters are invalid: \(detail)."
        case .creationFailed:
            "MetalFX could not create a frame interpolator."
        case .outputTextureCreationFailed(let size):
            "Metal could not allocate the \(size) interpolation output texture."
        case .usageMismatch(let texture):
            "The \(texture) texture lacks the usage MetalFX frame interpolation requires."
        case .historyCopyFailed(let detail):
            "The output-resolution frame history could not be updated: \(detail)."
        }
    }
}

enum FrameInterpolationContract {
    /// Checks one interpolation: `color` and `previousColor` at the output
    /// size, depth and motion vectors at the render size, as in temporal
    /// contract version 1.
    static func validate(
        _ metadata: TemporalFrameMetadata,
        parameters: FrameInterpolationParameters,
        color: TemporalTextureShape,
        previousColor: TemporalTextureShape?,
        depth: TemporalTextureShape?,
        motion: TemporalTextureShape?
    ) throws(FrameInterpolationError) {
        guard let previousColor else { throw .missingPreviousColor }
        // Depth and motion follow the temporal contract at the render size;
        // a render-size stand-in for color lets the same checks run.
        do {
            try TemporalFrameContract.validate(
                metadata,
                color: TemporalTextureShape(size: metadata.renderSize, format: color.format, is2D: color.is2D),
                depth: depth,
                motion: motion,
                scaleRange: nil)
        } catch {
            throw .invalidInput(error)
        }
        for (name, shape) in [("current", color), ("previous", previousColor)] {
            guard shape.is2D, shape.size == metadata.outputSize else {
                throw .colorMismatch("the \(name) color texture is \(shape.size), expected the output size \(metadata.outputSize)")
            }
        }
        guard previousColor.format == color.format else {
            throw .colorMismatch("the previous color format \(previousColor.format.rawValue) differs from \(color.format.rawValue)")
        }
        let p = parameters
        guard p.deltaTime.isFinite, p.deltaTime > 0 else { throw .invalidParameters("the frame interval must be positive") }
        guard p.nearPlane.isFinite, p.farPlane.isFinite, p.nearPlane > 0, p.farPlane > p.nearPlane else {
            throw .invalidParameters("the far plane must lie beyond a positive near plane")
        }
        guard p.fieldOfView.isFinite, p.fieldOfView > 0, p.fieldOfView < 180 else {
            throw .invalidParameters("the field of view must lie between 0 and 180 degrees")
        }
        guard p.aspectRatio.isFinite, p.aspectRatio > 0 else { throw .invalidParameters("the aspect ratio must be positive") }
    }
}

/// Whether frame interpolation can run on this Mac, and why not.
enum FrameInterpolationSupport {
    static func availability(device: MTLDevice?) -> FeatureAvailability {
        guard let device else { return .unavailable("No Metal device is available.") }
        guard #available(macOS 26.0, *) else {
            let version = ProcessInfo.processInfo.operatingSystemVersion
            return .unavailable(FrameInterpolationError.requiresNewerMacOS(
                "\(version.majorVersion).\(version.minorVersion).\(version.patchVersion)").errorDescription ?? "")
        }
        return MTLFXFrameInterpolatorDescriptor.supportsDevice(device)
            ? .available
            : .unavailable(FrameInterpolationError.unsupportedDevice.errorDescription ?? "")
    }
}

struct FrameInterpolationConfiguration: Hashable, Sendable {
    var renderSize: PixelSize
    var outputSize: PixelSize
    var colorFormat: MTLPixelFormat
    var depthFormat: MTLPixelFormat
    var motionFormat: MTLPixelFormat
}

/// Owns one `MTLFXFrameInterpolator` and its private output texture. Not
/// thread-safe: use one stage from one isolation domain.
@available(macOS 26.0, *)
final class MetalFXFrameInterpolationStage {
    private let device: MTLDevice
    private var interpolator: (any MTLFXFrameInterpolator)?
    private var outputTexture: MTLTexture?
    private var history = TemporalHistoryTracker()
    private(set) var configuration: FrameInterpolationConfiguration?
    private(set) var interpolatorCreations = 0

    init(device: MTLDevice) throws(FrameInterpolationError) {
        guard MTLFXFrameInterpolatorDescriptor.supportsDevice(device) else { throw .unsupportedDevice }
        self.device = device
    }

    /// Bytes Metal allocated for the output texture; MetalFX's own memory is
    /// not reported.
    var outputTextureBytes: Int { outputTexture?.allocatedSize ?? 0 }

    func invalidateHistory(_ reason: TemporalHistoryReset) {
        history.invalidate(reason)
    }

    /// Encodes the frame between `previousColor` and `color`. Depth and motion
    /// vectors belong to `color`'s frame. Returns the generated frame, valid
    /// once the command buffer's earlier work completes, and the history
    /// resets applied.
    func encode(
        color: MTLTexture,
        previousColor: MTLTexture?,
        depth: MTLTexture?,
        motion: MTLTexture?,
        metadata: TemporalFrameMetadata,
        parameters: FrameInterpolationParameters,
        commandBuffer: MTLCommandBuffer
    ) throws(FrameInterpolationError) -> (output: MTLTexture, resets: [TemporalHistoryReset]) {
        try FrameInterpolationContract.validate(
            metadata, parameters: parameters,
            color: TemporalTextureShape(color),
            previousColor: previousColor.map(TemporalTextureShape.init),
            depth: depth.map(TemporalTextureShape.init),
            motion: motion.map(TemporalTextureShape.init))
        guard let previousColor, let depth, let motion else { throw .missingPreviousColor }

        let configuration = FrameInterpolationConfiguration(
            renderSize: metadata.renderSize, outputSize: metadata.outputSize,
            colorFormat: color.pixelFormat, depthFormat: depth.pixelFormat, motionFormat: motion.pixelFormat)
        try prepare(configuration)
        guard let interpolator, let outputTexture else { throw .creationFailed }

        for (name, texture, required) in [
            ("color", color, interpolator.colorTextureUsage),
            ("previous color", previousColor, interpolator.colorTextureUsage),
            ("depth", depth, interpolator.depthTextureUsage),
            ("motion-vector", motion, interpolator.motionTextureUsage),
        ] where !texture.usage.isSuperset(of: required) {
            throw .usageMismatch(texture: name)
        }

        let resets = history.resets(for: metadata)
        interpolator.colorTexture = color
        interpolator.prevColorTexture = previousColor
        interpolator.depthTexture = depth
        interpolator.motionTexture = motion
        interpolator.outputTexture = outputTexture
        interpolator.motionVectorScaleX = metadata.motionVectorScale.x
        interpolator.motionVectorScaleY = metadata.motionVectorScale.y
        // Same convention as the temporal scaler: MetalFX takes the offset
        // back to the unjittered frame.
        interpolator.jitterOffsetX = -metadata.jitter.x
        interpolator.jitterOffsetY = -metadata.jitter.y
        interpolator.isDepthReversed = metadata.depthReversed
        interpolator.deltaTime = parameters.deltaTime
        interpolator.nearPlane = parameters.nearPlane
        interpolator.farPlane = parameters.farPlane
        interpolator.fieldOfView = parameters.fieldOfView
        interpolator.aspectRatio = parameters.aspectRatio
        interpolator.shouldResetHistory = !resets.isEmpty
        interpolator.encode(commandBuffer: commandBuffer)
        // As with the temporal scaler, hold the interpolator until the GPU
        // finishes; the handler never calls it.
        nonisolated(unsafe) let inFlight = interpolator
        commandBuffer.addCompletedHandler { _ in withExtendedLifetime(inFlight) {} }
        return (outputTexture, resets)
    }

    private func prepare(_ configuration: FrameInterpolationConfiguration) throws(FrameInterpolationError) {
        if configuration == self.configuration, interpolator != nil, outputTexture != nil { return }
        dropInterpolator()
        let descriptor = MTLFXFrameInterpolatorDescriptor()
        descriptor.colorTextureFormat = configuration.colorFormat
        descriptor.outputTextureFormat = configuration.colorFormat
        descriptor.depthTextureFormat = configuration.depthFormat
        descriptor.motionTextureFormat = configuration.motionFormat
        descriptor.inputWidth = configuration.renderSize.width
        descriptor.inputHeight = configuration.renderSize.height
        descriptor.outputWidth = configuration.outputSize.width
        descriptor.outputHeight = configuration.outputSize.height
        guard let interpolator = descriptor.makeFrameInterpolator(device: device) else { throw .creationFailed }
        interpolatorCreations += 1

        let textureDescriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: configuration.colorFormat,
            width: configuration.outputSize.width, height: configuration.outputSize.height, mipmapped: false)
        textureDescriptor.storageMode = .private
        textureDescriptor.usage = interpolator.outputTextureUsage.union(.shaderRead)
        guard let output = device.makeTexture(descriptor: textureDescriptor) else {
            throw .outputTextureCreationFailed(configuration.outputSize)
        }
        output.label = "Xenora MetalFX interpolated frame"
        self.interpolator = interpolator
        outputTexture = output
        self.configuration = configuration
    }

    func releaseResources() {
        dropInterpolator()
        history.clear()
    }

    private func dropInterpolator() {
        interpolator = nil
        outputTexture = nil
        configuration = nil
    }
}

// MARK: - Pacing and accounting

/// Decides what each display refresh shows when generated frames are mixed
/// with rendered ones. With interpolation, each rendered frame is held for
/// one refresh while the frame generated before it is shown, so rendered
/// frames come at half the refresh rate and keep their order.
struct InterpolationPacer: Equatable, Sendable {
    enum Step: Equatable, Sendable {
        /// Render a new frame and present it.
        case render
        /// Render a new frame, present the frame generated between it and the
        /// previous one, and hold the new frame for the next refresh.
        case renderAndPresentGenerated
        /// Present the frame held from the previous refresh; render nothing.
        case presentHeld
    }

    private(set) var holding = false

    mutating func next(interpolating: Bool, hasPreviousFrame: Bool) -> Step {
        if holding {
            holding = false
            return .presentHeld
        }
        if interpolating, hasPreviousFrame {
            holding = true
            return .renderAndPresentGenerated
        }
        return .render
    }

    mutating func reset() { holding = false }
}

/// Frames counted by kind. Generated frames never count as rendered.
struct PresentedFrameCounts: Equatable, Sendable {
    var rendered = 0
    var generated = 0
    var presented = 0

    mutating func record(_ step: InterpolationPacer.Step) {
        switch step {
        case .render:
            rendered += 1
        case .renderAndPresentGenerated:
            rendered += 1
            generated += 1
        case .presentHeld:
            break
        }
        presented += 1
    }
}

/// Frames per second by kind over a sliding window of host time.
struct FrameRateMeter: Equatable, Sendable {
    let window: Double
    private var events: [(time: Double, step: InterpolationPacer.Step)] = []

    init(window: Double = 1) {
        precondition(window > 0)
        self.window = window
    }

    static func == (lhs: FrameRateMeter, rhs: FrameRateMeter) -> Bool {
        lhs.window == rhs.window && lhs.events.map(\.time) == rhs.events.map(\.time)
            && lhs.events.map(\.step) == rhs.events.map(\.step)
    }

    mutating func record(_ step: InterpolationPacer.Step, at time: Double) {
        events.append((time, step))
        events.removeAll { $0.time <= time - window }
    }

    /// Rates over the window ending at `time`; `nil` until the window has
    /// two events to span.
    func rates(at time: Double) -> FrameRates? {
        let recent = events.filter { $0.time > time - window && $0.time <= time }
        guard recent.count >= 2 else { return nil }
        var counts = PresentedFrameCounts()
        for event in recent { counts.record(event.step) }
        return FrameRates(rendered: Double(counts.rendered) / window, generated: Double(counts.generated) / window,
                          presented: Double(counts.presented) / window)
    }
}

/// Frames per second by kind.
struct FrameRates: Equatable, Sendable {
    var rendered: Double
    var generated: Double
    var presented: Double
}

// MARK: - Output-resolution history

/// The newest two rendered frames at output resolution, in textures Xenora
/// owns. A scaler overwrites its own output every frame, so the frame
/// interpolator's previous color has to be copied out first. A source smaller
/// than the output is enlarged bilinearly on the way, which is what the
/// conventional scaling path shows.
final class OutputFrameHistory {
    static let format = MTLPixelFormat.rgba16Float

    private let device: MTLDevice
    private let pipeline: MTLRenderPipelineState
    private let sampler: MTLSamplerState
    private var textures: [MTLTexture] = []
    private var newestIndex = 0
    private var stored = 0
    private(set) var size: PixelSize?

    init(device: MTLDevice) throws(FrameInterpolationError) {
        self.device = device
        do {
            let library = try device.makeLibrary(source: Self.shader, options: nil)
            let descriptor = MTLRenderPipelineDescriptor()
            descriptor.label = "Xenora output frame history"
            descriptor.vertexFunction = library.makeFunction(name: "history_vertex")
            descriptor.fragmentFunction = library.makeFunction(name: "history_fragment")
            descriptor.colorAttachments[0].pixelFormat = Self.format
            pipeline = try device.makeRenderPipelineState(descriptor: descriptor)
        } catch {
            throw .historyCopyFailed(error.localizedDescription)
        }
        let samplerDescriptor = MTLSamplerDescriptor()
        samplerDescriptor.minFilter = .linear
        samplerDescriptor.magFilter = .linear
        samplerDescriptor.sAddressMode = .clampToEdge
        samplerDescriptor.tAddressMode = .clampToEdge
        guard let sampler = device.makeSamplerState(descriptor: samplerDescriptor) else {
            throw .historyCopyFailed("Metal could not create a sampler")
        }
        self.sampler = sampler
    }

    /// The frame stored last.
    var newest: MTLTexture? { stored >= 1 ? textures[newestIndex] : nil }
    /// The frame stored before `newest`.
    var previous: MTLTexture? { stored >= 2 ? textures[1 - newestIndex] : nil }
    /// Bytes Metal allocated for both textures.
    var allocatedBytes: Int { textures.reduce(0) { $0 + $1.allocatedSize } }

    /// Whether a frame of `size` is stored, so the next frame can be
    /// interpolated from it.
    func hasFrame(at size: PixelSize) -> Bool { stored >= 1 && self.size == size }

    /// Forgets the stored frames and keeps the textures.
    func clear() { stored = 0 }

    func releaseResources() {
        textures = []
        size = nil
        stored = 0
    }

    /// Encodes a copy of `source`, scaled to `outputSize`, as the newest
    /// frame and returns it. A new size discards both stored frames.
    @discardableResult
    func push(_ source: MTLTexture, outputSize: PixelSize, commandBuffer: MTLCommandBuffer)
        throws(FrameInterpolationError) -> MTLTexture {
        if size != outputSize || textures.count != 2 {
            releaseResources()
            let descriptor = MTLTextureDescriptor.texture2DDescriptor(
                pixelFormat: Self.format, width: outputSize.width, height: outputSize.height, mipmapped: false)
            descriptor.storageMode = .private
            descriptor.usage = [.renderTarget, .shaderRead]
            for index in 0..<2 {
                guard let texture = device.makeTexture(descriptor: descriptor) else {
                    textures = []
                    throw .outputTextureCreationFailed(outputSize)
                }
                texture.label = "Xenora output frame history \(index)"
                textures.append(texture)
            }
            size = outputSize
        }
        let target = stored == 0 ? 0 : 1 - newestIndex
        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = textures[target]
        pass.colorAttachments[0].loadAction = .dontCare
        pass.colorAttachments[0].storeAction = .store
        guard let encoder = commandBuffer.makeRenderCommandEncoder(descriptor: pass) else {
            throw .historyCopyFailed("Metal could not create a render encoder")
        }
        encoder.label = "Xenora output frame history copy"
        encoder.setRenderPipelineState(pipeline)
        encoder.setFragmentTexture(source, index: 0)
        encoder.setFragmentSamplerState(sampler, index: 0)
        encoder.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3)
        encoder.endEncoding()
        newestIndex = target
        stored = min(stored + 1, 2)
        return textures[target]
    }

    static let shader = """
    #include <metal_stdlib>
    using namespace metal;

    struct HistoryOut {
        float4 position [[position]];
        float2 uv;
    };

    vertex HistoryOut history_vertex(uint vid [[vertex_id]]) {
        float2 uv = float2((vid << 1) & 2, vid & 2);
        HistoryOut out;
        out.position = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
        out.uv = uv;
        return out;
    }

    // At equal sizes each output pixel center samples a source pixel center,
    // so the bilinear filter returns that pixel unchanged.
    fragment float4 history_fragment(HistoryOut in [[stage_in]],
                                     texture2d<float> source [[texture(0)]],
                                     sampler linear [[sampler(0)]]) {
        return float4(source.sample(linear, in.uv).rgb, 1.0);
    }
    """
}
