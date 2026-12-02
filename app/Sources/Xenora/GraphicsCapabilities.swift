// SPDX-License-Identifier: GPL-3.0-or-later
//
// What the Metal device and the macOS release Xenora runs on can do.
//
// Every answer comes from one of Apple's documented support queries:
// `MTLDevice.supportsFamily(_:)` and the `supportsDevice(_:)` class methods
// of the MetalFX descriptors, behind the availability checks in Apple's
// headers. Nothing is inferred from a Mac's model or marketing name, so a
// future chip reports what it actually supports.
//
// This describes the host only. Whether a session can use a feature also
// depends on the inputs the session supplies, which `PresentationScalingPlan`
// decides.

import Foundation
import Metal
import MetalFX

/// Whether a feature can be used, and if not, why.
enum FeatureAvailability: Equatable, Sendable {
    case available
    case unavailable(String)

    var isAvailable: Bool {
        if case .available = self { true } else { false }
    }

    /// The explanation shown to the user when the feature is unavailable.
    var reason: String? {
        if case .unavailable(let reason) = self { reason } else { nil }
    }
}

struct GraphicsCapabilities: Equatable, Sendable {
    var deviceName: String
    var registryID: UInt64
    /// The running macOS release, for example `27.2.1`.
    var operatingSystem: String
    /// The Apple GPU family numbers this device reports, in ascending order.
    var appleGPUFamilies: [Int]
    var metal3: FeatureAvailability
    var metal4: FeatureAvailability
    var hasUnifiedMemory: Bool
    var recommendedMaxWorkingSetSize: UInt64
    var maxBufferLength: Int
    var spatialScaling: FeatureAvailability
    var temporalScaling: FeatureAvailability
    /// The input-to-output scale range MetalFX reports for temporal scaling.
    var temporalInputScaleRange: ClosedRange<Float>?
    var frameInterpolation: FeatureAvailability
    var temporalDenoisedScaling: FeatureAvailability

    var highestAppleGPUFamily: Int? { appleGPUFamilies.last }

    /// The default device's capabilities, probed once. `nil` when the Mac has
    /// no Metal device.
    static let systemDefault: GraphicsCapabilities? =
        MTLCreateSystemDefaultDevice().map { probe(device: $0) }

    /// The highest Apple GPU family in the newest SDK Xenora has been built with:
    /// `MTLGPUFamilyApple11` in the macOS 27.2 SDK. The probe builds each family
    /// from its raw value, so it also compiles with older SDKs that lack the
    /// newer constants, such as the macOS 26 SDK in CI. Higher families are not
    /// queried.
    static let highestKnownAppleGPUFamily = 11

    static func probe(
        device: MTLDevice,
        operatingSystem: OperatingSystemVersion = ProcessInfo.processInfo.operatingSystemVersion
    ) -> GraphicsCapabilities {
        let release = [operatingSystem.majorVersion, operatingSystem.minorVersion, operatingSystem.patchVersion]
            .map(String.init)
            .joined(separator: ".")
        let families = (1...highestKnownAppleGPUFamily).filter { number in
            guard let family = MTLGPUFamily(rawValue: 1000 + number) else { return false }
            return device.supportsFamily(family)
        }

        let metal4: FeatureAvailability
        let frameInterpolation: FeatureAvailability
        let temporalDenoisedScaling: FeatureAvailability
        if #available(macOS 26.0, *) {
            metal4 = device.supportsFamily(.metal4)
                ? .available
                : .unavailable("This GPU does not report the Metal 4 family.")
            frameInterpolation = MTLFXFrameInterpolatorDescriptor.supportsDevice(device)
                ? .available
                : .unavailable("MetalFX reports that this GPU does not support frame interpolation.")
            temporalDenoisedScaling = MTLFXTemporalDenoisedScalerDescriptor.supportsDevice(device)
                ? .available
                : .unavailable("MetalFX reports that this GPU does not support denoised temporal scaling.")
        } else {
            let older = "requires macOS 26 or later; this Mac runs macOS \(release)."
            metal4 = .unavailable("Metal 4 \(older)")
            frameInterpolation = .unavailable("MetalFX frame interpolation \(older)")
            temporalDenoisedScaling = .unavailable("MetalFX denoised temporal scaling \(older)")
        }

        let temporalSupported = MTLFXTemporalScalerDescriptor.supportsDevice(device)
        var temporalRange: ClosedRange<Float>?
        if temporalSupported {
            let low = MTLFXTemporalScalerDescriptor.supportedInputContentMinScale(device: device)
            let high = MTLFXTemporalScalerDescriptor.supportedInputContentMaxScale(device: device)
            if low.isFinite, high.isFinite, low > 0, low <= high {
                temporalRange = low...high
            }
        }

        return GraphicsCapabilities(
            deviceName: device.name,
            registryID: device.registryID,
            operatingSystem: release,
            appleGPUFamilies: families,
            metal3: device.supportsFamily(.metal3)
                ? .available
                : .unavailable("This GPU does not report the Metal 3 family."),
            metal4: metal4,
            hasUnifiedMemory: device.hasUnifiedMemory,
            recommendedMaxWorkingSetSize: device.recommendedMaxWorkingSetSize,
            maxBufferLength: device.maxBufferLength,
            spatialScaling: MTLFXSpatialScalerDescriptor.supportsDevice(device)
                ? .available
                : .unavailable("MetalFX reports that this GPU does not support spatial scaling."),
            temporalScaling: temporalSupported
                ? .available
                : .unavailable("MetalFX reports that this GPU does not support temporal scaling."),
            temporalInputScaleRange: temporalRange,
            frameInterpolation: frameInterpolation,
            temporalDenoisedScaling: temporalDenoisedScaling
        )
    }

    /// One line per capability, for diagnostics and the first-run report.
    var summaryLines: [String] {
        func line(_ name: String, _ availability: FeatureAvailability) -> String {
            switch availability {
            case .available: "\(name): supported"
            case .unavailable(let reason): "\(name): unavailable. \(reason)"
            }
        }
        let families = appleGPUFamilies.isEmpty
            ? "none reported"
            : appleGPUFamilies.map { "Apple\($0)" }.joined(separator: ", ")
        var lines = [
            "Metal device: \(deviceName)",
            "macOS: \(operatingSystem)",
            "Apple GPU families: \(families)",
            line("Metal 3", metal3),
            line("Metal 4", metal4),
            "Unified memory: \(hasUnifiedMemory ? "yes" : "no")",
            "Recommended working set: \(ByteCountFormatter.string(fromByteCount: Int64(clamping: recommendedMaxWorkingSetSize), countStyle: .memory))",
            line("MetalFX spatial scaling", spatialScaling),
            line("MetalFX temporal scaling", temporalScaling),
        ]
        if let range = temporalInputScaleRange {
            lines.append(String(format: "MetalFX temporal scale range: %.2f to %.2f", range.lowerBound, range.upperBound))
        }
        lines.append(line("MetalFX frame interpolation", frameInterpolation))
        lines.append(line("MetalFX denoised temporal scaling", temporalDenoisedScaling))
        return lines
    }
}
