// SPDX-License-Identifier: GPL-3.0-or-later
//
// Owns the `xenora-pe-session --present` child and its pipes. The model owns the
// UI state; this class owns only the process, one reader thread per pipe, and the
// cooperative shutdown deadline. It never decodes a frame itself: the reader
// feeds `LiveGuestStreamDecoder` and hands complete messages to the model.
//
// Shutdown follows the same rules as the line-protocol session driver: output is
// disconnected before input, and only a poll that starts after the child was
// observed exiting proves the presentation pipe is drained.

import Darwin
import Foundation

/// Opt-in transport trace. Enable with `XENORA_LIVE_DEBUG=1` when the
/// presentation stream needs diagnosis; it writes to standard error only.
func liveDebugLog(_ message: @autoclosure () -> String) {
    guard ProcessInfo.processInfo.environment["XENORA_LIVE_DEBUG"] == "1" else { return }
    FileHandle.standardError.write(Data(("live: " + message() + "\n").utf8))
}

struct LiveGuestExit: Equatable, Sendable {
    let status: Int32?
    let reaped: Bool
    let problem: String?
    let diagnostics: String
}

enum LiveGuestEvent: Sendable {
    case message(LiveGuestMessage)
    case transportFailure(String)
    case exit(LiveGuestExit)
}

private final class LiveGuestProcessState: @unchecked Sendable {
    private let lock = NSLock()
    private var input: FileHandle?
    private var cancelled = false
    private var outputClosed = false
    private var status: Int32?
    private var exitObservedAt: DispatchTime?
    private var shutdownDeadline: DispatchTime?
    private var stoppingDiagnostics = false
    private var diagnostics = ""

    init(input: FileHandle?) { self.input = input }

    var isCancelled: Bool { lock.withLock { cancelled } }
    var didExit: Bool { observedExitTime != nil }
    var observedExitTime: DispatchTime? { lock.withLock { exitObservedAt } }
    var exitStatus: Int32? { lock.withLock { status } }
    var deadline: DispatchTime? { lock.withLock { shutdownDeadline } }
    var shouldStopDiagnostics: Bool { lock.withLock { stoppingDiagnostics } }

    func cancel() {
        lock.withLock {
            guard !cancelled else { return }
            cancelled = true
            // Wait for the reader to release the output pipe so the supervisor
            // sees an abandoned session rather than a Finish request.
            if outputClosed { try? closeInputLocked() }
        }
    }

