// SPDX-License-Identifier: GPL-3.0-or-later
//
// Typed launch options for `xenora run`, mirroring the hand-rolled CLI parser
// in crates/cli/src/runner.rs (there is no clap and no config file; precedence
// is builtin default < environment < explicit flag). Every field here is
// optional/omitted-by-default so an unset option emits nothing and the CLI
// default applies. Validation messages match the CLI's where the CLI defines
// them; the CLI remains the authority and its exit-2 errors are surfaced.

import CryptoKit
import Foundation

private func isAllowedModuleByte(_ byte: UInt8) -> Bool {
    (UInt8(ascii: "a")...UInt8(ascii: "z")).contains(byte)
        || (UInt8(ascii: "A")...UInt8(ascii: "Z")).contains(byte)
        || (UInt8(ascii: "0")...UInt8(ascii: "9")).contains(byte)
        || byte == UInt8(ascii: ".") || byte == UInt8(ascii: "_") || byte == UInt8(ascii: "-")
}

private func isShellSafeByte(_ byte: UInt8) -> Bool {
    isAllowedModuleByte(byte) || "@%+=:,./".utf8.contains(byte)
}

enum GdkRuntimeMode: String, CaseIterable, Codable, Sendable {
    case none, synthetic, image
}

enum RuntimeFixtureMode: String, CaseIterable, Codable, Sendable {
    case none, diagnostics
}

/// Mutually exclusive group: at most one may be set, all require synthetic.
enum PrivateRuntimeExportsMode: String, CaseIterable, Codable, Sendable {
    case none, privateExports = "private", refuseExports = "refuse"
}

enum ProvisionedModuleKind: String, CaseIterable, Codable, Sendable {
    case module, systemFixture = "system-fixture", runtimeImage = "runtime-image"

    var flag: String {
        switch self {
        case .module: return "--module"
        case .systemFixture: return "--system-fixture"
        case .runtimeImage: return "--runtime-image"
        }
    }
}

struct ProvisionedModuleEntry: Codable, Equatable, Identifiable, Sendable {
    var id = UUID()
    var kind: ProvisionedModuleKind = .module
    var name = ""
    var path = ""
}

struct ComInprocEntry: Codable, Equatable, Identifiable, Sendable {
    var id = UUID()
    var clsid = ""
    var module = ""

    static func validationError(_ entries: [ComInprocEntry]) -> String? {
        guard entries.count <= 64 else { return "--com-inproc allows at most 64 distinct CLSIDs." }
        var seen: Set<String> = []
        for entry in entries {
            guard isCanonicalGUID(entry.clsid), !entry.clsid.filter({ $0 != "-" && $0 != "{" && $0 != "}" }).allSatisfy({ $0 == "0" }) else {
                return "--com-inproc requires a canonical GUID."
            }
            let module = entry.module.lowercased()
            let validModule = (5...128).contains(module.utf8.count)
                && module.hasSuffix(".dll")
                && module.utf8.allSatisfy { byte in byte < 0x80 && isAllowedModuleByte(byte) }
            guard validModule else {
                return "--com-inproc requires a nonzero CLSID and logical DLL basename."
            }
            guard seen.insert(entry.clsid.lowercased()).inserted else {
                return "Each --com-inproc CLSID may be given only once."
            }
        }
        return nil
    }

    static func isCanonicalGUID(_ text: String) -> Bool {
        var s = text
        if s.hasPrefix("{"), s.hasSuffix("}") { s = String(s.dropFirst().dropLast()) }
        let bytes = Array(s.utf8)
        guard bytes.count == 36 else { return false }
        for (i, b) in bytes.enumerated() {
            if [8, 13, 18, 23].contains(i) {
                guard b == UInt8(ascii: "-") else { return false }
            } else {
                let hex = (UInt8(ascii: "0")...UInt8(ascii: "9")).contains(b)
                    || (UInt8(ascii: "a")...UInt8(ascii: "f")).contains(b)
                    || (UInt8(ascii: "A")...UInt8(ascii: "F")).contains(b)
                guard hex else { return false }
            }
        }
        return true
    }
}

