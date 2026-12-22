// SPDX-License-Identifier: GPL-3.0-or-later

import CoreGraphics
import CryptoKit
import Darwin
import Foundation

struct AuthoredPESessionImage: Equatable, Sendable {
    let url: URL

    fileprivate var isValid: Bool { url.isFileURL }
}

enum AuthoredPESessionBackend: String, CaseIterable, Sendable {
    case reference
    case metal
}

struct AuthoredPESessionConfiguration: Equatable, Sendable {
    let executable: AuthoredPESessionImage
    let companions: [AuthoredPESessionImage]
    let backend: AuthoredPESessionBackend
    var deterministicClock = true
    var environment: [GuestEnvironmentEntry] = []
    var guestFileExport: ProgramGuestFileExport? = nil
    var replayInputFile: URL? = nil
    var programArguments: [String] = []
    var standardInputFile: URL? = nil
    /// Stream the bounded binary presentation framing (`--present`) instead of
    /// the line transcript (`--pixels`). The live display consumes that framing.
    var binaryFrames = false
    /// Entry-image SHA-256 pin (64 hex). Identity check only, not authorization.
    var sha256: String? = nil
    /// Optional per-companion SHA-256 pin, parallel to `companions` ("" = none).
    /// A pin token is emitted only when non-empty: the CLI consumes the next
    /// non-flag token after --package as the pin attempt.
    var packageDigests: [String] = []
    var startupFiles: [StartupFileEntry] = []
    /// --gdk-runtime synthetic (the pe-session binary rejects `image`).
    var gdkRuntimeSynthetic = false
    var phaseSeconds: Int? = nil
    var maxSteps: Int? = nil
    var frameProfile = false
    var recordReplayFile: URL? = nil

    var images: [AuthoredPESessionImage] { [executable] + companions }

    func arguments() throws -> [String] {
        guard companions.count <= 255 else {
            throw AuthoredPESessionError("A session accepts up to 255 companion DLLs.")
        }
        guard images.allSatisfy(\.isValid) else {
            throw AuthoredPESessionError("Every guest file must be a local file URL.")
        }
        var result = [
            "--experimental", "--pe", executable.url.path,
            "--graphics-backend", backend.rawValue,
            binaryFrames ? "--present" : "--pixels",
        ]
        if let sha256 {
            guard sha256.count == 64, sha256.allSatisfy(\.isHexDigit) else {
                throw AuthoredPESessionError("--sha256 needs 64 hexadecimal digits.")
            }
            result += ["--sha256", sha256]
        }
        if let phaseSeconds {
            guard (1...60).contains(phaseSeconds) else {
                throw AuthoredPESessionError("--phase-seconds must be in 1...60.")
            }
            result += ["--phase-seconds", String(phaseSeconds)]
        }
        if let maxSteps {
            guard (1...10_000_000).contains(maxSteps) else {
                throw AuthoredPESessionError("--max-steps must be in 1...10000000.")
            }
            result += ["--max-steps", String(maxSteps)]
        }
        if gdkRuntimeSynthetic { result += ["--gdk-runtime", "synthetic"] }
        if frameProfile { result.append("--frame-profile") }
        for (index, companion) in companions.enumerated() {
            result += ["--package", companion.url.path]
            if index < packageDigests.count, !packageDigests[index].isEmpty {
                let pin = packageDigests[index]
                guard pin.count == 64, pin.allSatisfy(\.isHexDigit) else {
                    throw AuthoredPESessionError("Companion SHA-256 pins need 64 hexadecimal digits.")
                }
                result.append(pin)
            }
        }
        for file in startupFiles {
            guard !file.guestPath.isEmpty, !file.hostPath.isEmpty,
                  !file.guestPath.utf8.contains(0), !file.hostPath.utf8.contains(0) else {
                throw AuthoredPESessionError("--startup-file needs a guest path and a host path.")
            }
            result += ["--startup-file", file.guestPath, file.hostPath]
        }
        if let recordReplayFile {
            guard replayInputFile == nil else {
                throw AuthoredPESessionError("--record-replay cannot be combined with --replay.")
            }
            guard recordReplayFile.isFileURL, !recordReplayFile.path.isEmpty,
                  !recordReplayFile.path.utf8.contains(0) else {
                throw AuthoredPESessionError("Choose a local replay recording path.")
            }
            result += ["--record-replay", recordReplayFile.path]
        }
        result += try GuestEnvironmentEntry.commandArguments(environment)
        if let guestFileExport {
            if let error = ProgramGuestFileExport.validationError(
                guestPath: guestFileExport.guestPath, destination: guestFileExport.destination
            ) {
                throw AuthoredPESessionError(error)
            }
            result += ["--export-guest-file", guestFileExport.guestPath, guestFileExport.destination.path]
        }
        if let replayInputFile {
            guard replayInputFile.isFileURL, !replayInputFile.path.isEmpty, !replayInputFile.path.utf8.contains(0) else {
                throw AuthoredPESessionError("Choose a local replay input file.")
            }
            result += ["--replay", replayInputFile.path]
        }
        if let standardInputFile {
            guard standardInputFile.isFileURL, !standardInputFile.path.isEmpty,
                  !standardInputFile.path.utf8.contains(0) else {
                throw AuthoredPESessionError("Choose a local guest standard input file.")
            }
            result += ["--stdin-file", standardInputFile.path]
        }
        if deterministicClock || recordReplayFile != nil { result.append("--deterministic-clock") }
        if !programArguments.isEmpty {
            guard programArguments.allSatisfy({ !$0.utf8.contains(0) }) else {
                throw AuthoredPESessionError("Guest program arguments cannot contain NUL characters.")
            }
            result += ["--"]
            result += programArguments
        }
        return result
    }
}