    func disconnectOutput(_ output: FileHandle, abandonInput: Bool) {
        lock.withLock {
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

    private func closeInputLocked() throws {
        guard let input else { return }
        self.input = nil
        try input.close()
    }
}

/// The child process that streams live guest frames.
final class LiveGuestProcess: @unchecked Sendable {
    private let state: LiveGuestProcessState
    private let process: Process
    private let exitSemaphore = DispatchSemaphore(value: 0)
    private let stderrGroup = DispatchGroup()
    private let readerGroup = DispatchGroup()
    private let shutdownGrace: TimeInterval

    init(
        executable: URL,
        configuration: AuthoredPESessionConfiguration,
        shutdownGrace: TimeInterval,
        emit: @escaping @Sendable (LiveGuestEvent) -> Void
    ) throws {
        var configuration = configuration
        // The live display always consumes the binary framing.
        configuration.binaryFrames = true

        let process = Process()
        process.executableURL = executable
        process.arguments = try configuration.arguments()

        let stdin = Pipe()
        let stdout = Pipe()
        let stderr = Pipe()
        let input = stdin.fileHandleForWriting
        if fcntl(input.fileDescriptor, F_SETNOSIGPIPE, 1) != 0 {
            throw AuthoredPESessionError("Could not configure the session input pipe.")
        }
        process.standardInput = stdin
        process.standardOutput = stdout
        process.standardError = stderr

        var accessURLs = configuration.images.map(\.url)
        if let destination = configuration.guestFileExport?.destination {
            accessURLs.append(destination)
        }
        if let replay = configuration.replayInputFile { accessURLs.append(replay) }
        if let standardInput = configuration.standardInputFile { accessURLs.append(standardInput) }
        let scoped = accessURLs.filter { $0.startAccessingSecurityScopedResource() }

        let state = LiveGuestProcessState(input: input)
        let exitSemaphore = self.exitSemaphore
        process.terminationHandler = { child in
            let status = child.terminationReason == .exit ? child.terminationStatus : nil
            state.recordExit(status)
            for url in scoped { url.stopAccessingSecurityScopedResource() }
            exitSemaphore.signal()
        }
        do {
            try process.run()
        } catch {
            for url in scoped { url.stopAccessingSecurityScopedResource() }
            throw error
        }
        liveDebugLog("spawned pid=\(process.processIdentifier) args=\(process.arguments ?? [])")
        self.process = process
        self.state = state
        self.shutdownGrace = shutdownGrace

        // Keep only the ends this process uses.
        try? stdin.fileHandleForReading.close()
        try? stdout.fileHandleForWriting.close()
        try? stderr.fileHandleForWriting.close()

        let output = stdout.fileHandleForReading
        let errors = stderr.fileHandleForReading

        // The reader closures own the state, process and semaphores they use
        // instead of retaining self. That lets this object deinitialize (and
        // cancel the readers) even while a pipe is still draining.
        let stderrGroup = self.stderrGroup
        let readerGroup = self.readerGroup
        stderrGroup.enter()
        readerGroup.enter()
        DispatchQueue.global(qos: .userInitiated).async {
            defer { readerGroup.leave() }
            state.storeDiagnostics(Self.collectDiagnostics(errors, state: state))
            try? errors.close()
            stderrGroup.leave()
        }

        readerGroup.enter()
        DispatchQueue.global(qos: .userInitiated).async {
            defer { readerGroup.leave() }
            let (problem, abandonInput) = Self.readFrames(output, state: state, emit: emit)
            state.disconnectOutput(output, abandonInput: abandonInput)
            let deadline = state.deadline ?? .now() + shutdownGrace
            let exitProblem = Self.awaitExit(process, semaphore: exitSemaphore, deadline: deadline)
                ?? authoredSessionExitProblem(observedAt: state.observedExitTime, deadline: deadline)
            if stderrGroup.wait(timeout: .now() + .milliseconds(250)) == .timedOut {
                state.stopDiagnostics()
                _ = stderrGroup.wait(timeout: .now() + .milliseconds(250))
            }
            emit(.exit(LiveGuestExit(
                status: state.exitStatus,
                reaped: state.didExit,
                problem: problem ?? exitProblem,
                diagnostics: state.readDiagnostics()
            )))
        }
    }

    func send(_ word: UInt32) throws -> Bool {
        try state.writeInput(Data("\(word)\n".utf8))
    }

    /// Requests guest cleanup by closing the input pipe, which the supervisor
    /// turns into a Stop request.
    func finish() throws {
        state.beginShutdown(by: .now() + shutdownGrace)
        try state.closeInput()
    }

    func cancel() {
        state.cancel()
    }

    deinit {
        state.cancel()
        // The readers no longer retain self, so a bounded join here is safe:
        // a normal exit has already left the group, and a stuck pipe cannot
        // block teardown indefinitely.
        _ = readerGroup.wait(timeout: .now() + .milliseconds(250))
    }

    private nonisolated static func readFrames(
        _ output: FileHandle,
        state: LiveGuestProcessState,
        emit: @escaping @Sendable (LiveGuestEvent) -> Void
    ) -> (problem: String?, abandonInput: Bool) {
        var decoder = LiveGuestStreamDecoder()
        let descriptor = output.fileDescriptor
        var watched = pollfd(fd: descriptor, events: Int16(POLLIN), revents: 0)
        var buffer = [UInt8](repeating: 0, count: 1 << 16)
        liveDebugLog("reader started cancelled=\(state.isCancelled) fd=\(descriptor)")
        do {
            while !state.isCancelled {
                guard let timeout = state.outputPollTimeout() else {
                    throw AuthoredPESessionError(
                        "The presentation stream did not close before the shutdown deadline.")
                }
                let (available, drained) = pollAuthoredSessionOutput(
                    hasExited: { state.didExit },
                    poll: { Darwin.poll(&watched, 1, timeout) }
                )
                if drained {
                    liveDebugLog("reader drained after the launcher exited")
                    return (nil, false)
                }
                if available == 0 || (available < 0 && errno == EINTR) { continue }
                guard available > 0 else {
                    throw AuthoredPESessionError("Could not monitor the presentation stream.")
                }
                let count = buffer.withUnsafeMutableBytes { bytes in
                    Darwin.read(descriptor, bytes.baseAddress, bytes.count)
                }
                if count == 0 {
                    liveDebugLog("reader reached EOF")
                    return (nil, false)
                }
                if count < 0 && errno == EINTR { continue }
                guard count > 0 else {
                    throw AuthoredPESessionError("Could not read the presentation stream.")
                }
                for message in try decoder.append(Data(buffer[0..<count])) {
                    emit(.message(message))
                }
            }
            return (nil, false)
        } catch {
            liveDebugLog("reader failed: \(error.localizedDescription)")
            emit(.transportFailure(error.localizedDescription))
            return (error.localizedDescription, true)
        }
    }

    private nonisolated static func awaitExit(
        _ process: Process, semaphore: DispatchSemaphore, deadline: DispatchTime
    ) -> String? {
        if semaphore.wait(timeout: deadline) == .success { return nil }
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

    private nonisolated static func collectDiagnostics(
        _ errors: FileHandle, state: LiveGuestProcessState
    ) -> String {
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
            let count = buffer.withUnsafeMutableBytes { bytes in
                Darwin.read(descriptor, bytes.baseAddress, bytes.count)
            }
            if count < 0 && errno == EINTR { continue }
            guard count > 0 else { break }
            let retained = min(count, limit - diagnostics.count)
            diagnostics.append(contentsOf: buffer.prefix(retained))
            truncated = truncated || retained < count
        }
        let text = String(decoding: diagnostics, as: UTF8.self)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        return truncated ? text + "\nSession diagnostics were truncated." : text
    }
}