struct FixtureDataEntry: Codable, Equatable, Identifiable, Sendable {
    var id = UUID()
    var name = ""
    var path = ""

    static func validationError(_ entries: [FixtureDataEntry]) -> String? {
        guard entries.count <= 16 else { return "--fixture-data allows at most 16 distinct root files." }
        var seen: Set<String> = []
        for entry in entries {
            let lower = entry.name.lowercased()
            let nameOK = !entry.name.isEmpty && entry.name.utf8.count <= 128
                && !entry.name.hasPrefix(".")
                && entry.name.utf8.allSatisfy { byte in byte < 0x80 && isAllowedModuleByte(byte) }
            let suffixOK = [".txt", ".xml", ".json", ".config"].contains(where: lower.hasSuffix)
            guard nameOK, suffixOK, !entry.path.isEmpty else {
                return "--fixture-data requires an ordinary root data basename and a host path."
            }
            guard seen.insert(lower).inserted else {
                return "Each --fixture-data name may be given only once."
            }
        }
        return nil
    }
}

/// Advanced `xenora run` options beyond the always-present core
/// (`--experimental --pe`, companions, guest env, export, program arguments).
struct LaunchConfiguration: Codable, Equatable, Sendable {
    var microsoftGameConfigPath: String? = nil
    var provisionedModules: [ProvisionedModuleEntry] = []
    var comInproc: [ComInprocEntry] = []
    var fixtureData: [FixtureDataEntry] = []
    var gdkRuntime: GdkRuntimeMode? = nil
    var runtimeFixture: RuntimeFixtureMode? = nil
    var privateExports: PrivateRuntimeExportsMode? = nil
    var maxSteps: Int? = nil
    var wallSeconds: Int? = nil
    var sha256: String? = nil
    var maxExecutableBytes: UInt64? = nil
    var maxMappedImageBytes: UInt64? = nil
    var presentWindow = false
    var resolution: String? = nil
    var width: Int? = nil
    var height: Int? = nil
    var fullscreen = false

    func fullscreenPoolBytes(pixelWidth: Int, pixelHeight: Int) -> Int? {
        guard presentWindow, fullscreen, pixelWidth > 0, pixelHeight > 0 else { return nil }
        let (pixels, overflow) = pixelWidth.multipliedReportingOverflow(by: pixelHeight)
        guard !overflow, pixels <= Int.max / 12 else { return nil }
        return pixels * 12
    }

    /// Nominal storage for three 32-bit drawables at the requested window size.
    /// Fullscreen follows the display backing size, which is unknown at launch.
    var windowPoolBytes: Int? {
        guard presentWindow, !fullscreen else { return nil }
        switch (resolution, width, height) {
        case (nil, nil, nil), ("720p", nil, nil): return 1280 * 720 * 12
        case ("1080p", nil, nil): return 1920 * 1080 * 12
        case ("1440p", nil, nil): return 2560 * 1440 * 12
        case let (nil, w?, h?) where (1...4096).contains(w) && (1...4096).contains(h):
            return w * h * 12
        default: return nil
        }
    }
    /// Generic options from the CLI flag manifest, keyed by manifest id. A
    /// flag added to the CLI and the manifest appears here without a new
    /// stored property; unknown ids are ignored by the argument builder.
    var manifestOptions: [String: ManifestOptionValue]? = nil

    static func sha256Hex(ofFileAt url: URL) throws -> String {
        var hasher = SHA256()
        let handle = try FileHandle(forReadingFrom: url)
        defer { try? handle.close() }
        while true {
            let chunk = try handle.read(upToCount: 1 << 20) ?? Data()
            if chunk.isEmpty { break }
            hasher.update(data: chunk)
        }
        return hasher.finalize().map { String(format: "%02x", $0) }.joined()
    }

