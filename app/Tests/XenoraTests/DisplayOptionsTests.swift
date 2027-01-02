// SPDX-License-Identifier: GPL-3.0-or-later

import Testing
@testable import Xenora

struct DisplayOptionsTests {
    @Test func refreshSummaryUsesReciprocalIntervals() {
        #expect(DisplayRefresh.summary(minimum: 1 / 120, maximum: 1 / 48)
            == "48.0–120.0 Hz · possible VRR (>5%)")
        #expect(DisplayRefresh.summary(minimum: .nan, maximum: 1) == "Refresh range unknown")
    }

    @Test func drawableFitUsesTheFreeSample() {
        #expect(DrawableMemory.fit(bytes: 1_048_576, free: 1_048_576) == "Fits within 1.0 MiB currently free")
        #expect(DrawableMemory.fit(bytes: 1_048_577, free: 1_048_576) == "Exceeds 1.0 MiB currently free")
        #expect(DrawableMemory.fit(bytes: 1, free: nil) == "Free memory unknown")
    }

    @Test func stickRespectsDigitalDirectionsAndIgnoresDrift() {
        let snapshot = ControllerSnapshot(buttons: LiveGuestInputState.left, x: 1, y: -1,
                                          leftTrigger: 0, rightTrigger: 0)
        #expect(LiveGuestInputState.fromController(snapshot).word == 10)
        let drift = ControllerSnapshot(buttons: 0, x: -0.1, y: 0.1, leftTrigger: 0, rightTrigger: 0)
        #expect(LiveGuestInputState.fromController(drift).word == 0)
    }

    @Test func refreshThreshold() {
        #expect(DisplayRefresh.variable(minimumInterval: 1, maximumInterval: 1.05) == false)
        #expect(DisplayRefresh.variable(minimumInterval: 1, maximumInterval: 1.051) == true)
        #expect(DisplayRefresh.variable(minimumInterval: 0, maximumInterval: 1) == nil)
        #expect(DisplayRefresh.variable(minimumInterval: 1, maximumInterval: .infinity) == nil)
        #expect(DisplayRefresh.variable(minimumInterval: 2, maximumInterval: 1) == nil)
    }

    @Test func fullscreenPool() {
        var options = LaunchConfiguration()
        options.presentWindow = true
        #expect(options.fullscreenPoolBytes(pixelWidth: 3840, pixelHeight: 2160) == nil)
        options.fullscreen = true
        #expect(options.fullscreenPoolBytes(pixelWidth: 3840, pixelHeight: 2160) == 99_532_800)
        #expect(options.fullscreenPoolBytes(pixelWidth: .max, pixelHeight: 2) == nil)
        #expect(options.fullscreenPoolBytes(pixelWidth: .max, pixelHeight: 1) == nil)
        #expect(options.arguments() == ["--present-window", "--fullscreen"])
    }

    @Test func touchpadClickSharesBack() {
        #expect(XInputButtonBits.backButton(options: false, dualSenseClick: true) == 0x20)
        #expect(XInputButtonBits.backButton(options: true, dualSenseClick: true) == 0x20)
        #expect(XInputButtonBits.backButton(options: false, dualSenseClick: false) == 0)
    }
}
