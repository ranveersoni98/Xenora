// SPDX-License-Identifier: GPL-3.0-or-later
//
// CPU-only checks of the scaling decision, quality presets, aspect fitting and
// graphics settings persistence. Expected values are written out by hand.

import Foundation
import Testing
@testable import Xenora

private func capabilities(spatial: FeatureAvailability = .available) -> GraphicsCapabilities {
    GraphicsCapabilities(
        deviceName: "Synthetic test device",
        registryID: 1,
        operatingSystem: "27.2.1",
        appleGPUFamilies: [1, 2, 3, 4, 5, 6, 7],
        metal3: .available,
        metal4: .available,
        hasUnifiedMemory: true,
        recommendedMaxWorkingSetSize: 1 << 30,
        maxBufferLength: 1 << 30,
        spatialScaling: spatial,
        temporalScaling: .available,
        temporalInputScaleRange: 1...3,
        frameInterpolation: .available,
        temporalDenoisedScaling: .available
    )
}

private let guest = PixelSize(width: 256, height: 256)
private let window = PixelSize(width: 1400, height: 1400)

struct PresentationScalingPlanTests {
    @Test func offAlwaysFiltersConventionallyWithoutANote() {
        let plan = PresentationScalingPlan.resolve(
            requested: .off, input: guest, output: window, capabilities: capabilities())
        #expect(plan.path == .conventional)
        #expect(plan.note == nil)
        #expect(plan.workload == .presentationOnly)
    }

    @Test(arguments: [UpscalingMode.automatic, .metalFXSpatial])
    func supportedEnlargementUsesMetalFXSpatial(mode: UpscalingMode) {
        let plan = PresentationScalingPlan.resolve(
            requested: mode, input: guest, output: window, capabilities: capabilities())
        #expect(plan.path == .metalFXSpatial)
        #expect(plan.note == nil)
        #expect(plan.workload == .presentationOnly)
        #expect(plan.summary == "MetalFX spatial 256×256 → 1400×1400")
    }

    @Test func unsupportedDeviceFallsBackWithTheDeviceReason() {
        let reason = "MetalFX reports that this GPU does not support spatial scaling."
        let plan = PresentationScalingPlan.resolve(
            requested: .metalFXSpatial, input: guest, output: window,
            capabilities: capabilities(spatial: .unavailable(reason)))
        #expect(plan.path == .conventional)
        #expect(plan.note?.hasPrefix(reason) == true)
    }

    @Test func noMetalDeviceFallsBack() {
        let plan = PresentationScalingPlan.resolve(
            requested: .automatic, input: guest, output: window, capabilities: nil)
        #expect(plan.path == .conventional)
        #expect(plan.note == "No Metal device is available.")
    }

    @Test(arguments: [
        PixelSize(width: 256, height: 256),   // same size
        PixelSize(width: 128, height: 128),   // smaller
        PixelSize(width: 512, height: 200),   // smaller on one axis
    ])
    func metalFXOnlyEnlarges(output: PixelSize) {
        let plan = PresentationScalingPlan.resolve(
            requested: .metalFXSpatial, input: guest, output: output, capabilities: capabilities())
        #expect(plan.path == .conventional)
        #expect(plan.note?.contains("only enlarges") == true)
    }

    @Test func oversizedOutputFallsBack() {
        let plan = PresentationScalingPlan.resolve(
            requested: .metalFXSpatial, input: guest,
            output: PixelSize(width: 16_385, height: 300), capabilities: capabilities())
        #expect(plan.path == .conventional)
        #expect(plan.note?.contains("16384-pixel texture limit") == true)
    }

    @Test func liveResizeFiltersConventionallyUntilResizingEnds() {
        let plan = PresentationScalingPlan.resolve(
            requested: .metalFXSpatial, input: guest, output: window,
            capabilities: capabilities(), liveResize: true)
        #expect(plan.path == .conventional)
        #expect(plan.note?.contains("resized") == true)
    }

