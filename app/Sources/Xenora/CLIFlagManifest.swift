// SPDX-License-Identifier: GPL-3.0-or-later
//
// The CLI flag and environment manifest, decoded from the bundled
// Resources/cli-flags.json. The JSON is generated from the Rust sources by
// scripts/generate-flags-manifest.py and checked in; the app never hard-codes
// individual options. Every generic editor and the argument serializer are
// driven by this catalog, so a new CLI flag appears in the UI after
// regenerating the manifest, with no Swift change.

import Foundation

/// One documented group of options ("Graphics", "Input", ...).
struct CLIFlagGroup: Decodable, Identifiable, Hashable, Sendable {
    let id: String
    let title: String
    let symbol: String
    let summary: String
}

/// One allowed value of an enumerated option.
struct CLIFlagChoice: Decodable, Hashable, Sendable {
    let value: String
    let title: String
}

/// The shape of an option's value.
enum CLIFlagValueKind: String, Decodable, Sendable {
    case toggle = "switch"
    case string
    case path
    case integer
    case unsigned
    case hex64
    case enumeration = "enum"
    case pair

    /// Whether the value is a free-form number for validation purposes.
    var isNumeric: Bool { self == .integer || self == .unsigned }
}

/// Value metadata: kind, arity, enum choices, numeric bounds and how a
/// switch-like environment variable is written.
struct CLIFlagValue: Decodable, Sendable {
    let kind: CLIFlagValueKind
    let arity: Int
    let placeholder: String?
    let fields: [String]
    let choices: [CLIFlagChoice]
    let minimum: Int?
    let maximum: Int?
    /// True when the value may be omitted (a bare flag has a meaning).
    let optional: Bool
    /// Environment switch: the value written when on (nil removes it).
    let onValue: String?
    /// Environment switch: the value written when off (nil removes it).
    let offValue: String?
    /// Environment switch: whether "on" is the unset state.
    let defaultOn: Bool
}

/// Where an option is surfaced. `dedicated` options already have a
/// hand-written editor; `advanced` and `settings` options are rendered
/// generically from this manifest; `hidden` options are internal.
enum CLIFlagSurface: String, Decodable, Sendable {
    case dedicated
    case advanced
    case settings
    case hidden
}

/// How the generic renderer presents an option.
enum CLIFlagControl: Equatable, Sendable {
    case toggle
    case picker(choices: [CLIFlagChoice], allowsEmpty: Bool)
    case text(placeholder: String?)
    case path(placeholder: String?)
    case number(placeholder: String?, minimum: Int?, maximum: Int?)
    case fields([String])
}

/// One CLI flag, environment variable or pair of them.
struct CLIFlagOption: Decodable, Identifiable, Sendable {
    let id: String
    let command: String
    let flag: String?
    let env: String?
    let group: String
    let surface: CLIFlagSurface
    let summary: String
    let help: String
    let repeatable: Bool
    let required: Bool
    let defaultValue: String?
    let value: CLIFlagValue
    let excludes: [String]
    let requires: [String]

    enum CodingKeys: String, CodingKey {
        case id, command, flag, env, group, surface, summary, help
        case repeatable, required, value, excludes, requires
        case defaultValue = "default"
    }

    /// The generic control this option maps to.
    var control: CLIFlagControl {
        switch value.kind {
        case .toggle:
            return .toggle
        case .enumeration:
            return .picker(choices: value.choices, allowsEmpty: value.optional || !required)
        case .pair:
            return .fields(value.fields.isEmpty ? ["value"] : value.fields)
        case .path:
            return .path(placeholder: value.placeholder)
        case .integer, .unsigned:
            return .number(placeholder: value.placeholder, minimum: value.minimum, maximum: value.maximum)
        case .string, .hex64:
            return .text(placeholder: value.placeholder)
        }
    }

    /// A short title for a generated row: the flag, the environment name, or
    /// the summary when neither exists.
    var title: String {
        if let flag { return flag }
        if let env { return env }
        return summary
    }

    /// Whether an empty value list is meaningful for this option.
    var allowsEmptyValue: Bool {
        value.kind == .toggle || value.optional
    }

    /// Validates one option's user-entered value. Returns nil when usable.
    func validationError(for state: ManifestOptionValue) -> String? {
        guard state.enabled else { return nil }
        if value.kind == .toggle { return nil }
        let filled = state.values.filter { !$0.isEmpty }
        if !value.optional || !filled.isEmpty {
            guard filled.count >= value.arity else {
                return "\(title) needs \(value.arity == 1 ? "a value" : "\(value.arity) values")."
            }
        }
        if value.kind == .enumeration {
            for entry in filled where !value.choices.contains(where: { $0.value == entry }) {
                let allowed = value.choices.map(\.value).joined(separator: ", ")
                return "\(title) does not accept “\(entry)”; expected \(allowed)."
            }
        }
        if value.kind.isNumeric {
            for entry in filled {
                guard let number = Int(entry.trimmingCharacters(in: .whitespaces)) else {
                    return "\(title) needs a whole number."
                }
                if value.kind == .unsigned, number < 0 {
                    return "\(title) needs a non-negative number."
                }
                if let minimum = value.minimum, number < minimum {
                    return "\(title) needs a number of at least \(minimum)."
                }
                if let maximum = value.maximum, number > maximum {
                    return "\(title) needs a number of at most \(maximum)."
                }
            }
        }
        if value.kind == .hex64 {
            for entry in filled where !(entry.count == 64 && entry.allSatisfy(\.isHexDigit)) {
                return "\(title) needs 64 hexadecimal digits."
            }
        }
        return nil
    }
}