struct StartupFileEntry: Equatable, Identifiable, Sendable {
    let id = UUID()
    var guestPath = ""
    var hostPath = ""
}

struct AuthoredPESessionFrame: Equatable, Sendable {
    let index: Int
    let width: Int
    let height: Int
    let rgba: Data
    let sha256: String

    var image: CGImage? {
        guard let provider = CGDataProvider(data: rgba as CFData) else { return nil }
        return CGImage(
            width: width, height: height, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: width * 4,
            space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.last.rawValue),
            provider: provider, decode: nil, shouldInterpolate: false, intent: .defaultIntent
        )
    }
}

struct AuthoredPESessionError: LocalizedError {
    let description: String

    init(_ description: String) { self.description = description }
    var errorDescription: String? { description }
}

enum AuthoredPESessionRecord: Equatable, Sendable {
    case ready
    case frame(AuthoredPESessionFrame)
    case done
}

/// The CLI writes an ASCII record per line. Buffer only one incomplete record.
struct AuthoredPESessionTranscript {
    static let maxFrames = 64
    static let maxDimension = 256
    private static let maxLine = maxDimension * maxDimension * 8 + 128
    private var line: [UInt8] = []
    private(set) var hasReceivedReady = false
    private var done = false
    private var frames = 0

    mutating func append(_ bytes: UnsafeBufferPointer<UInt8>,
                         publish: (AuthoredPESessionRecord) -> Void) throws {
        for byte in bytes {
            if byte == 10 {
                let record = try parseLine()
                line.removeAll(keepingCapacity: true)
                publish(record)
            } else {
                guard !done, line.count < Self.maxLine else {
                    throw AuthoredPESessionError("The session returned an oversized or trailing record.")
                }
                line.append(byte)
            }
        }
    }

    func end() throws {
        guard line.isEmpty else {
            throw AuthoredPESessionError("The session returned an incomplete record.")
        }
    }