    @Test func emptyInputOrOutputIsNotScaled() {
        for (input, output) in [(PixelSize(width: 0, height: 4), window), (guest, PixelSize(width: 9, height: 0))] {
            let plan = PresentationScalingPlan.resolve(
                requested: .metalFXSpatial, input: input, output: output, capabilities: capabilities())
            #expect(plan.path == .conventional)
            #expect(plan.note == "There is no frame or view area to scale.")
        }
    }

    @Test func temporalWithoutDepthAndMotionUsesSpatialAndSaysWhy() {
        let plan = PresentationScalingPlan.resolve(
            requested: .metalFXTemporal, input: guest, output: window, capabilities: capabilities())
        #expect(plan.path == .metalFXSpatial)
        #expect(plan.note?.contains("depth, motion vectors and jitter offsets") == true)
        #expect(plan.note?.contains("Using spatial scaling instead.") == true)
    }

    @Test func temporalOnAnUnsupportedDeviceExplainsBothFallbacks() {
        let plan = PresentationScalingPlan.resolve(
            requested: .metalFXTemporal, input: guest, output: window,
            capabilities: capabilities(spatial: .unavailable("No spatial.")))
        #expect(plan.path == .conventional)
        #expect(plan.note?.contains("Using spatial scaling instead.") == true)
        #expect(plan.note?.contains("No spatial. Using conventional filtering.") == true)
    }

    @Test func aStageFailureStaysVisible() {
        let plan = PresentationScalingPlan.resolve(
            requested: .metalFXSpatial, input: guest, output: window, capabilities: capabilities())
            .fallingBack(because: "MetalFX could not create a spatial scaler.")
        #expect(plan.path == .conventional)
        #expect(plan.note == "MetalFX could not create a spatial scaler. Using conventional filtering.")
    }
}

struct UpscalingQualityTests {
    @Test func presetRatiosAreDocumentedValues() {
        #expect(UpscalingQuality.allCases.map(\.outputToRenderRatio) == [1.3, 1.5, 1.7, 2.0, 3.0])
    }

    @Test func renderSizesFor1080pOutput() {
        let output = PixelSize(width: 1920, height: 1080)
        let sizes = UpscalingQuality.allCases.map {
            UpscalingQuality.renderSize(forOutput: output, ratio: $0.outputToRenderRatio)
        }
        // 1920/1.3 = 1476.9, 1080/1.3 = 830.8; 1920/1.7 = 1129.4, 1080/1.7 = 635.3.
        #expect(sizes == [
            PixelSize(width: 1477, height: 831),
            PixelSize(width: 1280, height: 720),
            PixelSize(width: 1129, height: 635),
            PixelSize(width: 960, height: 540),
            PixelSize(width: 640, height: 360),
        ])
    }

    @Test func renderSizeNeverDropsBelowOnePixel() {
        #expect(UpscalingQuality.renderSize(forOutput: PixelSize(width: 1, height: 2), ratio: 3)
                == PixelSize(width: 1, height: 1))
    }

    @Test(arguments: [0.99, 3.01, 0, -1, .nan, .infinity])
    func customRatiosOutsideTheRangeAreRefused(ratio: Double) {
        #expect(UpscalingQuality.renderSize(forOutput: PixelSize(width: 100, height: 100), ratio: ratio) == nil)
    }

    @Test func emptyOutputHasNoRenderSize() {
        #expect(UpscalingQuality.renderSize(forOutput: PixelSize(width: 0, height: 100), ratio: 2) == nil)
    }
}

struct AspectFitPixelsTests {
    @Test func squareFrameInAWideDrawableIsPillarboxed() {
        let fit = GuestSurfaceRenderer.aspectFitPixels(
            content: PixelSize(width: 256, height: 256), into: PixelSize(width: 1800, height: 1400))
        #expect(fit.x == 200 && fit.y == 0)
        #expect(fit.size == PixelSize(width: 1400, height: 1400))
    }

