// SPDX-License-Identifier: GPL-3.0-or-later

import Testing
@testable import Xenora

struct DisplayOptionsTests {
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
