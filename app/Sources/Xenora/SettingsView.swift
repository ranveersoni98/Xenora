// SPDX-License-Identifier: GPL-3.0-or-later
//
// The Settings window (⌘,): a system-settings-style split layout. Panes are
// General plus one per manifest group (Graphics, Audio, Input, Threads,
// Diagnostics) and an Advanced pane driven entirely by cli-flags.json.
// Environment controls apply to subprocesses the app creates; the app's own
// environment is never written.

import SwiftUI

enum XenoraSettingsSection: String, CaseIterable, Identifiable, Hashable {
    case general
    case graphics
    case audio
    case input
    case threads
    case diagnostics
    case advanced

    var id: String { rawValue }

    var title: String {
        switch self {
        case .general: return "General"
        case .graphics: return "Graphics"
        case .audio: return "Audio"
        case .input: return "Input"
        case .threads: return "Threads"
        case .diagnostics: return "Diagnostics"
        case .advanced: return "Advanced"
        }
    }

    var symbol: String {
        if let group = CLIFlagCatalog.shared.group(rawValue) {
            return group.symbol
        }
        switch self {
        case .general: return "gearshape"
        case .advanced: return "slider.horizontal.3"
        default: return "questionmark.circle"
        }
    }
}

/// Settings window (⌘,). The sidebar mirrors System Settings; the detail panes
/// are grouped forms.
struct XenoraSettingsView: View {
    let app: AppModel
    @ViewState private var selection: XenoraSettingsSection?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    init(app: AppModel, initialSection: XenoraSettingsSection = .general) {
        self.app = app
        _selection = State(initialValue: initialSection)
    }

    var body: some View {
        NavigationSplitView {
            List(XenoraSettingsSection.allCases, selection: $selection) { section in
                Label(section.title, systemImage: section.symbol)
                    .tag(section)
            }
            .listStyle(.sidebar)
            .navigationSplitViewColumnWidth(min: 170, ideal: 190, max: 230)
        } detail: {
            Group {
                switch selection ?? .general {
                case .general:
                    GeneralSettingsPane(app: app)
                case .graphics:
                    GraphicsSettingsPane(app: app)
                case .audio:
                    AudioSettingsPane(app: app)
                case .input, .threads, .diagnostics:
                    ManifestSettingsPane(app: app, section: selection ?? .general)
                case .advanced:
                    AdvancedSettingsPane(app: app)
                }
            }
            .navigationTitle((selection ?? .general).title)
        }
        .frame(minWidth: 780, minHeight: 540)
        .animation(reduceMotion ? nil : .snappy(duration: 0.2), value: selection)
    }
}

/// App-wide settings that are not CLI options: HUD, capabilities, helpers.
private struct GeneralSettingsPane: View {
    let app: AppModel

    var body: some View {
        Form {
            Section {
                Toggle("Show Metal HUD", isOn: Bindable(app.hud).enabled)
                Text("The HUD overlays the Metal device, frame size, counters and host-measured timings on guest frames.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } header: {
                Label("Display", systemImage: "rectangle.on.rectangle")
            }

            Section {
                if let capabilities = app.capabilities {
                    ForEach(capabilities.summaryLines, id: \.self) { line in
                        Text(line).font(.caption)
                    }
                } else {
                    Text("No Metal device was detected at launch.")
                        .font(.caption).foregroundStyle(.secondary)
                }
            } header: {
                Label("Host capabilities", systemImage: "memorychip")
            }

            Section {
                LabeledContent("xenora-cli", value: BundledTools.cli()?.path ?? "not found")
                LabeledContent("xenora-pe-session", value: BundledTools.peSession()?.path ?? "not found")
                LabeledContent("xenora-session", value: BundledTools.session()?.path ?? "not found")
                LabeledContent("Launch profiles saved", value: "\(app.launchProfiles.profiles.count)")
                Text("Helpers resolve from $XENORA_CLI / $XENORA_PE_SESSION / $XENORA_SESSION when set, else next to the app executable.")
                    .font(.caption).foregroundStyle(.secondary)
            } header: {
                Label("Bundled helpers", systemImage: "wrench.and.screwdriver")
            }
        }
        .formStyle(.grouped)
    }
}

/// Hand-written graphics settings plus the manifest's graphics environment.
private struct GraphicsSettingsPane: View {
    let app: AppModel