    @Test func wideFrameInASquareDrawableIsLetterboxed() {
        // 320×200 scaled by 1000/320 = 3.125 gives 1000×625, centered at y = 187.
        let fit = GuestSurfaceRenderer.aspectFitPixels(
            content: PixelSize(width: 320, height: 200), into: PixelSize(width: 1000, height: 1000))
        #expect(fit.x == 0 && fit.y == 187)
        #expect(fit.size == PixelSize(width: 1000, height: 625))
    }

    @Test func emptySizesFitNothing() {
        let fit = GuestSurfaceRenderer.aspectFitPixels(
            content: PixelSize(width: 0, height: 10), into: PixelSize(width: 100, height: 100))
        #expect(fit.size.isEmpty)
    }
}

struct GraphicsSettingsTests {
    private func json(_ text: String) -> Data { Data(text.utf8) }

    @Test func nothingStoredGivesDefaults() {
        let (settings, result) = GraphicsSettings.decode(nil)
        #expect(settings == GraphicsSettings())
        #expect(settings.presentationUpscaling == .off)
        #expect(result == .defaults)
        #expect(result.message == nil)
    }

    @Test func storedVersionOneLoads() {
        let (settings, result) = GraphicsSettings.decode(
            json(#"{"schemaVersion":1,"presentationUpscaling":"metalFXSpatial"}"#))
        #expect(settings.presentationUpscaling == .metalFXSpatial)
        #expect(result == .loaded)
    }

    @Test func anUnknownModeResetsOnlyThatField() {
        let (settings, result) = GraphicsSettings.decode(
            json(#"{"schemaVersion":1,"presentationUpscaling":"quantumScaler"}"#))
        #expect(settings.presentationUpscaling == .off)
        #expect(result == .loaded)
    }

    @Test func aNewerSchemaIsNotUsed() {
        let (settings, result) = GraphicsSettings.decode(
            json(#"{"schemaVersion":2,"presentationUpscaling":"metalFXSpatial"}"#))
        #expect(settings == GraphicsSettings())
        #expect(result == .newerSchema(2))
        #expect(result.message?.contains("newer Xenora") == true)
    }

    @Test(arguments: [#"not json"#, #"{"presentationUpscaling":"off"}"#, #"{"schemaVersion":0}"#])
    func unreadableSettingsGiveDefaults(text: String) {
        let (settings, result) = GraphicsSettings.decode(json(text))
        #expect(settings == GraphicsSettings())
        guard case .unreadable = result else {
            Issue.record("expected unreadable, got \(result)")
            return
        }
    }

    @MainActor
    @Test func storeRoundTripsThroughDefaults() throws {
        let suite = "xenora-graphics-settings-\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }

        let store = GraphicsSettingsStore(defaults: defaults)
        #expect(store.loadResult == .defaults)
        store.settings.presentationUpscaling = .automatic

        let reopened = GraphicsSettingsStore(defaults: defaults)
        #expect(reopened.loadResult == .loaded)
        #expect(reopened.settings.presentationUpscaling == .automatic)

        reopened.resetToDefaults()
        #expect(GraphicsSettingsStore(defaults: defaults).settings == GraphicsSettings())
    }

    @MainActor
    @Test func storeNeverOverwritesNewerSettings() throws {
        let suite = "xenora-graphics-settings-\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let newer = json(#"{"schemaVersion":7,"presentationUpscaling":"automatic","futureField":true}"#)
        defaults.set(newer, forKey: GraphicsSettingsStore.key)

        let store = GraphicsSettingsStore(defaults: defaults)
        #expect(store.loadResult == .newerSchema(7))
        store.settings.presentationUpscaling = .metalFXSpatial
        #expect(store.settings.presentationUpscaling == .metalFXSpatial)
        #expect(defaults.data(forKey: GraphicsSettingsStore.key) == newer)
    }
}
