// SPDX-License-Identifier: GPL-3.0-or-later
//
// The capability probe on the real default Metal device. Expected answers are
// taken from Apple's support queries directly, so a wrong mapping in the probe
// shows up as a disagreement.

import Foundation
import Metal
import MetalFX
import Testing
@testable import Xenora

@Suite(.enabled(if: MTLCreateSystemDefaultDevice() != nil, "needs a Metal device"))
struct GraphicsCapabilitiesTests {
    let device: MTLDevice
    let capabilities: GraphicsCapabilities

    init() throws {
        device = try #require(MTLCreateSystemDefaultDevice())
        capabilities = GraphicsCapabilities.probe(device: device)
    }

    @Test func deviceIdentityMatchesMetal() {
        #expect(capabilities.deviceName == device.name)
        #expect(!capabilities.deviceName.isEmpty)
        #expect(capabilities.registryID == device.registryID)
        #expect(capabilities.hasUnifiedMemory == device.hasUnifiedMemory)
        #expect(capabilities.recommendedMaxWorkingSetSize == device.recommendedMaxWorkingSetSize)
    }

    @Test func operatingSystemIsTheRunningRelease() {
        let version = ProcessInfo.processInfo.operatingSystemVersion
        #expect(capabilities.operatingSystem
                == "\(version.majorVersion).\(version.minorVersion).\(version.patchVersion)")
    }

    @Test func appleFamiliesMatchSupportsFamily() throws {
        // `MTLGPUFamilyApple11 = 1011` in MTLDevice.h of the macOS 27.2 SDK. The
        // macOS 26 SDK that CI builds with has no `.apple11` constant, so the
        // value is spelled out. The other families use Apple's named constants.
        let apple11 = try #require(MTLGPUFamily(rawValue: 1011))
        let expected = [MTLGPUFamily.apple1, .apple2, .apple3, .apple4, .apple5, .apple6, .apple7,
                        .apple8, .apple9, .apple10, apple11]
            .filter { device.supportsFamily($0) }
            .map { $0.rawValue - 1000 }
        #expect(capabilities.appleGPUFamilies == expected)
        #expect(capabilities.highestAppleGPUFamily == expected.last)
    }

    @Test func metalFXAnswersMatchTheDescriptorQueries() {
        #expect(capabilities.spatialScaling.isAvailable == MTLFXSpatialScalerDescriptor.supportsDevice(device))
        #expect(capabilities.temporalScaling.isAvailable == MTLFXTemporalScalerDescriptor.supportsDevice(device))
        if #available(macOS 26.0, *) {
            #expect(capabilities.frameInterpolation.isAvailable
                    == MTLFXFrameInterpolatorDescriptor.supportsDevice(device))
            #expect(capabilities.temporalDenoisedScaling.isAvailable
                    == MTLFXTemporalDenoisedScalerDescriptor.supportsDevice(device))
            #expect(capabilities.metal4.isAvailable == device.supportsFamily(.metal4))
        } else {
            #expect(capabilities.frameInterpolation.reason?.contains("macOS 26") == true)
            #expect(capabilities.metal4.reason?.contains("macOS 26") == true)
        }
    }

    @Test func temporalScaleRangeComesFromMetalFX() throws {
        guard capabilities.temporalScaling.isAvailable else {
            #expect(capabilities.temporalInputScaleRange == nil)
            return
        }
        let range = try #require(capabilities.temporalInputScaleRange)
        #expect(range.lowerBound == MTLFXTemporalScalerDescriptor.supportedInputContentMinScale(device: device))
        #expect(range.upperBound == MTLFXTemporalScalerDescriptor.supportedInputContentMaxScale(device: device))
    }

    @Test func everyUnavailableFeatureExplainsWhy() {
        let features = [capabilities.metal3, capabilities.metal4, capabilities.spatialScaling,
                        capabilities.temporalScaling, capabilities.frameInterpolation,
                        capabilities.temporalDenoisedScaling]
        for feature in features where !feature.isAvailable {
            #expect(feature.reason?.isEmpty == false)
        }
        #expect(capabilities.summaryLines.first == "Metal device: \(device.name)")
    }
}
