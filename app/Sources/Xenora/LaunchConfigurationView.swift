// SPDX-License-Identifier: GPL-3.0-or-later
//
// Advanced `xenora run` launch editors bound to ProgramRunModel.advanced.
// Only explicitly set options are emitted; defaults stay with the CLI.
// Validation mirrors crates/cli/src/runner.rs and blocks Run identically.

import AppKit
import SwiftUI
import UniformTypeIdentifiers

struct LaunchAdvancedView: View {
    @Bindable var model: ProgramRunModel
    let executableURL: URL?
    @State private var shaComputeError: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            traceRow
            Divider()
            gdkRow
            limitsRow
            Divider()
            presentationRow
            Divider()
            DisclosureGroup("Modules, COM servers & fixture data") {
                microsoftConfigRow
                provisionedRow
                comInprocRow
                fixtureDataRow
            }
            Divider()
            ManifestAdvancedEditor(values: manifestBinding)
            if let error = model.advancedError {
                Text(error).font(.callout).foregroundStyle(.red)
                    .accessibilityLabel("Launch validation error: \(error)")
            }
            if let shaComputeError {
                Text(shaComputeError).font(.caption).foregroundStyle(.red)
            }
            Text("Blank fields mean the CLI default applies. Some options rejected for embedded-fixture executables by the CLI itself (hosted-program options) still surface the worker's exit-2 message.")
                .font(.caption).foregroundStyle(.secondary)
        }
        .disabled(model.running)
    }

    private var traceRow: some View {
        Picker("Trace", selection: traceBinding) {
            Text("Follow Metal HUD").tag("follow")
            Text("On").tag("on")
            Text("Off").tag("off")
        }
        .help("Trace startup stages on stderr. Follow uses the Metal HUD setting.")
    }

    private var traceBinding: Binding<String> {
        Binding(get: { model.traceOverride.map { $0 ? "on" : "off" } ?? "follow" },
                set: { model.traceOverride = $0 == "follow" ? nil : ($0 == "on") })
    }

    private var gdkRow: some View {
        VStack(alignment: .leading, spacing: 6) {
            Picker("Gaming runtime", selection: gdkBinding) {
                Text("None (CLI default)").tag(GdkRuntimeMode.none)
                Text("Synthetic fixture services").tag(GdkRuntimeMode.synthetic)
                Text("Provisioned xgameruntime.dll image").tag(GdkRuntimeMode.image)
            }
            Picker("Runtime fixture", selection: enumBinding(\.runtimeFixture, none: .none)) {
                Text("None").tag(RuntimeFixtureMode.none)
                Text("Diagnostics (Xenora authored provider)").tag(RuntimeFixtureMode.diagnostics)
            }
            .disabled(model.advanced.gdkRuntime != .synthetic)
            Picker("Private runtime exports", selection: enumBinding(\.privateExports, none: .none)) {
                Text("Not set").tag(PrivateRuntimeExportsMode.none)
                Text("Serve private exports").tag(PrivateRuntimeExportsMode.privateExports)
                Text("Refuse private exports").tag(PrivateRuntimeExportsMode.refuseExports)
            }
            .disabled(model.advanced.gdkRuntime != .synthetic)
            Text("Diagnostics and private-export modes need the synthetic runtime and are mutually exclusive (CLI rule).")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private var gdkBinding: Binding<GdkRuntimeMode> {
        Binding(get: { model.advanced.gdkRuntime ?? .none },
                set: { model.advanced.gdkRuntime = $0 == .none ? nil : $0 })
    }

    private func enumBinding<T: Equatable>(_ key: WritableKeyPath<LaunchConfiguration, T?>,
                                           none: T) -> Binding<T> where T: Equatable {
        Binding(get: { model.advanced[keyPath: key] ?? none },
                set: { model.advanced[keyPath: key] = $0 == none ? nil : $0 })
    }

    private var limitsRow: some View {
        VStack(alignment: .leading, spacing: 6) {
            OptionalIntField(title: "Max steps", value: $model.advanced.maxSteps,
                             placeholder: "unbounded for programs")
            OptionalIntField(title: "Wall seconds", value: $model.advanced.wallSeconds,
                             placeholder: "15")
            OptionalUInt64Field(title: "Max executable bytes", value: $model.advanced.maxExecutableBytes,
                                placeholder: "1073741824")
            OptionalUInt64Field(title: "Max mapped image bytes", value: $model.advanced.maxMappedImageBytes,
                                placeholder: "CLI default")
            HStack {
                TextField("SHA-256 (64 hex)", text: shaBinding)
                    .font(.system(.body, design: .monospaced))
                    .accessibilityLabel("Expected SHA-256 of the executable")
                Button("Use file's hash") {
                    guard let executableURL else { return }
                    do {
                        model.advanced.sha256 = try LaunchConfiguration.sha256Hex(ofFileAt: executableURL)
                        shaComputeError = nil
                    } catch {
                        shaComputeError = error.localizedDescription
                    }
                }
                .disabled(executableURL == nil)
                if model.advanced.sha256 != nil {
                    Button("Clear") { model.advanced.sha256 = nil }
                }
            }
        }
    }

    private var shaBinding: Binding<String> {
        Binding(get: { model.advanced.sha256 ?? "" },
                set: { model.advanced.sha256 = $0.isEmpty ? nil : $0 })
    }

    private var presentationRow: some View {
        VStack(alignment: .leading, spacing: 6) {
            Toggle("Present window", isOn: $model.advanced.presentWindow)
                .disabled(model.graphicsBackend != .metal)
            Picker("Resolution preset", selection: resolutionBinding) {
                Text("Default (720p) / Custom").tag("")
                Text("720p").tag("720p")
                Text("1080p").tag("1080p")
                Text("1440p").tag("1440p")
            }
            .disabled(model.graphicsBackend != .metal || model.advanced.width != nil || model.advanced.height != nil)
            HStack {
                OptionalIntField(title: "Width", value: $model.advanced.width, placeholder: "1...4096")
                OptionalIntField(title: "Height", value: $model.advanced.height, placeholder: "1...4096")
            }
            .disabled(model.graphicsBackend != .metal || model.advanced.resolution != nil)
            Toggle("Fullscreen", isOn: $model.advanced.fullscreen)
                .disabled(model.graphicsBackend != .metal || !model.advanced.presentWindow)
            if model.graphicsBackend == .metal && model.advanced.presentWindow {
                if model.advanced.fullscreen {
                    Text("Fullscreen follows the display’s pixel dimensions. The preset controls the initial window size.")
                        .font(.caption).foregroundStyle(.secondary)
                } else if let bytes = model.advanced.windowPoolBytes {
                    Text("Estimated window memory: \(Double(bytes) / 1_048_576, specifier: "%.1f") MiB for three 32-bit frames. Guest textures and other allocations are separate.")
                        .font(.caption).foregroundStyle(.secondary)
                }
            }
            Text("Presentation options need the Metal graphics backend (CLI rule).")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private var resolutionBinding: Binding<String> {
        Binding(get: { model.advanced.resolution ?? "" },
                set: { model.advanced.resolution = $0.isEmpty ? nil : $0 })
    }

    private var manifestBinding: Binding<[String: ManifestOptionValue]> {
        Binding(get: { model.advanced.manifestOptions ?? [:] },
                set: { model.advanced.manifestOptions = $0.isEmpty ? nil : $0 })
    }

    private var microsoftConfigRow: some View {
        HStack {
            TextField("Microsoft game config (optional)", text: mgcBinding,
                      prompt: Text("MicrosoftGame.config"))
            Button("Choose…") { chooseFile { model.advanced.microsoftGameConfigPath = $0.path } }
            if model.advanced.microsoftGameConfigPath != nil {
                Button("Clear") { model.advanced.microsoftGameConfigPath = nil }
            }
        }
        .accessibilityLabel("Microsoft game configuration file")
    }

    private var mgcBinding: Binding<String> {
        Binding(get: { model.advanced.microsoftGameConfigPath ?? "" },
                set: { model.advanced.microsoftGameConfigPath = $0.isEmpty ? nil : $0 })
    }

    private var provisionedRow: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Provisioned modules").font(.headline)
            ForEach($model.advanced.provisionedModules) { $entry in
                HStack {
                    Picker("Kind", selection: $entry.kind) {
                        Text("Module").tag(ProvisionedModuleKind.module)
                        Text("System fixture").tag(ProvisionedModuleKind.systemFixture)
                        Text("Runtime image").tag(ProvisionedModuleKind.runtimeImage)
                    }
                    .labelsHidden()
                    .frame(width: 150)
                    TextField("name", text: $entry.name).frame(width: 140)
                    TextField("host path", text: $entry.path)
                    Button("Choose…") { chooseFile { entry.path = $0.path } }
                    Button("Remove") { model.advanced.provisionedModules.removeAll { $0.id == entry.id } }
                        .accessibilityLabel("Remove provisioned module")
                }
            }
            Button("Add module mapping") { model.advanced.provisionedModules.append(ProvisionedModuleEntry()) }
        }
    }

    private var comInprocRow: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("COM in-process servers").font(.headline)
            ForEach($model.advanced.comInproc) { $entry in
                HStack {
                    TextField("CLSID GUID", text: $entry.clsid)
                        .font(.system(.body, design: .monospaced))
                    TextField("module.dll", text: $entry.module).frame(width: 160)
                    Button("Remove") { model.advanced.comInproc.removeAll { $0.id == entry.id } }
                        .accessibilityLabel("Remove COM server")
                }
            }
            Button("Add COM server") { model.advanced.comInproc.append(ComInprocEntry()) }
            Text("The module must also be admitted with --package or --module (CLI rule).")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private var fixtureDataRow: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Fixture data files").font(.headline)
            ForEach($model.advanced.fixtureData) { $entry in
                HStack {
                    TextField("name.txt|.xml|.json|.config", text: $entry.name).frame(width: 200)
                    TextField("host path", text: $entry.path)
                    Button("Choose…") { chooseFile { entry.path = $0.path } }
                    Button("Remove") { model.advanced.fixtureData.removeAll { $0.id == entry.id } }
                        .accessibilityLabel("Remove fixture data file")
                }
            }
            Button("Add fixture data") { model.advanced.fixtureData.append(FixtureDataEntry()) }
        }
    }

    private func chooseFile(onPick: @escaping (URL) -> Void) {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.begin { response in
            guard response == .OK, let url = panel.url else { return }
            onPick(url)
        }
    }
}

