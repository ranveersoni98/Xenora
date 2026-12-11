// SPDX-License-Identifier: GPL-3.0-or-later
//
// How a rendered frame is enlarged to fill its view, and why.
//
// `PresentationScalingPlan.resolve` turns the user's upscaling choice, the
// host's capabilities and the frame and view sizes into the path that actually
// runs. When the path differs from the request, the plan carries the reason,
// which the window shows. Nothing falls back silently.
//
// The Guest Presentation window cannot change the guest's render resolution:
// the guest chooses it. Scaling there is presentation-only and does not reduce
// any guest rendering work. `UpscalingQuality` render sizes apply only to
// renderers that Xenora itself drives at a chosen internal resolution.

import Foundation
import Observation

struct PixelSize: Hashable, Codable, Sendable, CustomStringConvertible {
    var width: Int
    var height: Int

    var isEmpty: Bool { width <= 0 || height <= 0 }
    var description: String { "\(width)×\(height)" }
}

/// The user's upscaling choice.
enum UpscalingMode: String, CaseIterable, Codable, Sendable, Identifiable {
    /// Conventional bilinear filtering.
    case off
    /// MetalFX spatial scaling when it is supported and the frame is enlarged;
    /// conventional filtering otherwise.
    case automatic
    case metalFXSpatial
    /// Requires depth, motion vectors and jitter offsets from the renderer.
    case metalFXTemporal

    var id: Self { self }

    var title: String {
        switch self {
        case .off: "Off"
        case .automatic: "Automatic"
        case .metalFXSpatial: "MetalFX Spatial"
        case .metalFXTemporal: "MetalFX Temporal"
        }
    }
}

/// Upscaling quality presets, as output-to-render ratios per axis.
///
/// The ratios are Xenora's own choice, not values Apple defines. They follow
/// the common convention of naming a ratio by its quality, and every one lies
/// inside the 1.0 to 3.0 range MetalFX reported for temporal scaling on the
/// Apple M1 Max used for development. A device reporting a narrower range
/// must be checked against `GraphicsCapabilities.temporalInputScaleRange`.
enum UpscalingQuality: String, CaseIterable, Codable, Sendable, Identifiable {
    case ultraQuality
    case quality
    case balanced
    case performance
    case ultraPerformance

    var id: Self { self }

    var outputToRenderRatio: Double {
        switch self {
        case .ultraQuality: 1.3
        case .quality: 1.5
        case .balanced: 1.7
        case .performance: 2.0
        case .ultraPerformance: 3.0
        }
    }

    var title: String {
        switch self {
        case .ultraQuality: "Ultra Quality"
        case .quality: "Quality"
        case .balanced: "Balanced"
        case .performance: "Performance"
        case .ultraPerformance: "Ultra Performance"
        }
    }

    /// Custom ratios Xenora accepts, matching the preset span.
    static let customRatioRange: ClosedRange<Double> = 1.0...3.0

    /// The internal render size for an output size and an output-to-render
    /// ratio, rounded to whole pixels and at least one pixel per axis. `nil`
    /// when the output is empty or the ratio lies outside `customRatioRange`.
    static func renderSize(forOutput output: PixelSize, ratio: Double) -> PixelSize? {
        guard !output.isEmpty, ratio.isFinite, customRatioRange.contains(ratio) else { return nil }
        return PixelSize(
            width: max(1, Int((Double(output.width) / ratio).rounded())),
            height: max(1, Int((Double(output.height) / ratio).rounded()))
        )
    }
}

struct PresentationScalingPlan: Equatable, Sendable {
    enum Path: Equatable, Sendable {
        case conventional
        case metalFXSpatial
        /// Only for renderers that supply depth, motion vectors and jitter.
        case metalFXTemporal
    }

    /// Whether scaling reduces any rendering work. The Guest Presentation
    /// window only ever enlarges a frame the guest already rendered.
    enum Workload: Equatable, Sendable {
        case presentationOnly
        case reducedRenderResolution
    }

    /// The largest texture width and height Xenora creates for scaling output:
    /// the 2D texture limit in Apple's Metal feature set tables for the Apple
    /// GPU families that macOS 14 supports.
    static let maxOutputDimension = 16_384

    var requested: UpscalingMode
    var path: Path
    var workload: Workload
    var input: PixelSize
    var output: PixelSize
    /// Why the path differs from the request; `nil` when it matches.
    var note: String?

