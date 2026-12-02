// SPDX-License-Identifier: GPL-3.0-or-later
//
// A MetalFX temporal upscaling stage.
//
// The stage owns one `MTLFXTemporalScaler` and its private output texture. It
// validates each frame against temporal contract version 1
// (`TemporalFrameInputs.swift`) before calling MetalFX, recreates the scaler
// only when the render size, output size or pixel formats change, and resets
// MetalFX history whenever `TemporalHistoryTracker` reports a reason.
//
// The scaler's descriptor fixes the render and output sizes, so a size change
// always creates a new scaler. Dynamic resolution, where one scaler accepts a
// varying render size, is not used. Reactive masks and exposure textures are
// not used either: the authored fixture has no content that needs them.

import Foundation
import Metal
import MetalFX

struct MetalFXTemporalConfiguration: Hashable, Sendable {
    var renderSize: PixelSize
    var outputSize: PixelSize
    var colorFormat: MTLPixelFormat
    var depthFormat: MTLPixelFormat
    var motionFormat: MTLPixelFormat
    var outputFormat: MTLPixelFormat
}

enum MetalFXTemporalError: Error, Equatable, LocalizedError {
    case unsupportedDevice
    case invalidInput(TemporalInputError)
    case scalerCreationFailed(MetalFXTemporalConfiguration)
    case outputTextureCreationFailed(PixelSize)
    case usageMismatch(texture: String, actual: UInt, required: UInt)

    var errorDescription: String? {
        switch self {
        case .unsupportedDevice:
            "MetalFX reports that this GPU does not support temporal scaling."
        case .invalidInput(let error):
            error.errorDescription
        case .scalerCreationFailed(let configuration):
            "MetalFX could not create a temporal scaler for \(configuration.renderSize) → \(configuration.outputSize)."
        case .outputTextureCreationFailed(let size):
            "Metal could not allocate the \(size) MetalFX temporal output texture."
        case let .usageMismatch(texture, actual, required):
            "The \(texture) texture's usage \(actual) lacks the \(required) MetalFX requires."
        }
    }
}

/// One encoded temporal upscale.
struct MetalFXTemporalResult {
    /// Valid once the command buffer's earlier work completes.
    var output: MTLTexture
    /// Why history was discarded before this frame; empty when it carried over.
    var resets: [TemporalHistoryReset]
}

/// Not thread-safe: use one stage from one isolation domain.
final class MetalFXTemporalStage {
    private let device: MTLDevice
    private let scaleRange: ClosedRange<Float>?
    private let synchronousInitialization: Bool
    private var scaler: (any MTLFXTemporalScaler)?
    private var outputTexture: MTLTexture?
    private var history = TemporalHistoryTracker()
    private(set) var configuration: MetalFXTemporalConfiguration?
    /// Scalers created over the stage's lifetime.
    private(set) var scalerCreations = 0

    /// - Parameter synchronousInitialization: whether MetalFX compiles its
    ///   fastest pipelines before returning a scaler. Apple's header says
    ///   output quality is the same either way; tests set it for steady timing.
    init(device: MTLDevice, synchronousInitialization: Bool = false) throws(MetalFXTemporalError) {
        guard MTLFXTemporalScalerDescriptor.supportsDevice(device) else { throw .unsupportedDevice }
        self.device = device
        self.synchronousInitialization = synchronousInitialization
        let low = MTLFXTemporalScalerDescriptor.supportedInputContentMinScale(device: device)
        let high = MTLFXTemporalScalerDescriptor.supportedInputContentMaxScale(device: device)
        scaleRange = low.isFinite && high.isFinite && low > 0 && low <= high ? low...high : nil
    }

    /// Bytes Metal allocated for the output texture. MetalFX does not report
    /// its own history allocations, so they are not included.
    var outputTextureBytes: Int { outputTexture?.allocatedSize ?? 0 }

    /// The minimum usage the current scaler needs on each input, for renderers
    /// that allocate their targets after creating the stage.
    var requiredUsage: (color: MTLTextureUsage, depth: MTLTextureUsage, motion: MTLTextureUsage)? {
        guard let scaler else { return nil }
        return (scaler.colorTextureUsage, scaler.depthTextureUsage, scaler.motionTextureUsage)
    }

    /// Discards history before the next frame, for events the frame metadata
    /// cannot show, such as the user switching scaling modes.
    func invalidateHistory(_ reason: TemporalHistoryReset) {
        history.invalidate(reason)
    }

