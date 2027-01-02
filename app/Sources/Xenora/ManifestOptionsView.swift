// SPDX-License-Identifier: GPL-3.0-or-later
//
// Generic editors for the CLI flag/environment manifest. Nothing here names an
// individual option: rows are chosen from each option's control kind, so a new
// flag is rendered as soon as the manifest is regenerated.

import AppKit
import SwiftUI
import UniformTypeIdentifiers

/// One option row, bound into a value dictionary keyed by manifest id.
struct ManifestOptionRow: View {
    let option: CLIFlagOption
    @Binding var values: [String: ManifestOptionValue]

    private var state: ManifestOptionValue { values[option.id] ?? ManifestOptionValue() }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            switch option.control {
            case .toggle:
                Toggle(isOn: toggleBinding) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(option.summary)
                        Text(option.help)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                .help(option.help)
            case let .picker(choices, allowsEmpty):
                picker(choices: choices, allowsEmpty: allowsEmpty)
            case let .text(placeholder):
                textRow(placeholder: placeholder)
            case let .path(placeholder):
                pathRow(placeholder: placeholder)
            case let .number(placeholder, minimum, maximum):
                numberRow(placeholder: placeholder, minimum: minimum, maximum: maximum)
            case let .fields(fields):
                fieldsRow(fields)
            }
            if let error = option.validationError(for: state) {
                Text(error)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .accessibilityLabel("Invalid value: \(error)")
            }
        }
    }

    // MARK: Bindings

    private var toggleBinding: Binding<Bool> {
        Binding(
            get: { values[option.id]?.enabled ?? option.value.defaultOn },
            set: { enabled in
                var state = values[option.id] ?? ManifestOptionValue()
                state.enabled = enabled
                if enabled, state.values.isEmpty, option.value.kind != .toggle,
                   let defaultValue = option.defaultValue {
                    state.values = [defaultValue]
                }
                values[option.id] = state
            }
        )
    }

    private func picker(choices: [CLIFlagChoice], allowsEmpty: Bool) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            if option.value.optional {
                // Optional-value flags (--controller, --metalfx) can be passed
                // bare, so enabling and choosing a value are separate steps.
                Toggle(option.summary, isOn: Binding(
                    get: { values[option.id]?.enabled ?? false },
                    set: { enabled in
                        var state = values[option.id] ?? ManifestOptionValue()
                        state.enabled = enabled
                        if !enabled { state.values = [] }
                        values[option.id] = state
                    }
                ))
                if values[option.id]?.enabled == true {
                    Picker("Value", selection: Binding(
                        get: { values[option.id]?.text ?? "" },
                        set: { text in
                            var state = values[option.id] ?? ManifestOptionValue(enabled: true)
                            state.enabled = true
                            state.text = text
                            values[option.id] = state
                        }
                    )) {
                        Text("Automatic (bare flag)").tag("")
                        ForEach(choices, id: \.value) { choice in
                            Text(choice.title).tag(choice.value)
                        }
                    }
                    .padding(.leading, 18)
                }
            } else {
                Picker(option.summary, selection: Binding(
                    get: { values[option.id]?.text ?? "" },
                    set: { text in
                        var state = values[option.id] ?? ManifestOptionValue()
                        state.text = text
                        state.enabled = !text.isEmpty
                        values[option.id] = state
                    }
                )) {
                    if allowsEmpty {
                        Text(option.env != nil ? "Automatic (unset)" : "CLI default").tag("")
                    }
                    ForEach(choices, id: \.value) { choice in
                        Text(choice.title).tag(choice.value)
                    }
                }
            }
            Text(option.help).font(.caption).foregroundStyle(.secondary)
        }
    }

    private func textRow(placeholder: String?) -> some View {
        LabeledContent(option.summary) {
            TextField(placeholder ?? "", text: textBinding)
                .textFieldStyle(.roundedBorder)
                .font(.system(.body, design: .monospaced))
                .help(option.help)
        }
    }

    private func pathRow(placeholder: String?) -> some View {
        LabeledContent(option.summary) {
            HStack {
                TextField(placeholder ?? "", text: textBinding)
                    .textFieldStyle(.roundedBorder)
                    .font(.system(.body, design: .monospaced))
                Button("Choose…") {
                    let panel = NSOpenPanel()
                    panel.canChooseFiles = true
                    panel.canChooseDirectories = true
                    panel.begin { response in
                        guard response == .OK, let url = panel.url else { return }
                        var state = values[option.id] ?? ManifestOptionValue()
                        state.text = url.path
                        state.enabled = true
                        values[option.id] = state
                    }
                }
            }
            .help(option.help)
        }
    }

    private var textBinding: Binding<String> {
        Binding(
            get: { values[option.id]?.text ?? "" },
            set: { text in
                var state = values[option.id] ?? ManifestOptionValue()
                state.text = text
                state.enabled = !text.isEmpty
                values[option.id] = state
            }
        )
    }

    private func numberRow(placeholder: String?, minimum: Int?, maximum: Int?) -> some View {
        LabeledContent(option.summary) {
            TextField(placeholder ?? "", text: textBinding)
                .textFieldStyle(.roundedBorder)
                .font(.system(.body, design: .monospaced))
                .help(option.help)
        }
    }

    private func fieldsRow(_ fields: [String]) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(option.summary).font(.callout)
            ForEach(Array(fields.enumerated()), id: \.offset) { index, field in
                TextField(field, text: Binding(
                    get: {
                        let values = values[option.id]?.values ?? []
                        return index < values.count ? values[index] : ""
                    },
                    set: { text in
                        var state = values[option.id] ?? ManifestOptionValue()
                        var entries = state.values
                        while entries.count <= index { entries.append("") }
                        entries[index] = text
                        state.values = entries
                        state.enabled = entries.contains { !$0.isEmpty }
                        values[option.id] = state
                    }
                ))
                .textFieldStyle(.roundedBorder)
            }
            Text(option.help).font(.caption).foregroundStyle(.secondary)
        }
    }
}

