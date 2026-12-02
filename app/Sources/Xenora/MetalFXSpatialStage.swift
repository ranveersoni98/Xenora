// SPDX-License-Identifier: GPL-3.0-or-later
//
// A reusable MetalFX spatial upscaling stage.
//
// The stage owns one `MTLFXSpatialScaler` and its private output texture. It
// validates every configuration before calling MetalFX and recreates the
// scaler and texture only when the input size, output size, pixel formats or
// color processing mode change. Encoding never waits for the GPU.
//
// Apple's header requires a private output texture and exposes the minimum
// texture usage the scaler needs (`colorTextureUsage`, `outputTextureUsage`).
// The stage checks the caller's input texture against those before encoding.

import Metal
import MetalFX

struct MetalFXSpatialConfiguration: Hashable, Sendable {
    var input: PixelSize
    var output: PixelSize
    var inputFormat: MTLPixelFormat = .rgba8Unorm
    var outputFormat: MTLPixelFormat = .rgba8Unorm
    /// Perceptual suits 8-bit color stored display-encoded, as guest frames are.
    var colorProcessing: MTLFXSpatialScalerColorProcessingMode = .perceptual

    /// Color formats Xenora uses with MetalFX and covers in its tests. Apple
    /// does not publish a format list for the spatial scaler, so others are
    /// refused rather than tried.
    static let supportedFormats: Set<MTLPixelFormat> = [.rgba8Unorm, .bgra8Unorm, .rgba16Float]

    func validate() throws(MetalFXStageError) {
        let limit = PresentationScalingPlan.maxOutputDimension
        for size in [input, output] where size.isEmpty || size.width > limit || size.height > limit {
            throw .invalidDimensions(input: input, output: output)
        }
        guard output.width >= input.width, output.height >= input.height, output != input else {
            throw .notAnUpscale(input: input, output: output)
        }
        for format in [inputFormat, outputFormat] where !Self.supportedFormats.contains(format) {
            throw .unsupportedPixelFormat(format.rawValue)
        }
    }
}

enum MetalFXStageError: Error, Equatable, LocalizedError {
    case unsupportedDevice
    case invalidDimensions(input: PixelSize, output: PixelSize)
    case notAnUpscale(input: PixelSize, output: PixelSize)
    case unsupportedPixelFormat(UInt)
    case scalerCreationFailed(input: PixelSize, output: PixelSize)
    case outputTextureCreationFailed(PixelSize)
    case inputTextureMismatch(String)

    var errorDescription: String? {
        switch self {
        case .unsupportedDevice:
            "MetalFX reports that this GPU does not support spatial scaling."
        case let .invalidDimensions(input, output):
            "MetalFX spatial scaling was refused for \(input) → \(output): each side must be 1 to \(PresentationScalingPlan.maxOutputDimension) pixels."
        case let .notAnUpscale(input, output):
            "MetalFX spatial scaling was refused for \(input) → \(output): the output must be larger than the input."
        case .unsupportedPixelFormat(let raw):
            "MetalFX spatial scaling was refused for Metal pixel format \(raw), which Xenora does not use with MetalFX."
        case let .scalerCreationFailed(input, output):
            "MetalFX could not create a spatial scaler for \(input) → \(output)."
        case .outputTextureCreationFailed(let size):
            "Metal could not allocate the \(size) MetalFX output texture."
        case .inputTextureMismatch(let detail):
            "The MetalFX input texture does not match the scaler: \(detail)."
        }
    }
}

/// Not thread-safe: use one stage from one isolation domain.
final class MetalFXSpatialStage {
    private let device: MTLDevice
    private var scaler: (any MTLFXSpatialScaler)?
    private var outputTexture: MTLTexture?
    private(set) var configuration: MetalFXSpatialConfiguration?
    /// Scalers created over the stage's lifetime, for reuse checks and telemetry.
    private(set) var scalerCreations = 0

