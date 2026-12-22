// SPDX-License-Identifier: GPL-3.0-or-later
//
// Bundled-tool commands (doctor, profiles, saves, present, probe, shaders,
// imports, demo, info, xenora-session) built as typed argument arrays and run
// through the same bounded subprocess machinery as program runs. Builders are
// pure functions so parity tests can compare them against the CLI parsers in
// crates/cli without launching anything.

import Foundation

/// Resolves bundled helper binaries next to the app (or $XENORA_* overrides).
enum BundledTools {
    static func url(named name: String, overrideKey: String,
                    environment: [String: String] = ProcessInfo.processInfo.environment) -> URL? {
        if let value = environment[overrideKey], !value.isEmpty {
            return URL(fileURLWithPath: value)
        }
        guard let dir = Bundle.main.executableURL?.deletingLastPathComponent() else { return nil }
        let candidate = dir.appendingPathComponent(name)
        return FileManager.default.isExecutableFile(atPath: candidate.path) ? candidate : nil
    }

    static func cli(environment: [String: String] = ProcessInfo.processInfo.environment) -> URL? {
        url(named: "xenora-cli", overrideKey: "XENORA_CLI", environment: environment)
    }

    static func peSession(environment: [String: String] = ProcessInfo.processInfo.environment) -> URL? {
        url(named: "xenora-pe-session", overrideKey: "XENORA_PE_SESSION", environment: environment)
    }

    static func session(environment: [String: String] = ProcessInfo.processInfo.environment) -> URL? {
        url(named: "xenora-session", overrideKey: "XENORA_SESSION", environment: environment)
    }
}

/// User-facing audio environment settings (docs/configuration.md stable vars).
/// Applied only to subprocess environments the app creates; never written to
/// the app's own process environment.
struct AudioOutputSettings: Equatable, Sendable {
    var output: String? = nil          // nil | coreaudio | offline
    var interpolation: String? = nil   // nil | linear | cubic

    func environmentOverrides() -> [String: String] {
        var env: [String: String] = [:]
        if let output { env["XENORA_AUDIO_OUTPUT"] = output }
        if let interpolation { env["XENORA_AUDIO_INTERPOLATION"] = interpolation }
        return env
    }

    func childEnvironment(base: [String: String] = ProcessInfo.processInfo.environment) -> [String: String] {
        base.merging(environmentOverrides()) { _, new in new }
    }
}

enum ToolCommands {
    static func doctor(json: Bool = false, markdown: Bool = false, verbose: Bool = false,
                       selfTest: Bool = false, pe: URL? = nil, microsoftGameConfig: URL? = nil,
                       content: URL? = nil, saveDir: URL? = nil, output: URL? = nil) -> [String] {
        precondition(!(json && markdown), "doctor --json/--markdown are mutually exclusive in the CLI")
        var a = ["doctor"]
        if json { a.append("--json") }
        if markdown { a.append("--markdown") }
        if verbose { a.append("--verbose") }
        if selfTest { a.append("--self-test") }
        if let pe { a += ["--pe", pe.path] }
        if let microsoftGameConfig { a += ["--microsoft-game-config", microsoftGameConfig.path] }
        if let content { a += ["--content", content.path] }
        if let saveDir { a += ["--save-dir", saveDir.path] }
        if let output { a += ["--output", output.path] }
        return a
    }

    static func info() -> [String] { ["info"] }
    static func demo() -> [String] { ["demo"] }

    static func present(mode: String = "headless", resolution: String? = nil,
                        width: Int? = nil, height: Int? = nil,
                        fullscreen: Bool = false, frames: Int = 120) -> [String] {
        var a = ["present", "--mode", mode]
        if let resolution { a += ["--resolution", resolution] }
        if let width { a += ["--width", String(width)] }
        if let height { a += ["--height", String(height)] }
        if fullscreen { a.append("--fullscreen") }
        a += ["--frames", String(frames)]
        return a
    }

    static func probe(pe: URL, reportDir: URL? = nil) -> [String] {
        var a = ["probe", "--pe", pe.path]
        if let reportDir { a += ["--report", reportDir.path] }
        return a
    }

    static func shadersCoverage(json: Bool) -> [String] {
        json ? ["shaders", "coverage", "--json"] : ["shaders", "coverage"]
    }

    static func shadersInspect(_ file: URL) -> [String] { ["shaders", "inspect", file.path] }

    static func importsSync(reportDir: URL? = nil, check: Bool = false) -> [String] {
        var a = ["imports", "sync"]
        if let reportDir { a += ["--report", reportDir.path] }
        if check { a.append("--check") }
        return a
    }

