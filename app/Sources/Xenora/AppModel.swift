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

/// Persisted audio environment choices (stable docs/configuration.md vars).
/// nil means "inherit the launch environment"; a set value is passed only to
/// subprocesses the app creates (program runs and tools), never written back
/// into the app's own environment.
@MainActor
@Observable
final class AudioSettingsStore {
    private let defaults: UserDefaults
    var onChange: (@MainActor () -> Void)?

    var output: String? {
        didSet { persist(); onChange?() }
    }

    var interpolation: String? {
        didSet { persist(); onChange?() }
    }

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        output = defaults.string(forKey: "AudioOutputSetting")
        interpolation = defaults.string(forKey: "AudioInterpolationSetting")
    }

    private func persist() {
        if let output { defaults.set(output, forKey: "AudioOutputSetting") }
        else { defaults.removeObject(forKey: "AudioOutputSetting") }
        if let interpolation { defaults.set(interpolation, forKey: "AudioInterpolationSetting") }
        else { defaults.removeObject(forKey: "AudioInterpolationSetting") }
    }

    func settings() -> AudioOutputSettings {
        AudioOutputSettings(output: output, interpolation: interpolation)
    }

    func overrides() -> [String: String] { settings().environmentOverrides() }
}

@MainActor
@Observable
final class ManifestEnvironmentStore {
    static let key = "CLIFlagEnvironmentV1"
    private let defaults: UserDefaults
    var onChange: (@MainActor () -> Void)?
    /// One state per environment option, keyed by manifest id.
    var values: [String: ManifestOptionValue] {
        didSet { persist(); onChange?() }
    }

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        if let data = defaults.data(forKey: Self.key),
           let decoded = try? JSONDecoder().decode([String: ManifestOptionValue].self, from: data) {
            values = decoded
        } else {
            values = [:]
        }
    }

    private func persist() {
        guard let data = try? JSONEncoder().encode(values) else { return }
        defaults.set(data, forKey: Self.key)
    }

    /// The child-process environment overrides for the current values.
    func environment() -> [String: String] {
        CLIFlagCatalog.shared.environment(for: values)
    }

    func reset() {
        values = [:]
    }
}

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
    let launchProfiles: LaunchProfileStore
    let audioSettings: AudioSettingsStore
    /// Manifest-driven environment switches shared by runs and bundled tools.
    let manifestEnvironment: ManifestEnvironmentStore
    let tools: BundledToolModel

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
        launchProfiles = LaunchProfileStore(defaults: defaults)
        let audioStore = AudioSettingsStore(defaults: defaults)
        audioSettings = audioStore
        let manifestStore = ManifestEnvironmentStore(defaults: defaults)
        manifestEnvironment = manifestStore
        tools = BundledToolModel()
        let refreshEnvironment: @MainActor @Sendable () -> Void = {
            [weak programRun, weak tools = self.tools, weak audioStore, weak manifestStore] in
            guard let audioStore, let manifestStore else { return }
            let overrides = audioStore.overrides()
                .merging(manifestStore.environment()) { _, new in new }
            programRun?.environmentOverrides = overrides
            tools?.environmentOverrides = overrides
        }
        refreshEnvironment()
        audioStore.onChange = refreshEnvironment
        manifestStore.onChange = refreshEnvironment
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

    /// Stop any in-flight program run so quitting the app leaves no orphan
    /// worker: the token sends SIGTERM, then SIGKILL after a grace period.
    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        app.programRun.stop()
        app.tools.cancel()
        return .terminateNow
    }
}