    init(device: MTLDevice) throws(MetalFXStageError) {
        guard MTLFXSpatialScalerDescriptor.supportsDevice(device) else { throw .unsupportedDevice }
        self.device = device
    }

    /// The minimum usage the current scaler needs on its input texture.
    var requiredInputUsage: MTLTextureUsage? { scaler?.colorTextureUsage }

    /// Bytes Metal allocated for the stage's output texture. The scaler's own
    /// internal allocations are not reported by MetalFX and are not included.
    var outputTextureBytes: Int { outputTexture?.allocatedSize ?? 0 }

    /// Creates or reuses the scaler and output texture for `configuration`.
    func prepare(_ configuration: MetalFXSpatialConfiguration) throws(MetalFXStageError) {
        try configuration.validate()
        if configuration == self.configuration, scaler != nil, outputTexture != nil { return }
        releaseResources()

        let descriptor = MTLFXSpatialScalerDescriptor()
        descriptor.inputWidth = configuration.input.width
        descriptor.inputHeight = configuration.input.height
        descriptor.outputWidth = configuration.output.width
        descriptor.outputHeight = configuration.output.height
        descriptor.colorTextureFormat = configuration.inputFormat
        descriptor.outputTextureFormat = configuration.outputFormat
        descriptor.colorProcessingMode = configuration.colorProcessing
        guard let scaler = descriptor.makeSpatialScaler(device: device) else {
            throw .scalerCreationFailed(input: configuration.input, output: configuration.output)
        }
        scalerCreations += 1

        let textureDescriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: configuration.outputFormat,
            width: configuration.output.width,
            height: configuration.output.height,
            mipmapped: false
        )
        textureDescriptor.storageMode = .private
        // The presenter samples the output after MetalFX writes it.
        textureDescriptor.usage = scaler.outputTextureUsage.union(.shaderRead)
        guard let output = device.makeTexture(descriptor: textureDescriptor) else {
            throw .outputTextureCreationFailed(configuration.output)
        }
        output.label = "Xenora MetalFX spatial output"

        self.scaler = scaler
        self.outputTexture = output
        self.configuration = configuration
    }

    /// Encodes the upscale of `input` into `commandBuffer` and returns the
    /// output texture, valid once the command buffer's earlier work completes.
    /// The caller must not encode while another encoder is open on the buffer.
    func encode(
        input: MTLTexture,
        configuration: MetalFXSpatialConfiguration,
        commandBuffer: MTLCommandBuffer
    ) throws(MetalFXStageError) -> MTLTexture {
        try prepare(configuration)
        guard let scaler, let outputTexture else {
            throw .scalerCreationFailed(input: configuration.input, output: configuration.output)
        }
        guard input.textureType == .type2D else {
            throw .inputTextureMismatch("texture type \(input.textureType.rawValue) is not 2D")
        }
        guard input.width == configuration.input.width, input.height == configuration.input.height else {
            throw .inputTextureMismatch("size \(input.width)×\(input.height), expected \(configuration.input)")
        }
        guard input.pixelFormat == configuration.inputFormat else {
            throw .inputTextureMismatch("pixel format \(input.pixelFormat.rawValue), expected \(configuration.inputFormat.rawValue)")
        }
        guard input.usage.isSuperset(of: scaler.colorTextureUsage) else {
            throw .inputTextureMismatch("usage \(input.usage.rawValue) lacks required \(scaler.colorTextureUsage.rawValue)")
        }
        scaler.colorTexture = input
        scaler.outputTexture = outputTexture
        scaler.inputContentWidth = configuration.input.width
        scaler.inputContentHeight = configuration.input.height
        scaler.encode(commandBuffer: commandBuffer)
        return outputTexture
    }

    /// Drops the scaler and output texture. Command buffers already committed
    /// retain what they use, so this is safe while the GPU is still working.
    func releaseResources() {
        scaler = nil
        outputTexture = nil
        configuration = nil
    }
}