    static func importsGenerate(pe: URL? = nil, csv: URL? = nil, outDir: URL? = nil, check: Bool = false) -> [String] {
        var a = ["imports", "generate"]
        if let pe { a += ["--pe", pe.path] }
        if let csv { a += ["--csv", csv.path] }
        if let outDir { a += ["--out", outDir.path] }
        if check { a.append("--check") }
        return a
    }

    static func importsMetadataSync(outDir: URL? = nil) -> [String] {
        var a = ["imports", "metadata", "sync"]
        if let outDir { a += ["--out", outDir.path] }
        return a
    }

    static func importsVerify() -> [String] { ["imports", "verify"] }

    static func profilesList(root: URL? = nil) -> [String] {
        var a = ["profiles", "list"]
        if let root { a += ["--root", root.path] }
        return a
    }

    static func profilesInspect(key: String, root: URL? = nil) -> [String] {
        var a = ["profiles", "inspect", key]
        if let root { a += ["--root", root.path] }
        return a
    }

    static func profilesCreate(key: String, displayName: String, locale: String? = nil,
                               region: String? = nil, root: URL? = nil) -> [String] {
        var a = ["profiles", "create", key, "--display-name", displayName]
        if let locale { a += ["--locale", locale] }
        if let region { a += ["--region", region] }
        if let root { a += ["--root", root.path] }
        return a
    }

    static func savesList(root: URL? = nil, session: String? = nil) -> [String] {
        var a = ["saves", "list"]
        if let root { a += ["--root", root.path] }
        if let session { a += ["--session", session] }
        return a
    }

    static func savesInspect(container: String, root: URL? = nil, session: String? = nil) -> [String] {
        var a = ["saves", "inspect", "--container", container]
        if let root { a += ["--root", root.path] }
        if let session { a += ["--session", session] }
        return a
    }

    static func savesBackup(container: String, file: URL, previous: Bool = false,
                            root: URL? = nil, session: String? = nil) -> [String] {
        var a = ["saves", "backup", "--container", container, "--file", file.path]
        if previous { a.append("--previous") }
        if let root { a += ["--root", root.path] }
        if let session { a += ["--session", session] }
        return a
    }

    static func savesRestore(container: String, file: URL, root: URL? = nil, session: String? = nil) -> [String] {
        var a = ["saves", "restore", "--container", container, "--file", file.path]
        if let root { a += ["--root", root.path] }
        if let session { a += ["--session", session] }
        return a
    }

    static func sessionRun(workload: String = "persistent", backend: String = "metal",
                           steps: Int? = nil, frameDir: URL? = nil,
                           directions: [String] = []) -> [String] {
        var a = ["--workload", workload, "--backend", backend]
        if let steps { a += ["--steps", String(steps)] }
        if let frameDir { a += ["--frame-dir", frameDir.path] }
        a += directions
        return a
    }

    static func sessionInteractive(workload: String = "persistent", backend: String = "metal") -> [String] {
        ["--workload", workload, "--backend", backend, "--interactive"]
    }
}

// MARK: - Doctor JSON (schema_version 1, crates/cli/src/doctor.rs)

struct DoctorReport: Decodable, Equatable, Sendable {
    let schemaVersion: Int
    let xenoraVersion: String?
    let target: String?
    let facts: [String: JSONValue]
    let checks: [Check]
    let summary: Summary

    struct Check: Decodable, Equatable, Sendable {
        let section: String
        let name: String
        let status: String
        let detail: String
    }

    struct Summary: Decodable, Equatable, Sendable {
        let pass: Int
        let warn: Int
        let fail: Int
        let skip: Int
        let unknown: Int
    }

    enum CodingKeys: String, CodingKey {
        case schemaVersion = "schema_version"
        case xenoraVersion = "xenora_version"
        case target, facts, checks, summary
    }

    static func parse(_ text: String) -> DoctorReport? {
        guard let data = text.data(using: .utf8) else { return nil }
        return try? JSONDecoder().decode(DoctorReport.self, from: data)
    }
}

enum JSONValue: Decodable, Equatable, Sendable {
    case string(String), number(Double), bool(Bool), null

    init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        if let b = try? c.decode(Bool.self) { self = .bool(b) }
        else if let n = try? c.decode(Double.self) { self = .number(n) }
        else if let s = try? c.decode(String.self) { self = .string(s) }
        else { self = .null }
    }

    var display: String {
        switch self {
        case .string(let s): return s
        case .number(let n): return n == n.rounded() ? String(Int(n)) : String(n)
        case .bool(let b): return b ? "true" : "false"
        case .null: return "—"
        }
    }
}

// MARK: - Bounded streaming subprocess runner (tools)