/// Advanced launch options, grouped in collapsible sections. Used inside the
/// Run section's "Advanced launch options" disclosure.
struct ManifestAdvancedEditor: View {
    var catalog: CLIFlagCatalog = .shared
    @Binding var values: [String: ManifestOptionValue]

    var body: some View {
        if catalog.options(surface: .advanced).isEmpty {
            Text("No additional runtime options are declared by the CLI manifest.")
                .font(.caption)
                .foregroundStyle(.secondary)
        } else {
            ForEach(catalog.groups(surface: .advanced)) { group in
                DisclosureGroup {
                    ForEach(catalog.options(surface: .advanced, group: group.id)) { option in
                        ManifestOptionRow(option: option, values: $values)
                    }
                } label: {
                    Label(group.title, systemImage: group.symbol)
                }
            }
        }
        if let error = catalog.loadError {
            Text(error).font(.caption).foregroundStyle(.red)
        }
    }
}

/// One settings pane's manifest-driven environment controls.
struct ManifestSettingsSections: View {
    let group: CLIFlagGroup
    var catalog: CLIFlagCatalog = .shared
    var surface: CLIFlagSurface = .settings
    @Binding var values: [String: ManifestOptionValue]

    var body: some View {
        let options = catalog.options(surface: surface, group: group.id)
        if options.isEmpty {
            Section {
                Text("No \(group.title.lowercased()) environment options are declared by the CLI manifest.")
                    .foregroundStyle(.secondary)
            } header: {
                Label(group.title, systemImage: group.symbol)
            }
        } else {
            Section {
                ForEach(options) { option in
                    ManifestOptionRow(option: option, values: $values)
                }
            } header: {
                Label(group.title, systemImage: group.symbol)
            } footer: {
                Text(group.summary)
            }
        }
    }
}

/// Read-only, searchable reference over the whole manifest. The Advanced pane
/// uses it so every declared flag is discoverable even when it has a
/// hand-written editor elsewhere.
struct CLIFlagReferenceView: View {
    var catalog: CLIFlagCatalog = .shared
    @ViewState private var query = ""

    private var matches: [CLIFlagOption] {
        let needle = query.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !needle.isEmpty else { return catalog.options }
        return catalog.options.filter { option in
            option.title.lowercased().contains(needle)
                || option.summary.lowercased().contains(needle)
                || (option.flag?.lowercased().contains(needle) ?? false)
                || (option.env?.lowercased().contains(needle) ?? false)
        }
    }

    var body: some View {
        Section {
            TextField("Filter flags and environment variables", text: $query)
                .textFieldStyle(.roundedBorder)
            ForEach(matches) { option in
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 6) {
                        Text(option.title)
                            .font(.system(.callout, design: .monospaced))
                            .textSelection(.enabled)
                        if option.required {
                            Text("required").font(.caption2).foregroundStyle(.orange)
                        }
                        if option.repeatable {
                            Text("repeatable").font(.caption2).foregroundStyle(.secondary)
                        }
                    }
                    Text(option.summary).font(.caption)
                    Text(option.help).font(.caption2).foregroundStyle(.secondary)
                }
                .accessibilityElement(children: .combine)
            }
        } header: {
            Label("CLI reference", systemImage: "terminal")
        } footer: {
            Text("\(catalog.options.count) options from \(catalog.manifest?.generator ?? "the CLI manifest").")
        }
    }
}