    /// Validates the frame, then encodes its upscale into `commandBuffer`.
    /// The caller must not have an encoder open on the buffer.
    func encode(
        color: MTLTexture,
        depth: MTLTexture?,
        motion: MTLTexture?,
        metadata: TemporalFrameMetadata,
        outputFormat: MTLPixelFormat = .rgba16Float,
        commandBuffer: MTLCommandBuffer
    ) throws(MetalFXTemporalError) -> MetalFXTemporalResult {
        do {
            try TemporalFrameContract.validate(
                metadata,
                color: TemporalTextureShape(color),
                depth: depth.map(TemporalTextureShape.init),
                motion: motion.map(TemporalTextureShape.init),
                scaleRange: scaleRange
            )
        } catch {
            throw .invalidInput(error)
        }
        guard TemporalFrameContract.colorFormats.contains(outputFormat) else {
            throw .invalidInput(.unsupportedFormat(texture: "output", rawValue: outputFormat.rawValue))
        }
        // validate() guarantees both are present.
        guard let depth, let motion else { throw .invalidInput(.missingDepth) }

        let configuration = MetalFXTemporalConfiguration(
            renderSize: metadata.renderSize,
            outputSize: metadata.outputSize,
            colorFormat: color.pixelFormat,
            depthFormat: depth.pixelFormat,
            motionFormat: motion.pixelFormat,
            outputFormat: outputFormat
        )
        try prepare(configuration)
        guard let scaler, let outputTexture else { throw .scalerCreationFailed(configuration) }

        for (name, texture, required) in [
            ("color", color, scaler.colorTextureUsage),
            ("depth", depth, scaler.depthTextureUsage),
            ("motion-vector", motion, scaler.motionTextureUsage),
        ] where !texture.usage.isSuperset(of: required) {
            throw .usageMismatch(texture: name, actual: texture.usage.rawValue, required: required.rawValue)
        }

        let resets = history.resets(for: metadata)
        scaler.colorTexture = color
        scaler.depthTexture = depth
        scaler.motionTexture = motion
        scaler.outputTexture = outputTexture
        scaler.inputContentWidth = metadata.renderSize.width
        scaler.inputContentHeight = metadata.renderSize.height
        // The contract's jitter is where the renderer sampled. MetalFX wants
        // the offset that returns to the unjittered frame ("the pixel offset
        // this scaler samples to return to the frame's reference frame"), the
        // opposite. The fixture tests measure both signs.
        scaler.jitterOffsetX = -metadata.jitter.x
        scaler.jitterOffsetY = -metadata.jitter.y
        scaler.motionVectorScaleX = metadata.motionVectorScale.x
        scaler.motionVectorScaleY = metadata.motionVectorScale.y
        scaler.isDepthReversed = metadata.depthReversed
        scaler.reset = !resets.isEmpty
        scaler.encode(commandBuffer: commandBuffer)
        // Apple does not document whether a command buffer keeps the
        // scaler's own state alive, so hold the scaler until the GPU
        // finishes. `releaseResources()` can then run while work is in flight.
        // The handler only holds the reference and never calls the scaler.
        nonisolated(unsafe) let inFlight = scaler
        commandBuffer.addCompletedHandler { _ in withExtendedLifetime(inFlight) {} }
        return MetalFXTemporalResult(output: outputTexture, resets: resets)
    }

    private func prepare(_ configuration: MetalFXTemporalConfiguration) throws(MetalFXTemporalError) {
        if configuration == self.configuration, scaler != nil, outputTexture != nil { return }
        // History stays: the tracker reports the size or format change itself.
        dropScaler()

        let descriptor = MTLFXTemporalScalerDescriptor()
        descriptor.inputWidth = configuration.renderSize.width
        descriptor.inputHeight = configuration.renderSize.height
        descriptor.outputWidth = configuration.outputSize.width
        descriptor.outputHeight = configuration.outputSize.height
        descriptor.colorTextureFormat = configuration.colorFormat
        descriptor.depthTextureFormat = configuration.depthFormat
        descriptor.motionTextureFormat = configuration.motionFormat
        descriptor.outputTextureFormat = configuration.outputFormat
        descriptor.isAutoExposureEnabled = false
        descriptor.requiresSynchronousInitialization = synchronousInitialization
        guard let scaler = descriptor.makeTemporalScaler(device: device) else {
            throw .scalerCreationFailed(configuration)
        }
        scalerCreations += 1

        let textureDescriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: configuration.outputFormat,
            width: configuration.outputSize.width,
            height: configuration.outputSize.height,
            mipmapped: false
        )
        textureDescriptor.storageMode = .private
        // The presenter samples the output after MetalFX writes it.
        textureDescriptor.usage = scaler.outputTextureUsage.union(.shaderRead)
        guard let output = device.makeTexture(descriptor: textureDescriptor) else {
            throw .outputTextureCreationFailed(configuration.outputSize)
        }
        output.label = "Xenora MetalFX temporal output"

        self.scaler = scaler
        outputTexture = output
        self.configuration = configuration
    }

    /// Drops the scaler and output texture and forgets history. Command
    /// buffers already committed retain what they use.
    func releaseResources() {
        dropScaler()
        history.clear()
    }

    private func dropScaler() {
        scaler = nil
        outputTexture = nil
        configuration = nil
    }
}