struct ToolRunResult: Sendable {
    var status: Int32? = nil
    var stdoutData = Data()
    var stderrData = Data()
    var truncated = false
    var timedOut = false
    var launchError: String? = nil
    var stdoutText: String { String(decoding: stdoutData, as: UTF8.self) }
    var stderrText: String { String(decoding: stderrData, as: UTF8.self) }
}

/// Runs a bundled helper with pipes drained on reader queues (no deadlock),
/// bounded capture, optional wall timeout, and cancellation via SIGTERM then
/// SIGKILL. Chunk callbacks receive raw bytes; consumers decode accumulated
/// buffers so split UTF-8 sequences and partial lines render correctly.
final class ToolProcessRunner: @unchecked Sendable {
    static let defaultLimit = 512 * 1024

    private let lock = NSLock()
    private var process: Process?
    private var cancelled = false

    func cancel() {
        lock.lock()
        cancelled = true
        let p = process
        lock.unlock()
        guard let p, p.isRunning else { return }
        p.terminate()
        DispatchQueue.global().asyncAfter(deadline: .now() + 2) { [weak self] in
            guard let p = self?.snapshotProcess(), p.isRunning else { return }
            Darwin.kill(p.processIdentifier, Darwin.SIGKILL)
        }
    }

    private func snapshotProcess() -> Process? {
        lock.lock(); defer { lock.unlock() }; return process
    }

    func run(executable: URL, arguments: [String], environment: [String: String]? = nil,
             stdinData: Data? = nil, timeout: TimeInterval? = nil, limit: Int = ToolProcessRunner.defaultLimit,
             onChunk: (@Sendable (Bool, Data) -> Void)? = nil) -> ToolRunResult {
        var result = ToolRunResult()
        let p = Process()
        p.executableURL = executable
        p.arguments = arguments
        if let environment { p.environment = environment }
        let outPipe = Pipe(), errPipe = Pipe()
        p.standardOutput = outPipe
        p.standardError = errPipe
        if let stdinData {
            let pipe = Pipe()
            p.standardInput = pipe
            pipe.fileHandleForWriting.write(stdinData)
            try? pipe.fileHandleForWriting.close()
        }
        let done = DispatchSemaphore(value: 0)
        p.terminationHandler = { _ in done.signal() }
        lock.lock(); process = p; let wasCancelled = cancelled; lock.unlock()
        do { try p.run() } catch {
            result.launchError = error.localizedDescription
            return result
        }
        if wasCancelled { cancel() }

        final class ChunkBox: @unchecked Sendable {
            let lock = NSLock()
            var out = Data()
            var err = Data()
            var truncated = false
            var remaining = 2
        }
        let box = ChunkBox()
        let group = DispatchGroup()
        func attach(_ handle: FileHandle, isStderr: Bool) {
            group.enter()
            handle.readabilityHandler = { h in
                box.lock.lock()
                let chunk = h.availableData
                if chunk.isEmpty {
                    h.readabilityHandler = nil
                    box.remaining -= 1
                    let last = box.remaining == 0
                    box.lock.unlock()
                    if last { group.leave() }
                    return
                }
                if isStderr {
                    let room = limit - box.err.count
                    if room > 0 { box.err.append(chunk.prefix(room)) }
                    if chunk.count > room { box.truncated = true }
                } else {
                    let room = limit - box.out.count
                    if room > 0 { box.out.append(chunk.prefix(room)) }
                    if chunk.count > room { box.truncated = true }
                }
                box.lock.unlock()
                onChunk?(isStderr, chunk)
            }
        }
        attach(outPipe.fileHandleForReading, isStderr: false)
        attach(errPipe.fileHandleForReading, isStderr: true)

        let deadline = timeout.map { Date().addingTimeInterval($0) }
        while true {
            if done.wait(timeout: .now() + .milliseconds(50)) == .success { break }
            // A cancelled detached task must still tear its child down: cancel
            // is cooperative, so translate it into the process cancellation the
            // loop already waits on.
            if Task.isCancelled { cancel() }
            let lockedCancelled = { lock.lock(); defer { lock.unlock() }; return cancelled }()
            if lockedCancelled {
                if !p.isRunning { break }
            } else if let deadline, Date() > deadline {
                result.timedOut = true
                cancel()
                _ = done.wait(timeout: .now() + .seconds(3))
                break
            }
        }
        _ = group.wait(timeout: .now() + .milliseconds(500))
        outPipe.fileHandleForReading.readabilityHandler = nil
        errPipe.fileHandleForReading.readabilityHandler = nil
        if p.terminationReason == .exit { result.status = p.terminationStatus }
        box.lock.lock(); result.stdoutData = box.out; result.stderrData = box.err; result.truncated = box.truncated; box.lock.unlock()
        return result
    }
}
