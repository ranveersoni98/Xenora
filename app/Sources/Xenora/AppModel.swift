// SPDX-License-Identifier: GPL-3.0-or-later
//
// The app's long-lived state and who owns it.
//
// `AppDelegate` creates one `AppModel` per launch, and every scene reads its
// models from there. Before, these models were reached through `shared`
// singletons and stored properties of the `App` value, and `ContentView`
// created a runtime session for the probe every time it was initialized.
//
// Models that belong to one window stay with that window: each main window owns
// its authored PE session panel, and the Guest Presentation window owns its
// live session. See docs/app/architecture.md.

import AppKit
import Foundation

@MainActor
final class AppModel {
    /// The runtime library's interface check, made once per launch.
    let runtime: RuntimeProbe
    /// What the Metal device and macOS release support; `nil` without a Metal device.
    let capabilities: GraphicsCapabilities?
    let graphics: GraphicsSettingsStore
    let hud: HudSettings
    /// Read-only inspection of the file the user selected.
    let inspection: InspectionModel
    /// Running the inspected executable.
    let programRun: ProgramRunModel
    /// The trusted and textured fixture runs.
    let fixtures: FrameModel
    let frameLoop: FrameLoopModel
    let audio: AudioVfsPlaybackModel
    /// The persistent local application library.
    let library: LibraryModel

    init(
        defaults: UserDefaults = .standard,
        runtime: RuntimeProbe? = nil,
        capabilities: GraphicsCapabilities? = GraphicsCapabilities.systemDefault,
        inspectionReader: @escaping @Sendable (URL) -> InspectionResult = InspectionModel.run,
        programRun: ProgramRunModel? = nil,
        frameLoop: FrameLoopModel? = nil,
        audio: AudioVfsPlaybackModel? = nil,
        library: LibraryModel? = nil
    ) {
        self.runtime = runtime ?? RuntimeProbe.run()
        self.capabilities = capabilities
        graphics = GraphicsSettingsStore(defaults: defaults)
        hud = HudSettings(defaults: defaults)
        let library = library ?? LibraryModel()
        self.library = library
        let programRun = programRun ?? ProgramRunModel(onFinish: { url, result in
            library.recordLaunch(for: url, result: result)
        })
        self.programRun = programRun
        // A new selection replaces the executable a previous run used.
        inspection = InspectionModel(reader: inspectionReader, selectionWillChange: { programRun.clear() })
        fixtures = FrameModel()
        self.frameLoop = frameLoop ?? FrameLoopModel()
        self.audio = audio ?? AudioVfsPlaybackModel.playingFixturePreview()
    }
}

/// Owns the `AppModel`. SwiftUI creates the delegate once, before any scene,
/// so files opened from Finder at launch reach the same model the windows use.
@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    let app: AppModel

    init(app: AppModel) {
        self.app = app
        super.init()
    }

    override convenience init() {
        self.init(app: AppModel())
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        guard let url = urls.first else { return }
        app.inspection.inspect(url)
    }
}