/// The decoded manifest.
struct CLIFlagManifest: Decodable, Sendable {
    let schemaVersion: Int
    let generator: String
    let command: String
    let groups: [CLIFlagGroup]
    let options: [CLIFlagOption]
}

/// One option's editable state: whether it is on and the value tokens.
struct ManifestOptionValue: Codable, Equatable, Sendable {
    var enabled = false
    var values: [String] = []

    init(enabled: Bool = false, values: [String] = []) {
        self.enabled = enabled
        self.values = values
    }

    /// The current text, for single-value controls.
    var text: String {
        get { values.first ?? "" }
        set { values = newValue.isEmpty ? [] : [newValue] }
    }
}

/// The manifest plus the lookups the UI and the argument builder need.
struct CLIFlagCatalog: Sendable {
    static let shared = CLIFlagCatalog.load()

    let manifest: CLIFlagManifest?
    /// Why the manifest could not be loaded, for an inline error row.
    let loadError: String?

    init(manifest: CLIFlagManifest?, loadError: String? = nil) {
        self.manifest = manifest
        self.loadError = loadError
    }

    static func load(from bundle: Bundle = .module) -> CLIFlagCatalog {
        guard let url = bundle.url(forResource: "cli-flags", withExtension: "json") else {
            return CLIFlagCatalog(manifest: nil, loadError: "The CLI flag manifest is missing from the app bundle.")
        }
        do {
            let data = try Data(contentsOf: url)
            let manifest = try JSONDecoder().decode(CLIFlagManifest.self, from: data)
            return CLIFlagCatalog(manifest: manifest)
        } catch {
            return CLIFlagCatalog(manifest: nil, loadError: "The CLI flag manifest could not be read: \(error.localizedDescription)")
        }
    }

    var options: [CLIFlagOption] { manifest?.options ?? [] }
    var groups: [CLIFlagGroup] { manifest?.groups ?? [] }

    func group(_ id: String) -> CLIFlagGroup? { groups.first { $0.id == id } }

    func option(_ id: String) -> CLIFlagOption? { options.first { $0.id == id } }

    /// Options of one surface, optionally limited to one group, in manifest order.
    func options(surface: CLIFlagSurface, group: String? = nil) -> [CLIFlagOption] {
        options.filter { option in
            option.surface == surface && (group == nil || option.group == group)
        }
    }

    /// Groups that have at least one option on the given surface.
    func groups(surface: CLIFlagSurface) -> [CLIFlagGroup] {
        let used = Set(options(surface: surface).map(\.group))
        return groups.filter { used.contains($0.id) }
    }

    /// The ordered argument tokens for the enabled flag options.
    func arguments(for values: [String: ManifestOptionValue]) -> [String] {
        var arguments: [String] = []
        for option in options where option.flag != nil {
            guard let state = values[option.id], state.enabled, let flag = option.flag else { continue }
            arguments.append(flag)
            if option.value.kind != .toggle {
                arguments += Array(state.values.prefix(option.value.arity))
            }
        }
        return arguments
    }

    /// The environment overrides for the environment options. A disabled
    /// option contributes nothing unless its manifest defines an explicit
    /// off value (for opt-out variables such as XENORA_HOST_QOS=0).
    func environment(for values: [String: ManifestOptionValue]) -> [String: String] {
        var environment: [String: String] = [:]
        for option in options where option.env != nil {
            guard let name = option.env else { continue }
            let state = values[option.id]
            let enabled = state?.enabled ?? option.value.defaultOn
            if enabled {
                if let value = state?.values.first ?? option.value.onValue {
                    environment[name] = value
                }
            } else if let off = option.value.offValue {
                environment[name] = off
            }
        }
        return environment
    }

    /// Cross-option conflicts among the enabled flag options.
    func conflictError(for values: [String: ManifestOptionValue]) -> String? {
        let enabled = Set(values.filter { $0.value.enabled }.keys)
        for option in options where enabled.contains(option.id) {
            for excluded in option.excludes where enabled.contains(excluded) {
                let other = self.option(excluded)?.title ?? excluded
                return "\(option.title) cannot be combined with \(other)."
            }
        }
        return nil
    }

    /// Every enabled option's intrinsic validation error, in manifest order.
    func validationError(for values: [String: ManifestOptionValue]) -> String? {
        for option in options {
            guard let state = values[option.id] else { continue }
            if let error = option.validationError(for: state) { return error }
        }
        return conflictError(for: values)
    }
}