    private mutating func parseLine() throws -> AuthoredPESessionRecord {
        let malformed = AuthoredPESessionError("The session returned an invalid frame or completion record.")
        guard !done, let text = String(bytes: line, encoding: .ascii) else { throw malformed }
        if !hasReceivedReady {
            guard text == "ready" else {
                throw AuthoredPESessionError("The session did not start with a ready record.")
            }
            hasReceivedReady = true
            return .ready
        }
        if text == "done frames=\(frames)" {
            done = true
            return .done
        }
        let fields = text.split(separator: " ", omittingEmptySubsequences: false)
        let index = frames + 1
        guard fields.count == 6, fields[0] == "frame", fields[1] == String(index),
              index <= Self.maxFrames,
              let width = dimension(fields[2], prefix: "width="),
              let height = dimension(fields[3], prefix: "height="),
              fields[4].hasPrefix("sha256="), fields[5].hasPrefix("rgba=")
        else { throw malformed }
        let hash = fields[4].dropFirst(7)
        let pixels = fields[5].dropFirst(5).utf8
        let byteCount = width * height * 4
        guard hash.utf8.count == 64, pixels.count == byteCount * 2 else { throw malformed }
        var rgba = Data(capacity: byteCount)
        var hex = pixels.makeIterator()
        while let high = hex.next(), let low = hex.next() {
            guard let a = nibble(high), let b = nibble(low) else { throw malformed }
            rgba.append(a * 16 + b)
        }
        let digest = SHA256.hash(data: rgba).map { String(format: "%02x", $0) }.joined()
        guard hash == digest else { throw AuthoredPESessionError("The session frame SHA-256 does not match its pixels.") }
        frames = index
        return .frame(AuthoredPESessionFrame(index: index, width: width, height: height, rgba: rgba, sha256: digest))
    }

    private func dimension(_ field: Substring, prefix: String) -> Int? {
        guard field.hasPrefix(prefix), let value = Int(field.dropFirst(prefix.count)),
              (1...Self.maxDimension).contains(value), field == "\(prefix)\(value)"
        else { return nil }
        return value
    }

    private func nibble(_ ascii: UInt8) -> UInt8? {
        switch ascii {
        case 48...57: ascii - 48
        case 97...102: ascii - 87
        default: nil
        }
    }
}

private enum AuthoredPESessionEvent: Sendable {
    case record(AuthoredPESessionRecord)
    case exited(reaped: Bool, status: Int32?, problem: String?, diagnostics: String)
}

nonisolated func pollAuthoredSessionOutput(
    hasExited: () -> Bool,
    poll: () -> Int32
) -> (available: Int32, drained: Bool) {
    // The launcher can write and exit between a timeout and its inspection.
    // Only an empty poll started after observing exit proves the pipe is drained.
    let exitedBeforePoll = hasExited()
    let available = poll()
    return (available, available == 0 && exitedBeforePoll)
}

nonisolated func authoredSessionOutputPollTimeout(
    now: DispatchTime, deadline: DispatchTime?, exitObservedAt: DispatchTime?
) -> Int32? {
    guard let deadline, now >= deadline else { return 100 }
    // After an on-time exit, read buffered output without waiting on a pipe
    // that another process might still hold open.
    guard let exitObservedAt, exitObservedAt < deadline else { return nil }
    return 0
}

nonisolated func authoredSessionExitProblem(
    observedAt: DispatchTime?, deadline: DispatchTime
) -> String? {
    guard let observedAt else { return "The session launcher did not exit after shutdown." }
    guard observedAt < deadline else {
        return "The session launcher did not exit before the shutdown deadline."
    }
    return nil
}

private final class SessionProcessState: @unchecked Sendable {
    private let lock = NSLock()
    private var input: FileHandle?
    private var cancelled = false
    private var outputClosed = false
    private var shutdownDeadline: DispatchTime?
    private var exitObservedAt: DispatchTime?
    private var status: Int32?
    private var stoppingDiagnostics = false
    private var diagnostics = ""

    init(input: FileHandle?) { self.input = input }

    var isCancelled: Bool { lock.withLock { cancelled } }
    var deadline: DispatchTime? { lock.withLock { shutdownDeadline } }
    var observedExitTime: DispatchTime? { lock.withLock { exitObservedAt } }
    var didExit: Bool { observedExitTime != nil }
    var exitStatus: Int32? { lock.withLock { status } }
    var shouldStopDiagnostics: Bool { lock.withLock { stoppingDiagnostics } }
    func cancel() {
        lock.withLock {
            guard !cancelled else { return }
            cancelled = true
            if outputClosed { try? closeInputLocked() }
        }
    }