    /// The plan for one presentation.
    ///
    /// - Parameters:
    ///   - capabilities: the host's capabilities, or `nil` without a Metal device.
    ///   - temporalInputs: whether the renderer supplies depth, motion vectors
    ///     and jitter offsets. The Guest Presentation stream supplies color only.
    ///   - liveResize: whether the window is being resized. MetalFX scalers are
    ///     fixed-size, so Xenora filters conventionally until resizing ends
    ///     rather than create a scaler for every intermediate size.
    static func resolve(
        requested: UpscalingMode,
        input: PixelSize,
        output: PixelSize,
        capabilities: GraphicsCapabilities?,
        temporalInputs: Bool = false,
        liveResize: Bool = false,
        workload: Workload = .presentationOnly
    ) -> PresentationScalingPlan {
        var plan = PresentationScalingPlan(
            requested: requested, path: .conventional, workload: workload,
            input: input, output: output, note: nil
        )
        var notes: [String] = []
        func conventional(_ reason: String) -> PresentationScalingPlan {
            notes.append(reason)
            plan.note = notes.joined(separator: " ")
            return plan
        }

        var wantsTemporal = false
        switch requested {
        case .off:
            return plan
        case .metalFXTemporal:
            if temporalInputs {
                wantsTemporal = true
            } else {
                notes.append("Temporal scaling needs depth, motion vectors and jitter offsets, and this renderer supplies color only. Using spatial scaling instead.")
            }
        case .automatic, .metalFXSpatial:
            break
        }

        guard !input.isEmpty, !output.isEmpty else {
            return conventional("There is no frame or view area to scale.")
        }
        guard let capabilities else {
            return conventional("No Metal device is available.")
        }
        if wantsTemporal, !liveResize, output.width <= maxOutputDimension, output.height <= maxOutputDimension {
            let ratio = Float(output.width) / Float(input.width)
            if let reason = capabilities.temporalScaling.reason {
                notes.append(reason + " Using spatial scaling instead.")
            } else if output.width < input.width || output.height < input.height {
                notes.append("MetalFX temporal scaling only enlarges. Using spatial scaling instead.")
            } else if let range = capabilities.temporalInputScaleRange, !range.contains(ratio) {
                notes.append(String(format: "The output is %.2f times the render size, outside the %.2f to %.2f range MetalFX reports for temporal scaling. Using spatial scaling instead.",
                                    ratio, range.lowerBound, range.upperBound))
            } else {
                plan.path = .metalFXTemporal
                plan.note = notes.isEmpty ? nil : notes.joined(separator: " ")
                return plan
            }
        }
        if let reason = capabilities.spatialScaling.reason {
            return conventional(reason + " Using conventional filtering.")
        }
        guard output.width >= input.width, output.height >= input.height, output != input else {
            return conventional("MetalFX spatial scaling only enlarges, and the view shows this \(input) frame at \(output). Using conventional filtering.")
        }
        guard output.width <= maxOutputDimension, output.height <= maxOutputDimension else {
            return conventional("The \(output) output exceeds the \(maxOutputDimension)-pixel texture limit. Using conventional filtering.")
        }
        if liveResize {
            return conventional("Conventional filtering while the window is resized; MetalFX resumes when resizing ends.")
        }
        plan.path = .metalFXSpatial
        plan.note = notes.isEmpty ? nil : notes.joined(separator: " ")
        return plan
    }

    /// The same plan after the MetalFX stage failed, keeping the failure visible.
    func fallingBack(because reason: String) -> PresentationScalingPlan {
        var plan = self
        plan.path = .conventional
        plan.note = [note, reason + " Using conventional filtering."].compactMap { $0 }.joined(separator: " ")
        return plan
    }

    /// The same plan after temporal scaling failed, degrading to spatial
    /// scaling for this frame (which itself falls back to conventional on
    /// failure), keeping the failure visible.
    func fallingBackToSpatial(because reason: String) -> PresentationScalingPlan {
        var plan = self
        plan.path = .metalFXSpatial
        plan.note = [note, reason + " Using MetalFX spatial scaling."].compactMap { $0 }.joined(separator: " ")
        return plan
    }

    var summary: String {
        switch path {
        case .conventional: "Conventional \(input) → \(output)"
        case .metalFXSpatial: "MetalFX spatial \(input) → \(output)"
        case .metalFXTemporal: "MetalFX temporal \(input) → \(output)"
        }
    }
}