/// Text field for an optional Int: empty text means unset (CLI default).
struct OptionalIntField: View {
    let title: String
    @Binding var value: Int?
    var placeholder: String = ""

    var body: some View {
        HStack {
            Text(title).frame(width: 150, alignment: .leading)
            TextField(placeholder, text: Binding(
                get: { value.map(String.init) ?? "" },
                set: { value = Int($0.trimmingCharacters(in: .whitespaces)) }
            ))
            .font(.system(.body, design: .monospaced))
            .accessibilityLabel(title)
        }
    }
}

struct OptionalUInt64Field: View {
    let title: String
    @Binding var value: UInt64?
    var placeholder: String = ""

    var body: some View {
        HStack {
            Text(title).frame(width: 150, alignment: .leading)
            TextField(placeholder, text: Binding(
                get: { value.map(String.init) ?? "" },
                set: { value = UInt64($0.trimmingCharacters(in: .whitespaces)) }
            ))
            .font(.system(.body, design: .monospaced))
            .accessibilityLabel(title)
        }
    }
}

/// Saved launch profiles row for the Run section.
struct LaunchProfilesRow: View {
    @Bindable var model: ProgramRunModel
    let store: LaunchProfileStore
    let executableURL: URL?
    @State private var newName = ""
    @State private var includeEnvValues = false
    @State private var message: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Launch profiles").font(.headline)
            if let loadError = store.loadError {
                Text(loadError).font(.caption).foregroundStyle(.red)
            }
            ForEach(store.profiles, id: \.name) { profile in
                HStack {
                    Text(profile.name)
                    Spacer()
                    Button("Apply") {
                        message = model.applyProfile(profile) ?? "Applied \(profile.name)."
                    }
                    .disabled(executableURL == nil || model.running)
                    Button("Export…") { export(profile) }
                    Button("Delete") { store.delete(named: profile.name) }
                        .disabled(model.running)
                }
            }
            HStack {
                TextField("Profile name", text: $newName)
                Button("Save current…") {
                    guard !newName.isEmpty else { message = "Enter a profile name."; return }
                    store.save(model.makeProfile(name: newName))
                    message = "Saved profile \(newName)."
                    newName = ""
                }
                .disabled(model.running)
                Button("Import…") { importProfile() }
            }
            Toggle("Include guest environment values in exports", isOn: $includeEnvValues)
                .font(.caption)
            if let message {
                Text(message).font(.caption).foregroundStyle(.secondary)
            }
        }
    }

    private func export(_ profile: LaunchProfile) {
        let panel = NSSavePanel()
        panel.title = "Export Launch Profile"
        panel.nameFieldStringValue = "\(profile.name).json"
        panel.begin { response in
            guard response == .OK, let url = panel.url else { return }
            do {
                let data = try store.exportJSON(profile: profile, includeGuestEnvironmentValues: includeEnvValues)
                try data.write(to: url, options: .atomic)
                Task { @MainActor in message = "Exported \(profile.name)." }
            } catch {
                Task { @MainActor in message = error.localizedDescription }
            }
        }
    }

    private func importProfile() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.allowedContentTypes = [.json]
        panel.begin { response in
            guard response == .OK, let url = panel.url else { return }
            do {
                let data = try Data(contentsOf: url)
                let imported = try store.importJSON(data)
                Task { @MainActor in message = "Imported \(imported.name)." }
            } catch {
                Task { @MainActor in message = error.localizedDescription }
            }
        }
    }
}