    func disconnectOutput(_ output: FileHandle, abandonInput: Bool) {
        lock.withLock {
            // EOF on stdin requests Finish. Disconnect output first so the
            // supervisor abandons the session instead of publishing an export.
            try? output.close()
            outputClosed = true
            if cancelled || abandonInput { try? closeInputLocked() }
        }
    }
    func writeInput(_ bytes: Data) throws -> Bool {
        try lock.withLock {
            guard let input else { return false }
            try input.write(contentsOf: bytes)
            return true
        }
    }
    func closeInput() throws {
        try lock.withLock { try closeInputLocked() }
    }
    private func closeInputLocked() throws {
        guard let input else { return }
        self.input = nil
        try input.close()
    }
    func beginShutdown(by deadline: DispatchTime) {
        lock.withLock {
            guard !cancelled, shutdownDeadline == nil else { return }
            shutdownDeadline = deadline
        }
    }
    func outputPollTimeout() -> Int32? {
        lock.withLock {
            authoredSessionOutputPollTimeout(
                now: .now(), deadline: shutdownDeadline, exitObservedAt: exitObservedAt
            )
        }
    }
    func recordExit(_ status: Int32?) {
        lock.withLock {
            self.status = status
            exitObservedAt = .now()
        }
    }
    func stopDiagnostics() { lock.withLock { stoppingDiagnostics = true } }
    func storeDiagnostics(_ value: String) { lock.withLock { diagnostics = value } }
    func readDiagnostics() -> String { lock.withLock { diagnostics } }
}

/// The main actor sends input and requests Finish. Each read descriptor has
/// one background owner. Failure and cancellation disconnect output before
/// closing input so the launcher abandons the session.
@MainActor
private final class AuthoredPESessionProcess {
    let events: AsyncStream<AuthoredPESessionEvent>
    private let shutdownGrace: TimeInterval
    private let state: SessionProcessState

    init(executable: URL, configuration: AuthoredPESessionConfiguration, shutdownGrace: TimeInterval) throws {
        let process = Process()
        process.executableURL = executable
        process.arguments = try configuration.arguments()
        let stdin = configuration.replayInputFile == nil ? Pipe() : nil
        let stdout = Pipe()
        let stderr = Pipe()
        let input = stdin?.fileHandleForWriting
        if let input, fcntl(input.fileDescriptor, F_SETNOSIGPIPE, 1) != 0 {
            throw AuthoredPESessionError("Could not configure the session input pipe.")
        }
        if let stdin {
            process.standardInput = stdin
        } else {
            process.standardInput = FileHandle.nullDevice
        }
        process.standardOutput = stdout
        process.standardError = stderr

        var accessURLs = configuration.images.map(\.url)
        if let destination = configuration.guestFileExport?.destination {
            accessURLs.append(destination)
        }
        if let replayInputFile = configuration.replayInputFile {
            accessURLs.append(replayInputFile)
        }
        if let standardInputFile = configuration.standardInputFile {
            accessURLs.append(standardInputFile)
        }
        let scoped = accessURLs.filter { $0.startAccessingSecurityScopedResource() }
        let state = SessionProcessState(input: input)
        let exit = DispatchSemaphore(value: 0)
        process.terminationHandler = { child in
            let status = child.terminationReason == .exit ? child.terminationStatus : nil
            state.recordExit(status)
            for url in scoped { url.stopAccessingSecurityScopedResource() }
            exit.signal()
        }
        do {
            try process.run()
        } catch {
            for url in scoped { url.stopAccessingSecurityScopedResource() }
            throw error
        }
        self.state = state
        self.shutdownGrace = shutdownGrace
        try? stdin?.fileHandleForReading.close()
        try? stdout.fileHandleForWriting.close()
        try? stderr.fileHandleForWriting.close()

        let (events, continuation) = AsyncStream<AuthoredPESessionEvent>.makeStream()
        self.events = events
        let output = stdout.fileHandleForReading
        let errors = stderr.fileHandleForReading
        let replayShutdownGrace = stdin == nil ? shutdownGrace : nil
        let drain = DispatchGroup()
        drain.enter()
        DispatchQueue.global(qos: .userInitiated).async {
            state.storeDiagnostics(Self.collectDiagnostics(errors, state: state))
            try? errors.close()
            drain.leave()
        }
        DispatchQueue.global(qos: .userInitiated).async {
            let (problem, abandonInput) = Self.readRecords(
                output, state: state, replayShutdownGrace: replayShutdownGrace, continuation: continuation
            )
            state.disconnectOutput(output, abandonInput: abandonInput)
            let deadline = state.deadline ?? .now() + shutdownGrace
            // A pending semaphore signal can succeed even after its wait
            // deadline. Check the recorded exit before reporting a success.
            let exitProblem = Self.awaitExit(process, semaphore: exit, deadline: deadline)
                ?? authoredSessionExitProblem(observedAt: state.observedExitTime, deadline: deadline)
            if drain.wait(timeout: .now() + .milliseconds(250)) == .timedOut {
                state.stopDiagnostics()
                _ = drain.wait(timeout: .now() + .milliseconds(250))
            }
            let reaped = state.didExit
            continuation.yield(.exited(
                reaped: reaped, status: state.exitStatus, problem: reaped ? problem ?? exitProblem : exitProblem,
                diagnostics: state.readDiagnostics()
            ))
            continuation.finish()
        }
    }