    /// Mirrors runner.rs Options::parse + limits() for the hosted-program path
    /// the app always takes. `backend` is the selected graphics backend raw value.
    func validationError(backend: String) -> String? {
        if let error = ComInprocEntry.validationError(comInproc) { return error }
        if let error = FixtureDataEntry.validationError(fixtureData) { return error }
        for module in provisionedModules where module.name.isEmpty || module.path.isEmpty {
            return "--module needs nonempty name and path."
        }
        if let sha256, !(sha256.count == 64 && sha256.allSatisfy(\.isHexDigit)) {
            return "--sha256 needs 64 hexadecimal digits."
        }
        if let maxSteps, maxSteps < 1 { return "--max-steps must be at least 1." }
        if let wallSeconds, !(1...3600).contains(wallSeconds) {
            return "--wall-seconds must be in 1...3600."
        }
        if let bytes = maxExecutableBytes, bytes == 0 || bytes == UInt64.max {
            return "--max-executable-bytes needs a positive byte count."
        }
        if let bytes = maxMappedImageBytes, bytes == 0 {
            return "--max-mapped-image-bytes needs a positive byte count."
        }
        if presentWindow && backend != "metal" {
            return "--present-window requires --graphics-backend metal."
        }
        if resolution != nil && (width != nil || height != nil) {
            return "--resolution cannot be combined with --width or --height."
        }
        if (width != nil) != (height != nil) {
            return "--width and --height must be specified together."
        }
        if let resolution, !["720p", "1080p", "1440p"].contains(resolution) {
            return "--resolution needs 720p, 1080p or 1440p."
        }
        if let width, !(1...4096).contains(width) { return "--width needs an integer in 1...4096." }
        if let height, !(1...4096).contains(height) { return "--height needs an integer in 1...4096." }
        if (resolution != nil || width != nil || fullscreen) && backend != "metal" {
            return "--resolution, --width, --height and --fullscreen require --graphics-backend metal."
        }
        if fullscreen && !presentWindow { return "--fullscreen requires --present-window." }
        if let manifestOptions {
            if let error = CLIFlagCatalog.shared.validationError(for: manifestOptions) { return error }
            let enabled = Set(manifestOptions.filter { $0.value.enabled }.keys)
            if enabled.contains("run.no-wall-limit") && wallSeconds != nil {
                return "--no-wall-limit cannot be combined with --wall-seconds."
            }
            if (enabled.contains("run.metalfx") || enabled.contains("run.metalfx-temporal")
                || enabled.contains("run.controller")) && !presentWindow {
                return "--metalfx and --controller require --present-window."
            }
            if enabled.contains("run.pixels") {
                if backend != "metal" { return "--pixels requires --graphics-backend metal." }
                if presentWindow { return "--pixels cannot be combined with --present-window." }
            }
        }
        let needsSynthetic = (runtimeFixture != nil && runtimeFixture != RuntimeFixtureMode.none)
            || (privateExports != nil && privateExports != PrivateRuntimeExportsMode.none)
        if needsSynthetic && gdkRuntime != .synthetic {
            if runtimeFixture != nil && runtimeFixture != RuntimeFixtureMode.none {
                return "--runtime-fixture requires --gdk-runtime synthetic."
            }
            return "Private runtime export options require --gdk-runtime synthetic."
        }
        if !fixtureData.isEmpty && gdkRuntime == .image {
            return "--fixture-data is limited to authored fixture runtime modes."
        }
        let groups = [
            runtimeFixture != nil && runtimeFixture != RuntimeFixtureMode.none,
            privateExports == .privateExports,
            privateExports == .refuseExports,
        ].filter { $0 }.count
        if groups > 1 { return "--runtime-fixture, --private-runtime-exports and --refuse-private-runtime-exports are exclusive." }
        return nil
    }

