// SPDX-License-Identifier: GPL-3.0-or-later
//
// The temporal render-frame contract, version 1: what a renderer hands Xenora
// for MetalFX temporal scaling, the checks Xenora makes before any of it
// reaches MetalFX, and when temporal history must be discarded.
//
// Conventions, from `MTLFXTemporalScaler.h` in the macOS 27.2 SDK:
//
// - Motion vectors are stored at render resolution. Multiplied by
//   `motionVectorScale`, each one points from its pixel to where the same
//   surface was in the previous frame's color texture, in render pixels, with
//   the origin at the upper-left corner. A surface that moved 10 pixels right
//   and 10 pixels down has the vector (-10, -10). They exclude jitter.
// - Jitter is the subpixel offset, in render pixels, at which the renderer
//   sampled the color texture. MetalFX takes the opposite offset, the one
//   that returns to the unjittered frame; `MetalFXTemporalStage` converts.
// - Depth uses 1 for the farthest distance unless `depthReversed` is set.
//
// A renderer that cannot supply depth or motion vectors does not get temporal
// scaling. Xenora never derives them from color alone.

import Foundation
import Metal

/// One frame's temporal metadata, contract version 1.
struct TemporalFrameMetadata: Equatable, Sendable {
    static let currentContractVersion = 1

    var contractVersion = Self.currentContractVersion
    /// The size of the color, depth and motion content, in pixels.
    var renderSize: PixelSize
    var outputSize: PixelSize
    /// The color texture's sampling offset in render pixels. Each component
    /// lies in -0.5...0.5.
    var jitter: SIMD2<Float> = .zero
    /// Multiplies stored motion values to give render pixels.
    var motionVectorScale: SIMD2<Float> = SIMD2(1, 1)
    var depthReversed = false
    /// The renderer's own history break, such as a camera cut.
    var cameraCut = false
    /// Identifies a run of frames. A new value starts a new session.
    var sessionID: UInt64 = 0
    /// Changes whenever the renderer recreates its render targets.
    var renderTargetGeneration: UInt64 = 0
}

/// The shape of a texture, enough to validate it without a GPU.
struct TemporalTextureShape: Equatable, Sendable {
    var size: PixelSize
    var format: MTLPixelFormat
    var is2D = true

    init(size: PixelSize, format: MTLPixelFormat, is2D: Bool = true) {
        self.size = size
        self.format = format
        self.is2D = is2D
    }

    init(_ texture: MTLTexture) {
        self.init(
            size: PixelSize(width: texture.width, height: texture.height),
            format: texture.pixelFormat,
            is2D: texture.textureType == .type2D
        )
    }
}

enum TemporalInputError: Error, Equatable, LocalizedError {
    case unsupportedContractVersion(Int)
    case missingDepth
    case missingMotionVectors
    case notTwoDimensional(String)
    case sizeMismatch(texture: String, actual: PixelSize, expected: PixelSize)
    case unsupportedFormat(texture: String, rawValue: UInt)
    case invalidJitter(SIMD2<Float>)
    case invalidMotionVectorScale(SIMD2<Float>)
    case invalidDimensions(render: PixelSize, output: PixelSize)
    case scaleOutOfRange(ratio: Float, range: ClosedRange<Float>)
    case unequalAxisScale(render: PixelSize, output: PixelSize)

    var errorDescription: String? {
        switch self {
        case .unsupportedContractVersion(let version):
            "Temporal frame contract version \(version) is not supported; this Xenora reads version \(TemporalFrameMetadata.currentContractVersion)."
        case .missingDepth:
            "Temporal scaling needs a depth texture, and the renderer supplied none."
        case .missingMotionVectors:
            "Temporal scaling needs a motion-vector texture, and the renderer supplied none."
        case .notTwoDimensional(let texture):
            "The \(texture) texture is not a 2D texture."
        case let .sizeMismatch(texture, actual, expected):
            "The \(texture) texture is \(actual), but the frame's render size is \(expected)."
        case let .unsupportedFormat(texture, rawValue):
            "The \(texture) texture uses Metal pixel format \(rawValue), which temporal contract version 1 does not accept."
        case .invalidJitter(let jitter):
            "Jitter (\(jitter.x), \(jitter.y)) is outside -0.5 to 0.5 render pixels."
        case .invalidMotionVectorScale(let scale):
            "Motion-vector scale (\(scale.x), \(scale.y)) is not a finite number."
        case let .invalidDimensions(render, output):
            "Temporal scaling was refused for \(render) → \(output): each side must be 1 to \(PresentationScalingPlan.maxOutputDimension) pixels and the output at least as large as the render size."
        case let .scaleOutOfRange(ratio, range):
            String(format: "The output is %.2f times the render size, outside the %.2f to %.2f range MetalFX reports for this GPU.",
                   ratio, range.lowerBound, range.upperBound)
        case let .unequalAxisScale(render, output):
            "Temporal scaling needs the same scale on both axes, and \(render) → \(output) differs by more than one pixel."
        }
    }
}

enum TemporalFrameContract {
    /// Color formats contract version 1 accepts. Apple does not publish a
    /// format list for the temporal scaler; these are the formats Xenora uses
    /// and covers in its tests.
    static let colorFormats: Set<MTLPixelFormat> = [.rgba8Unorm, .bgra8Unorm, .rgba16Float]
    static let depthFormats: Set<MTLPixelFormat> = [.depth32Float]
    static let motionFormats: Set<MTLPixelFormat> = [.rg16Float, .rg32Float]