    func send(_ value: UInt32) throws -> Bool {
        try state.writeInput(Data("\(value)\n".utf8))
    }

    func finish() throws {
        state.beginShutdown(by: .now() + shutdownGrace)
        try state.closeInput()
    }

    func cancel() {
        state.cancel()
    }

    deinit {
        state.cancel()
    }

    private nonisolated static func awaitExit(
        _ process: Process, semaphore: DispatchSemaphore, deadline: DispatchTime
    ) -> String? {
        if semaphore.wait(timeout: deadline) == .success { return nil }
        // The bundled supervisor has its own guest deadline. Let it close and
        // reap the worker cooperatively before escalating on this child only.
        let pid = process.processIdentifier
        var forced = false
        if pid > 1 && process.isRunning {
            forced = Darwin.kill(pid, SIGTERM) == 0
        }
        if semaphore.wait(timeout: .now() + .milliseconds(500)) == .timedOut {
            if pid > 1 && process.isRunning && Darwin.kill(pid, SIGKILL) == 0 {
                forced = true
            }
            if semaphore.wait(timeout: .now() + .seconds(1)) == .timedOut {
                return "The session launcher did not exit after shutdown."
            }
        }
        return forced ? "The session launcher had to be terminated after shutdown." : nil
    }

    private nonisolated static func readRecords(
        _ output: FileHandle,
        state: SessionProcessState,
        replayShutdownGrace: TimeInterval?,
        continuation: AsyncStream<AuthoredPESessionEvent>.Continuation
    ) -> (problem: String?, abandonInput: Bool) {
        let descriptor = output.fileDescriptor
        var watched = pollfd(fd: descriptor, events: Int16(POLLIN), revents: 0)
        var transcript = AuthoredPESessionTranscript()
        var buffer = [UInt8](repeating: 0, count: 8192)
        do {
            while !state.isCancelled {
                guard let timeout = state.outputPollTimeout() else {
                    throw AuthoredPESessionError("The session output did not close before the shutdown deadline.")
                }
                let (available, drained) = pollAuthoredSessionOutput(
                    hasExited: { state.didExit },
                    poll: { Darwin.poll(&watched, 1, timeout) }
                )
                if drained {
                    try transcript.end()
                    return (nil, !transcript.hasReceivedReady)
                }
                if available == 0 || (available < 0 && errno == EINTR) { continue }
                guard available > 0 else { throw AuthoredPESessionError("Could not monitor session output.") }
                let count = buffer.withUnsafeMutableBytes { Darwin.read(descriptor, $0.baseAddress, $0.count) }
                if count == 0 {
                    try transcript.end()
                    return (nil, !transcript.hasReceivedReady)
                }
                if count < 0 && errno == EINTR { continue }
                guard count > 0 else { throw AuthoredPESessionError("Could not read session output.") }
                try buffer.withUnsafeBufferPointer { bytes in
                    try transcript.append(UnsafeBufferPointer(start: bytes.baseAddress, count: count)) { record in
                        // Start the replay deadline before the main actor receives Done.
                        if case .done = record, let replayShutdownGrace {
                            state.beginShutdown(by: .now() + replayShutdownGrace)
                        }
                        continuation.yield(.record(record))
                    }
                }
            }
            return (nil, false)
        } catch {
            return (error.localizedDescription, true)
        }
    }