    /// Fixed-order serialization. Only explicitly set options are emitted.
    func arguments() -> [String] {
        var args: [String] = []
        if let microsoftGameConfigPath, !microsoftGameConfigPath.isEmpty {
            args += ["--microsoft-game-config", microsoftGameConfigPath]
        }
        for module in provisionedModules {
            args += [module.kind.flag, "\(module.name)=\(module.path)"]
        }
        for entry in comInproc {
            args += ["--com-inproc", "\(entry.clsid)=\(entry.module)"]
        }
        for entry in fixtureData {
            args += ["--fixture-data", "\(entry.name)=\(entry.path)"]
        }
        if let gdkRuntime, gdkRuntime != .none { args += ["--gdk-runtime", gdkRuntime.rawValue] }
        if let runtimeFixture, runtimeFixture != .none { args += ["--runtime-fixture", runtimeFixture.rawValue] }
        if privateExports == .privateExports { args.append("--private-runtime-exports") }
        if privateExports == .refuseExports { args.append("--refuse-private-runtime-exports") }
        if let maxSteps { args += ["--max-steps", String(maxSteps)] }
        if let wallSeconds { args += ["--wall-seconds", String(wallSeconds)] }
        if let sha256 { args += ["--sha256", sha256] }
        if let maxExecutableBytes { args += ["--max-executable-bytes", String(maxExecutableBytes)] }
        if let maxMappedImageBytes { args += ["--max-mapped-image-bytes", String(maxMappedImageBytes)] }
        if presentWindow { args.append("--present-window") }
        if let resolution { args += ["--resolution", resolution] }
        if let width { args += ["--width", String(width)] }
        if let height { args += ["--height", String(height)] }
        if fullscreen { args.append("--fullscreen") }
        if let manifestOptions {
            args += CLIFlagCatalog.shared.arguments(for: manifestOptions)
        }
        return args
    }

    /// POSIX shell rendering of the full command for the copyable preview.
    /// Display only: execution always uses the typed argument array.
    static func shellPreview(executable: String, arguments: [String]) -> String {
        ([executable] + arguments).map(shellQuote).joined(separator: " ")
    }

    static func shellQuote(_ value: String) -> String {
        if value.isEmpty { return "''" }
        let safe = value.utf8.allSatisfy { byte in
            byte < 0x80 && isShellSafeByte(byte)
        }
        if safe { return value }
        return "'" + value.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }
}

/// A saved launch profile: the full ProgramRun working set, versioned.
/// Guest-environment values are redacted on export unless explicitly included;
/// no other secrets are stored (the CLI takes none).
struct LaunchProfile: Codable, Sendable {
    static let currentSchemaVersion = 1
    var schemaVersion = currentSchemaVersion
    var name: String
    var trace: Bool? = nil
    var advanced = LaunchConfiguration()
    var programArguments: [String] = []
    var guestEnvironment: [(name: String, value: String)] = []
    var graphicsBackend: String = "reference"
    var companionPaths: [String] = []
    var standardInputPath: String? = nil
    var guestExportGuestPath: String? = nil
    var guestExportDestinationPath: String? = nil

    enum CodingKeys: String, CodingKey {
        case schemaVersion, name, trace, advanced, programArguments,
             guestEnvironment, graphicsBackend, companionPaths,
             standardInputPath, guestExportGuestPath, guestExportDestinationPath
    }