// MARK: - Persistent graphics settings

/// Graphics settings stored in the app's defaults as versioned JSON.
///
/// Schema rules: a new field gets a default so older JSON still decodes; a
/// renamed or reinterpreted field bumps `currentSchemaVersion` and gets a
/// migration step in `GraphicsSettings.decode`. JSON from a newer schema is
/// never overwritten by an older app.
struct GraphicsSettings: Codable, Equatable, Sendable {
    static let currentSchemaVersion = 1

    var schemaVersion = currentSchemaVersion
    /// Upscaling in the Guest Presentation window. Off keeps the guest's
    /// pixels unaltered apart from bilinear filtering.
    var presentationUpscaling = UpscalingMode.off
    /// MetalFX temporal upscaling, matching the CLI's `--metalfx` option
    /// (`off` when false, `temporal` when true; off by default). When true it
    /// wins over `presentationUpscaling` in the Guest Presentation window.
    /// Temporal scaling still needs depth, motion vectors and jitter from the
    /// renderer; without them the surface falls back visibly, as
    /// `PresentationScalingPlan` describes.
    var metalfxTemporal = false

    /// The upscaling mode the guest surface runs.
    var effectiveUpscalingMode: UpscalingMode {
        metalfxTemporal ? .metalFXTemporal : presentationUpscaling
    }

    init() {}

    private enum CodingKeys: String, CodingKey {
        case schemaVersion
        case presentationUpscaling
        case metalfxTemporal
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        schemaVersion = try container.decode(Int.self, forKey: .schemaVersion)
        // An unknown value from a different build resets only that field.
        if let raw = try? container.decodeIfPresent(String.self, forKey: .presentationUpscaling),
           let mode = UpscalingMode(rawValue: raw) {
            presentationUpscaling = mode
        }
        // Older stored JSON has no such key; the default above (off) stands.
        if let value = try? container.decodeIfPresent(Bool.self, forKey: .metalfxTemporal) {
            metalfxTemporal = value
        }
    }

    enum LoadResult: Equatable, Sendable {
        /// Nothing was stored.
        case defaults
        case loaded
        /// Written by a newer Xenora. Defaults are used and the stored JSON is
        /// left untouched.
        case newerSchema(Int)
        /// Unreadable. Defaults are used and replaced on the next change.
        case unreadable(String)

        var message: String? {
            switch self {
            case .defaults, .loaded: nil
            case .newerSchema(let version):
                "Graphics settings were saved by a newer Xenora (schema \(version)). Using defaults; changes made now are not saved."
            case .unreadable(let detail):
                "Stored graphics settings could not be read (\(detail)). Using defaults."
            }
        }
    }

    static func decode(_ data: Data?) -> (GraphicsSettings, LoadResult) {
        guard let data else { return (GraphicsSettings(), .defaults) }
        let settings: GraphicsSettings
        do {
            settings = try JSONDecoder().decode(GraphicsSettings.self, from: data)
        } catch {
            return (GraphicsSettings(), .unreadable("invalid JSON"))
        }
        if settings.schemaVersion > currentSchemaVersion {
            return (GraphicsSettings(), .newerSchema(settings.schemaVersion))
        }
        guard settings.schemaVersion >= 1 else {
            return (GraphicsSettings(), .unreadable("schema \(settings.schemaVersion)"))
        }
        // Version 1 is the first schema; later versions migrate here.
        return (settings, .loaded)
    }
}

@MainActor
@Observable
final class GraphicsSettingsStore {
    static let key = "GraphicsSettings"

    @ObservationIgnored private let defaults: UserDefaults
    private(set) var loadResult: GraphicsSettings.LoadResult
    /// False when the stored JSON is from a newer schema and must be kept.
    @ObservationIgnored private let writable: Bool

    var settings: GraphicsSettings {
        didSet {
            guard writable, settings != oldValue,
                  let data = try? JSONEncoder().encode(settings) else { return }
            defaults.set(data, forKey: Self.key)
        }
    }

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        let (settings, result) = GraphicsSettings.decode(defaults.data(forKey: Self.key))
        self.settings = settings
        self.loadResult = result
        if case .newerSchema = result { writable = false } else { writable = true }
    }

    func resetToDefaults() {
        settings = GraphicsSettings()
    }
}