    private nonisolated static func collectDiagnostics(_ errors: FileHandle, state: SessionProcessState) -> String {
        let limit = 16 * 1024
        var diagnostics = Data()
        var truncated = false
        var buffer = [UInt8](repeating: 0, count: 4096)
        let descriptor = errors.fileDescriptor
        var watched = pollfd(fd: descriptor, events: Int16(POLLIN), revents: 0)
        while !state.shouldStopDiagnostics {
            let available = Darwin.poll(&watched, 1, 100)
            if available == 0 || (available < 0 && errno == EINTR) { continue }
            guard available > 0 else { break }
            let count = buffer.withUnsafeMutableBytes { Darwin.read(descriptor, $0.baseAddress, $0.count) }
            if count < 0 && errno == EINTR { continue }
            guard count > 0 else { break }
            let retained = min(count, limit - diagnostics.count)
            diagnostics.append(contentsOf: buffer.prefix(retained))
            truncated = truncated || retained < count
        }
        let text = String(decoding: diagnostics, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
        return truncated ? text + "\nSession diagnostics were truncated." : text
    }
}

@MainActor
@Observable
final class AuthoredPESessionModel {
    enum Phase: Equatable {
        case idle, starting, ready, rendering, replaying, stopping, finished, failed, cancelled
    }

    private(set) var phase = Phase.idle
    private(set) var launchConfiguration: AuthoredPESessionConfiguration?
    private(set) var frame: AuthoredPESessionFrame?
    private(set) var frames = 0
    private(set) var statusText = ""
    private(set) var completedReplayPlan: AuthoredPEReplayPlan?

    private let executable: URL?
    private let shutdownGrace: TimeInterval
    @ObservationIgnored private var process: AuthoredPESessionProcess?
    @ObservationIgnored private var eventTask: Task<Void, Never>?
    @ObservationIgnored private var receivedDone = false
    @ObservationIgnored private var cancelled = false
    @ObservationIgnored private var failure: String?
    @ObservationIgnored private var pendingReplayInput: UInt32?
    @ObservationIgnored private var recordedReplayInputs: [UInt32] = []

    init(executable: URL? = AuthoredPESessionModel.workerURL(), shutdownGrace: TimeInterval = 17) {
        self.executable = executable
        self.shutdownGrace = shutdownGrace
    }

    nonisolated static func workerURL() -> URL? {
        if let override = ProcessInfo.processInfo.environment["XENORA_PE_SESSION"], !override.isEmpty {
            return URL(fileURLWithPath: override)
        }
        let bundled = Bundle.main.executableURL?.deletingLastPathComponent()
            .appendingPathComponent("xenora-pe-session")
        guard let bundled, FileManager.default.isExecutableFile(atPath: bundled.path) else { return nil }
        return bundled
    }

    func start(_ configuration: AuthoredPESessionConfiguration) {
        guard process == nil else { return }
        completedReplayPlan = nil
        pendingReplayInput = nil
        recordedReplayInputs.removeAll()
        frames = 0
        frame = nil
        statusText = ""
        launchConfiguration = configuration
        receivedDone = false
        cancelled = false
        failure = nil
        guard let executable else {
            setPhase(.failed, "The bundled PE session launcher was not found.")
            return
        }
        do {
            let process = try AuthoredPESessionProcess(
                executable: executable, configuration: configuration, shutdownGrace: shutdownGrace
            )
            self.process = process
            setPhase(.starting, "Starting session…")
            let events = process.events
            // One consumer owns the stream for the process lifetime. Keeping
            // the task lets the model cancel it when the session is replaced or
            // torn down; the weak self capture avoids a task/model cycle.
            eventTask?.cancel()
            eventTask = Task { [weak self] in
                for await event in events {
                    guard let self else { return }
                    self.receive(event)
                }
            }
        } catch {
            setPhase(.failed, error.localizedDescription)
        }
    }