    private struct EnvEntry: Codable { var name: String; var value: String }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(schemaVersion, forKey: .schemaVersion)
        try c.encode(name, forKey: .name)
        try c.encode(trace, forKey: .trace)
        try c.encode(advanced, forKey: .advanced)
        try c.encode(programArguments, forKey: .programArguments)
        try c.encode(guestEnvironment.map { EnvEntry(name: $0.name, value: $0.value) }, forKey: .guestEnvironment)
        try c.encode(graphicsBackend, forKey: .graphicsBackend)
        try c.encode(companionPaths, forKey: .companionPaths)
        try c.encode(standardInputPath, forKey: .standardInputPath)
        try c.encode(guestExportGuestPath, forKey: .guestExportGuestPath)
        try c.encode(guestExportDestinationPath, forKey: .guestExportDestinationPath)
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        schemaVersion = try c.decodeIfPresent(Int.self, forKey: .schemaVersion) ?? 1
        guard schemaVersion == Self.currentSchemaVersion else {
            throw LaunchProfileError(message: "Unsupported profile schemaVersion \(schemaVersion) (expected 1).")
        }
        name = try c.decodeIfPresent(String.self, forKey: .name) ?? "Imported profile"
        trace = try c.decodeIfPresent(Bool.self, forKey: .trace)
        advanced = try c.decodeIfPresent(LaunchConfiguration.self, forKey: .advanced) ?? LaunchConfiguration()
        programArguments = try c.decodeIfPresent([String].self, forKey: .programArguments) ?? []
        guestEnvironment = (try c.decodeIfPresent([EnvEntry].self, forKey: .guestEnvironment) ?? [])
            .map { (name: $0.name, value: $0.value) }
        graphicsBackend = try c.decodeIfPresent(String.self, forKey: .graphicsBackend) ?? "reference"
        companionPaths = try c.decodeIfPresent([String].self, forKey: .companionPaths) ?? []
        standardInputPath = try c.decodeIfPresent(String.self, forKey: .standardInputPath)
        guestExportGuestPath = try c.decodeIfPresent(String.self, forKey: .guestExportGuestPath)
        guestExportDestinationPath = try c.decodeIfPresent(String.self, forKey: .guestExportDestinationPath)
    }

    init(name: String) { self.name = name }

    func jsonData(includeGuestEnvironmentValues: Bool) throws -> Data {
        var copy = self
        if !includeGuestEnvironmentValues {
            copy.guestEnvironment = guestEnvironment.map { (name: $0.name, value: "REDACTED") }
        }
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        return try encoder.encode(copy)
    }

    static func decode(_ data: Data) throws -> LaunchProfile {
        try JSONDecoder().decode(LaunchProfile.self, from: data)
    }
}

/// Persists named launch profiles in UserDefaults (same store family as the
/// existing HUD/graphics settings). Import/export is explicit file JSON with
/// guest-environment values redacted unless the user opts in.
@MainActor
@Observable
final class LaunchProfileStore {
    static let key = "LaunchProfilesV1"
    private let defaults: UserDefaults
    private(set) var profiles: [LaunchProfile] = []
    private(set) var loadError: String?

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        if let data = defaults.data(forKey: Self.key) {
            do {
                struct Envelope: Codable { var profiles: [LaunchProfile] }
                profiles = try JSONDecoder().decode(Envelope.self, from: data).profiles
            } catch {
                // Never overwrite an unreadable store.
                loadError = "Saved launch profiles could not be read and were left untouched: \(error.localizedDescription)"
                profiles = []
            }
        }
    }

    private func persist() {
        struct Envelope: Codable { var profiles: [LaunchProfile] }
        if let data = try? JSONEncoder().encode(Envelope(profiles: profiles)) {
            defaults.set(data, forKey: Self.key)
        }
    }

    @discardableResult
    func save(_ profile: LaunchProfile) -> Bool {
        if let index = profiles.firstIndex(where: { $0.name == profile.name }) {
            profiles[index] = profile
        } else {
            profiles.append(profile)
        }
        persist()
        return true
    }

    func delete(named name: String) {
        profiles.removeAll { $0.name == name }
        persist()
    }

    func exportJSON(profile: LaunchProfile, includeGuestEnvironmentValues: Bool) throws -> Data {
        try profile.jsonData(includeGuestEnvironmentValues: includeGuestEnvironmentValues)
    }

    @discardableResult
    func importJSON(_ data: Data) throws -> LaunchProfile {
        let profile = try LaunchProfile.decode(data)
        save(profile)
        return profile
    }
}

struct LaunchProfileError: LocalizedError {
    let message: String
    var errorDescription: String? { message }
}