    var body: some View {
        Form {
            Section {
                Picker("Guest presentation upscaling", selection: Bindable(app.graphics).settings.presentationUpscaling) {
                    Text("Off").tag(UpscalingMode.off)
                    Text("Automatic").tag(UpscalingMode.automatic)
                    Text("Spatial").tag(UpscalingMode.metalFXSpatial)
                    Text("Temporal").tag(UpscalingMode.metalFXTemporal)
                }
                Toggle("MetalFX Temporal Upscaling", isOn: Bindable(app.graphics).settings.metalfxTemporal)
                    .help("Same choice as the CLI's --metalfx temporal (off by default). Temporal scaling needs depth, motion vectors and jitter from the renderer; the guest presentation stream supplies color only, so the guest window falls back to spatial scaling and says why.")
                if let message = app.graphics.loadResult.message {
                    Text(message).font(.caption).foregroundStyle(.secondary)
                }
                Button("Reset graphics settings") { app.graphics.resetToDefaults() }
            } header: {
                Label("Presentation", systemImage: "display")
            }

            if let group = CLIFlagCatalog.shared.group(XenoraSettingsSection.graphics.rawValue) {
                ManifestSettingsSections(group: group, values: values)
            }
        }
        .formStyle(.grouped)
    }

    private var values: Binding<[String: ManifestOptionValue]> {
        Binding(get: { app.manifestEnvironment.values },
                set: { app.manifestEnvironment.values = $0 })
    }
}

/// Hand-written audio environment choices plus the manifest's audio entries.
private struct AudioSettingsPane: View {
    let app: AppModel

    var body: some View {
        Form {
            Section {
                Picker("Audio output", selection: audioOutputBinding) {
                    Text("Follow launch environment").tag("")
                    Text("Core Audio").tag("coreaudio")
                    Text("Offline (capture only)").tag("offline")
                }
                Picker("Interpolation", selection: audioInterpolationBinding) {
                    Text("Follow launch environment").tag("")
                    Text("Linear").tag("linear")
                    Text("Cubic").tag("cubic")
                }
                Text("Invalid values are reported by Doctor as a FAIL check; the app only offers the documented values.")
                    .font(.caption).foregroundStyle(.secondary)
            } header: {
                Label("Guest audio", systemImage: "speaker.wave.2")
            }

            if let group = CLIFlagCatalog.shared.group(XenoraSettingsSection.audio.rawValue) {
                ManifestSettingsSections(group: group, values: values)
            }
        }
        .formStyle(.grouped)
    }

    private var audioOutputBinding: Binding<String> {
        Binding(get: { app.audioSettings.output ?? "" },
                set: { app.audioSettings.output = $0.isEmpty ? nil : $0 })
    }

    private var audioInterpolationBinding: Binding<String> {
        Binding(get: { app.audioSettings.interpolation ?? "" },
                set: { app.audioSettings.interpolation = $0.isEmpty ? nil : $0 })
    }

    private var values: Binding<[String: ManifestOptionValue]> {
        Binding(get: { app.manifestEnvironment.values },
                set: { app.manifestEnvironment.values = $0 })
    }
}

/// One manifest group's environment options, rendered generically.
private struct ManifestSettingsPane: View {
    let app: AppModel
    let section: XenoraSettingsSection

    var body: some View {
        Form {
            if let group = CLIFlagCatalog.shared.group(section.rawValue) {
                ManifestSettingsSections(group: group, values: values)
            } else {
                Text("The CLI manifest does not declare this group.")
                    .foregroundStyle(.secondary)
            }
            Section {
                Text("Controls set environment variables for runs and bundled tools only. Unset means the CLI default.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
    }

    private var values: Binding<[String: ManifestOptionValue]> {
        Binding(get: { app.manifestEnvironment.values },
                set: { app.manifestEnvironment.values = $0 })
    }
}

/// Every manifest option that is not already shown in a group pane, plus the
/// searchable CLI reference.
private struct AdvancedSettingsPane: View {
    let app: AppModel

    private var catalog: CLIFlagCatalog { .shared }

    var body: some View {
        Form {
            Section {
                LabeledContent("Schema", value: "\(catalog.manifest?.schemaVersion ?? 0)")
                LabeledContent("Options", value: "\(catalog.options.count)")
                LabeledContent("Generated by", value: catalog.manifest?.generator ?? "unavailable")
                if let error = catalog.loadError {
                    Text(error).foregroundStyle(.red)
                }
            } header: {
                Label("CLI manifest", systemImage: "doc.badge.gearshape")
            } footer: {
                Text("The app renders this manifest generically. A new CLI flag appears here after scripts/generate-flags-manifest.py runs; the build fails when the checked-in manifest is stale.")
            }

            ForEach(catalog.groups(surface: .advanced)) { group in
                ManifestSettingsSections(group: group, surface: .advanced, values: values)
            }

            Section {
                Button("Reset environment overrides") { app.manifestEnvironment.reset() }
                Button("Reset launch options") { app.programRun.advanced.manifestOptions = nil }
            } header: {
                Label("Reset", systemImage: "arrow.counterclockwise")
            }

            CLIFlagReferenceView()
        }
        .formStyle(.grouped)
    }

    private var values: Binding<[String: ManifestOptionValue]> {
        Binding(get: { app.manifestEnvironment.values },
                set: { app.manifestEnvironment.values = $0 })
    }
}