    func send(_ input: UInt32) {
        guard phase == .ready, frames < AuthoredPESessionTranscript.maxFrames, let process else { return }
        do {
            // The reader may have abandoned the session before its error reaches the model.
            guard try process.send(input) else { return }
            setPhase(.rendering, "Waiting for frame \(frames + 1)…")
            if shouldRecordReplay { pendingReplayInput = input }
        } catch {
            abort("Could not write the session input.")
        }
    }

    func finish() {
        guard phase == .ready, let process else { return }
        setPhase(.stopping, "Waiting for guest cleanup…")
        do {
            try process.finish()
        } catch {
            abort("Could not close the session input.")
        }
    }

    private var isReplay: Bool { launchConfiguration?.replayInputFile != nil }
    private var shouldRecordReplay: Bool { launchConfiguration?.deterministicClock == true && !isReplay }

    var canCancel: Bool {
        process != nil && !cancelled && !receivedDone && failure == nil
    }

    func cancel() {
        guard canCancel, let process else { return }
        cancelled = true
        setPhase(.stopping, "Cancelling session…")
        process.cancel()
    }

    private func receive(_ event: AuthoredPESessionEvent) {
        switch event {
        case .record(let record):
            guard !cancelled, failure == nil else { return }
            switch record {
            case .ready where phase == .starting:
                if isReplay {
                    setPhase(.replaying, "Replaying inputs…")
                } else {
                    setPhase(.ready, "Ready for input.")
                }
            case .frame(let presented) where phase == .replaying:
                frame = presented
                frames = presented.index
                statusText = "Frame \(frames) verified. Replaying inputs…"
            case .frame(let presented) where phase == .rendering:
                if let input = pendingReplayInput {
                    recordedReplayInputs.append(input)
                    pendingReplayInput = nil
                }
                frame = presented
                frames = presented.index
                let status = frames == AuthoredPESessionTranscript.maxFrames
                    ? "Frame limit reached. Finish the session to verify guest cleanup."
                    : "Frame \(frames) verified. Ready for input."
                setPhase(.ready, status)
            case .done where phase == .replaying || phase == .stopping:
                receivedDone = true
                setPhase(.stopping, "Waiting for the session launcher to exit…")
            default:
                abort("The session returned a record outside the expected phase.")
            }
        case .exited(let reaped, let status, let problem, let diagnostics):
            process = nil
            eventTask = nil
            if !reaped {
                setPhase(.failed, problem ?? "The session launcher did not exit after shutdown.")
            } else if cancelled {
                let message = isReplay && launchConfiguration?.guestFileExport != nil
                    ? "Replay cancelled. Check the destination for an export that may already have been published."
                    : "Session cancelled."
                setPhase(.cancelled, message)
            } else if let failure = failure ?? problem {
                setPhase(.failed, failure)
            } else if status == 0 && receivedDone {
                if shouldRecordReplay {
                    completedReplayPlan = AuthoredPEReplayPlan(inputs: recordedReplayInputs)
                }
                setPhase(.finished, "Session finished with \(frames) verified frames.")
            } else if !diagnostics.isEmpty {
                setPhase(.failed, diagnostics)
            } else if let status, status != 0 {
                setPhase(.failed, "The session launcher exited with status \(status).")
            } else {
                setPhase(.failed, "The session ended without a clean completion.")
            }
        }
    }

    private func abort(_ message: String) {
        failure = message
        setPhase(.stopping, message)
        process?.cancel()
    }

    private func setPhase(_ value: Phase, _ message: String) {
        statusText = message
        phase = value
    }
}