    /// Checks one frame's metadata and textures. `scaleRange` is the
    /// output-to-render range MetalFX reports for the device.
    static func validate(
        _ metadata: TemporalFrameMetadata,
        color: TemporalTextureShape,
        depth: TemporalTextureShape?,
        motion: TemporalTextureShape?,
        scaleRange: ClosedRange<Float>?
    ) throws(TemporalInputError) {
        guard metadata.contractVersion == TemporalFrameMetadata.currentContractVersion else {
            throw .unsupportedContractVersion(metadata.contractVersion)
        }
        let render = metadata.renderSize
        let output = metadata.outputSize
        let limit = PresentationScalingPlan.maxOutputDimension
        for size in [render, output] where size.isEmpty || size.width > limit || size.height > limit {
            throw .invalidDimensions(render: render, output: output)
        }
        guard output.width >= render.width, output.height >= render.height else {
            throw .invalidDimensions(render: render, output: output)
        }
        guard let depth else { throw .missingDepth }
        guard let motion else { throw .missingMotionVectors }

        let textures: [(String, TemporalTextureShape, Set<MTLPixelFormat>)] = [
            ("color", color, colorFormats),
            ("depth", depth, depthFormats),
            ("motion-vector", motion, motionFormats),
        ]
        for (name, shape, formats) in textures {
            guard shape.is2D else { throw .notTwoDimensional(name) }
            guard shape.size == render else {
                throw .sizeMismatch(texture: name, actual: shape.size, expected: render)
            }
            guard formats.contains(shape.format) else {
                throw .unsupportedFormat(texture: name, rawValue: shape.format.rawValue)
            }
        }

        let jitter = metadata.jitter
        guard jitter.x.isFinite, jitter.y.isFinite, abs(jitter.x) <= 0.5, abs(jitter.y) <= 0.5 else {
            throw .invalidJitter(jitter)
        }
        let scale = metadata.motionVectorScale
        guard scale.x.isFinite, scale.y.isFinite else { throw .invalidMotionVectorScale(scale) }

        // The render size is rounded to whole pixels, so the per-axis ratios
        // can differ slightly. More than one pixel of difference means a
        // different aspect ratio.
        let ratio = Float(output.width) / Float(render.width)
        let expectedHeight = Float(output.height) / ratio
        guard abs(expectedHeight - Float(render.height)) <= 1 else {
            throw .unequalAxisScale(render: render, output: output)
        }
        if let scaleRange, !scaleRange.contains(ratio) {
            throw .scaleOutOfRange(ratio: ratio, range: scaleRange)
        }
    }
}

// MARK: - History

/// Why MetalFX must discard its temporal history before a frame.
enum TemporalHistoryReset: String, CaseIterable, Equatable, Sendable {
    case firstFrame
    case sessionStarted
    case renderSizeChanged
    case outputSizeChanged
    case renderTargetsRecreated
    case cameraCut
    case scalingModeChanged

    var title: String {
        switch self {
        case .firstFrame: "first frame"
        case .sessionStarted: "new session"
        case .renderSizeChanged: "render size changed"
        case .outputSizeChanged: "output size changed"
        case .renderTargetsRecreated: "render targets recreated"
        case .cameraCut: "camera cut"
        case .scalingModeChanged: "scaling mode changed"
        }
    }
}

/// Decides, frame by frame, whether history is still valid.
struct TemporalHistoryTracker: Sendable {
    private struct Key: Equatable, Sendable {
        var sessionID: UInt64
        var renderSize: PixelSize
        var outputSize: PixelSize
        var renderTargetGeneration: UInt64
    }

    private var previous: Key?
    private var pending: [TemporalHistoryReset] = []

    /// Records a reset the metadata cannot show, such as a scaling mode change.
    /// It applies to the next frame.
    mutating func invalidate(_ reason: TemporalHistoryReset) {
        if !pending.contains(reason) { pending.append(reason) }
    }

    /// The reasons to reset history before `metadata`'s frame, in a fixed
    /// order. Empty when history carries over. Each call consumes pending
    /// reasons and records the frame.
    mutating func resets(for metadata: TemporalFrameMetadata) -> [TemporalHistoryReset] {
        let key = Key(
            sessionID: metadata.sessionID,
            renderSize: metadata.renderSize,
            outputSize: metadata.outputSize,
            renderTargetGeneration: metadata.renderTargetGeneration
        )
        var reasons = pending
        pending = []
        if let previous {
            if previous.sessionID != key.sessionID { reasons.append(.sessionStarted) }
            if previous.renderSize != key.renderSize { reasons.append(.renderSizeChanged) }
            if previous.outputSize != key.outputSize { reasons.append(.outputSizeChanged) }
            if previous.renderTargetGeneration != key.renderTargetGeneration { reasons.append(.renderTargetsRecreated) }
        } else {
            reasons.append(.firstFrame)
        }
        if metadata.cameraCut { reasons.append(.cameraCut) }
        previous = key
        let order = TemporalHistoryReset.allCases
        return Array(Set(reasons)).sorted { order.firstIndex(of: $0)! < order.firstIndex(of: $1)! }
    }

    /// Forgets everything, so the next frame counts as the first.
    mutating func clear() {
        previous = nil
        pending = []
    }
}
