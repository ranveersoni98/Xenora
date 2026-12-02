// SPDX-License-Identifier: GPL-3.0-or-later
//
// Ownership of the app's long-lived state, and which state each part of the
// main window observes.

import AppKit
import CXenora
import Foundation
import Observation
import SwiftUI
import Testing
@testable import Xenora

/// Records whether an Observation change handler ran.
@MainActor
private final class ChangeFlag {
    var changed = false
}

@MainActor
private func tracksChange(of body: () -> Void, after mutate: () -> Void) -> Bool {
    let flag = ChangeFlag()
    withObservationTracking(body) {
        MainActor.assumeIsolated { flag.changed = true }
    }
    mutate()
    return flag.changed
}

@MainActor
struct AppModelTests {
    let suite = "xenora-app-model-\(UUID().uuidString)"
    let defaults: UserDefaults
    let probe = RuntimeProbe(abiVersion: XENORA_ABI_VERSION, status: Int32(XENORA_OK), sections: 3, entryRVA: 0x1000)

    init() throws {
        defaults = try #require(UserDefaults(suiteName: suite))
    }

    private func makeApp(
        reader: @escaping @Sendable (URL) -> InspectionResult = { _ in
            InspectionResult(status: Int32(XENORA_OK), report: "inspected", compatJSON: nil)
        }
    ) -> AppModel {
        let directory = URL(fileURLWithPath: NSTemporaryDirectory())
            .appendingPathComponent("xenora-app-model-library-\(UUID().uuidString)", isDirectory: true)
        return AppModel(
            defaults: defaults,
            runtime: probe,
            capabilities: nil,
            inspectionReader: reader,
            library: LibraryModel(store: LibraryStore(directory: directory), autoload: false)
        )
    }

    private func waitForInspection(_ model: InspectionModel) async throws {
        let deadline = ContinuousClock.now + .seconds(10)
        while model.busy {
            guard ContinuousClock.now < deadline else { throw CancellationError() }
            try await Task.sleep(for: .milliseconds(5))
        }
    }

    @Test func settingsAreReadFromAndWrittenToTheGivenDefaults() throws {
        defer { defaults.removePersistentDomain(forName: suite) }
        var stored = GraphicsSettings()
        stored.presentationUpscaling = .metalFXSpatial
        defaults.set(try JSONEncoder().encode(stored), forKey: GraphicsSettingsStore.key)
        defaults.set(true, forKey: HudSettings.key)

        let app = makeApp()
        #expect(app.graphics.settings.presentationUpscaling == .metalFXSpatial)
        #expect(app.hud.enabled)

        app.hud.enabled = false
        app.graphics.settings.presentationUpscaling = .automatic
        #expect(defaults.object(forKey: HudSettings.key) as? Bool == false)
        let reopened = AppModel(defaults: defaults, runtime: probe, capabilities: nil)
        #expect(reopened.graphics.settings.presentationUpscaling == .automatic)
        #expect(!reopened.hud.enabled)
    }

    @Test func theInjectedRuntimeProbeIsUsed() {
        defer { defaults.removePersistentDomain(forName: suite) }
        let app = makeApp()
        #expect(app.runtime.sections == 3)
        #expect(app.runtime.connected)
        #expect(app.capabilities == nil)
    }

    @Test func selectingAFileClearsThePreviousFilesProgramRun() async throws {
        defer { defaults.removePersistentDomain(forName: suite) }
        let app = makeApp()
        app.programRun.guestEnvironment = [GuestEnvironmentEntry(name: "MODE", value: "fast")]
        app.programRun.guestFilePath = #"C:\out.txt"#

        app.inspection.inspect(URL(fileURLWithPath: "/tmp/xenora-app-model/first.exe"))
        #expect(app.programRun.guestEnvironment.isEmpty)
        #expect(app.programRun.guestFilePath.isEmpty)
        try await waitForInspection(app.inspection)
        #expect(app.inspection.report == "inspected")
        #expect(app.inspection.fileName == "first.exe")
    }

    @Test func filesOpenedFromFinderReachTheAppModel() async throws {
        defer { defaults.removePersistentDomain(forName: suite) }
        let app = makeApp()
        let delegate = AppDelegate(app: app)
        let first = URL(fileURLWithPath: "/tmp/xenora-app-model/opened.exe")
        let second = URL(fileURLWithPath: "/tmp/xenora-app-model/ignored.exe")
        delegate.application(NSApplication.shared, open: [first, second])
        #expect(app.inspection.url == first)
        try await waitForInspection(app.inspection)
        #expect(app.inspection.report == "inspected")
    }

    @Test func theMainWindowBodyDoesNotObserveSectionState() {
        defer { defaults.removePersistentDomain(forName: suite) }
        let app = makeApp()
        let changed = tracksChange(of: { _ = ContentView(app: app).body }, after: {
            app.frameLoop.frameId = 7
            app.frameLoop.completed = 3
            app.frameLoop.state = UInt32(XENORA_LOOP_RUNNING)
            app.frameLoop.errorMessage = "frame-loop failure"
            app.fixtures.running = true
            app.fixtures.frameMs = 1.5
            app.hud.enabled.toggle()
            app.programRun.guestFilePath = "changed"
        })
        #expect(!changed, "a section's update would redraw the whole main window")
    }

    @Test func theMainWindowBodyObservesTheSelection() {
        defer { defaults.removePersistentDomain(forName: suite) }
        let app = makeApp()
        #expect(tracksChange(of: { _ = ContentView(app: app).body }, after: {
            app.inspection.url = URL(fileURLWithPath: "/tmp/xenora-app-model/selected.exe")
        }))
    }

    @Test func eachSectionObservesItsOwnModel() {
        defer { defaults.removePersistentDomain(forName: suite) }
        let app = makeApp()
        let loopSection = { _ = FrameLoopSection(loop: app.frameLoop, hud: app.hud, connected: true).body }
        #expect(tracksChange(of: loopSection, after: { app.frameLoop.errorMessage = "failed" }))
        #expect(!tracksChange(of: loopSection, after: { app.fixtures.running = true }))

        let fixtureSection = { _ = TrustedFixtureSection(model: app.fixtures, hud: app.hud, connected: true).body }
        #expect(tracksChange(of: fixtureSection, after: { app.fixtures.runningTextured = true }))
        #expect(!tracksChange(of: fixtureSection, after: { app.frameLoop.errorMessage = "again" }))
    }
}

struct NulTerminatedStringTests {
    @Test func decodingStopsAtTheFirstNul() {
        #expect(String(nulTerminated: [72, 105, 0, 33, 0]) == "Hi")
    }

    @Test func aBufferWithoutNulIsDecodedWhole() {
        #expect(String(nulTerminated: [72, 105]) == "Hi")
        #expect(String(nulTerminated: []) == "")
    }

    @Test func invalidUTF8IsReplaced() {
        #expect(String(nulTerminated: [CChar(bitPattern: 0xFF), 65, 0]) == "\u{FFFD}A")
    }
}
