// SPDX-License-Identifier: GPL-3.0-or-later

import Foundation
import os.log

/// Drives one live authored-PE session for the display window.
///
/// The model owns the process handle, the input word, and the presentation
/// statistics. It keeps exactly one decoded frame. Because the guest asks for
/// one input and renders one frame per request, the model sends input only when
/// the guest is waiting at that boundary: in-flight frames are therefore bounded
/// to one by construction, not by dropping pixels.
@MainActor
@Observable
final class LiveGuestSessionModel {
    enum Phase: Equatable {
        case idle
        case starting
        case ready
        case presenting
        case paused
        case stopping
        case finished
        case failed
    }

    /// The authored-session contract allows this many inputs per session.
    static let maxFrames = 64

    private(set) var phase = Phase.idle
    /// Monotonic identity of the latest start attempt. A restart receives a
    /// new identity even when it runs the same executable.
    private(set) var sessionGeneration = 0
    private(set) var frame: LiveGuestFrame?
    private(set) var stats = LiveGuestSessionStats()
    private(set) var statusText = ""
    private(set) var diagnostics = ""
    private(set) var input = LiveGuestInputState()
    private(set) var controller: DetectedController?
    private(set) var resourcePolicy = LiveGuestResourcePolicy.current()

    private let launcher: URL?
    private let shutdownGrace: TimeInterval
    @ObservationIgnored private var process: LiveGuestProcess?
    @ObservationIgnored private var controllerWord: UInt32 = 0
    private(set) var inputsSent: UInt64 = 0
    @ObservationIgnored private var awaitingFrame = false
    @ObservationIgnored private var inputDirty = false
    @ObservationIgnored private var receivedFirstFrame = false
    @ObservationIgnored private var receivedDone = false
    @ObservationIgnored private var failure: String?
    @ObservationIgnored private var pendingRestart: AuthoredPESessionConfiguration?
    @ObservationIgnored private var startupSignpost: OSSignpostID?
    @ObservationIgnored private var controllerTask: Task<Void, Never>?
    @ObservationIgnored private var cancelled = false
    /// Distinguishes this launch's events from a finished launch's late events.
    @ObservationIgnored private var generation: UInt64 = 0

    init(launcher: URL? = LiveGuestSessionModel.launcherURL(), shutdownGrace: TimeInterval = 17) {
        self.launcher = launcher
        self.shutdownGrace = shutdownGrace
    }

    nonisolated static func launcherURL() -> URL? {
        if let override = ProcessInfo.processInfo.environment["XENORA_PE_SESSION"],
           !override.isEmpty {
            return URL(fileURLWithPath: override)
        }
        let bundled = Bundle.main.executableURL?.deletingLastPathComponent()
            .appendingPathComponent("xenora-pe-session")
        guard let bundled, FileManager.default.isExecutableFile(atPath: bundled.path) else {
            return nil
        }
        return bundled
    }

    var isActive: Bool {
        phase == .starting || phase == .ready || phase == .presenting || phase == .paused
    }

    var canPause: Bool { phase == .ready || phase == .presenting }
    var canResume: Bool { phase == .paused }
    var canStop: Bool { isActive }
    var isWaitingForFirstFrame: Bool { phase == .ready && !receivedFirstFrame }

    /// The word the guest would receive right now: keyboard and mouse bits
    /// combined with the connected controller's report.
    var forwardedWord: UInt32 { input.buttons | controllerWord }

    // MARK: Lifecycle

    func start(_ configuration: AuthoredPESessionConfiguration) {
        guard process == nil else { return }
        reset()
        sessionGeneration += 1
        resourcePolicy = .current()
        guard resourcePolicy.canRetainLargestFrame else {
            PerformanceSignposts.event("Session startup failed")
            setPhase(.failed, "The Metal working-set budget cannot hold a 256 by 256 frame.")
            return
        }
        guard let launcher else {
            PerformanceSignposts.event("Session startup failed")
            setPhase(.failed, "The bundled PE session launcher was not found.")
            return
        }

        let generation = self.generation
        let emit: @Sendable (LiveGuestEvent) -> Void = { [weak self] event in
            Task { @MainActor in
                guard let self, self.generation == generation else { return }
                self.receive(event)
            }
        }
        do {
            let process = try LiveGuestProcess(
                executable: launcher,
                configuration: configuration,
                shutdownGrace: shutdownGrace,
                emit: emit
            )
            self.process = process
            let signpost = PerformanceSignposts.identifier()
            startupSignpost = signpost
            PerformanceSignposts.begin("Session startup", id: signpost)
            setPhase(.starting, "Starting the guest session…")
        } catch {
            PerformanceSignposts.event("Session startup failed")
            setPhase(.failed, error.localizedDescription)
        }
    }

    /// Presses or releases one keyboard or mouse button bit.
    func setButton(_ bit: UInt32, pressed: Bool) {
        guard isActive else { return }
        var next = input
        next.set(bit, pressed: pressed)
        guard next.buttons != input.buttons else { return }
        input = next
        inputDidChange()
    }

    /// Tracks the pointer for the host HUD. The session ABI has no field for
    /// pointer motion, so this is never forwarded to the guest.
    func movePointer(toX x: Double, y: Double) {
        guard isActive else { return }
        input.pointerX = min(1, max(0, x))
        input.pointerY = min(1, max(0, y))
    }

    func pause() {
        guard canPause else { return }
        setPhase(.paused, "Paused — the guest is waiting at its input boundary.")
    }

    func resume() {
        guard canResume else { return }
        setPhase(receivedFirstFrame ? .presenting : .ready, "Resumed.")
        flushInput()
    }

    /// Requests cooperative guest cleanup. The guest closes its resources and
    /// finishes; the launcher then exits.
    func stop() {
        guard canStop, let process else { return }
        setPhase(.stopping, "Requesting guest shutdown…")
        do {
            try process.finish()
        } catch {
            abort("Could not close the session input.")
        }
    }

    /// Starts the same configuration again. An active session is cancelled
    /// first; the replacement starts only after that process has been reaped,
    /// so two guests can never share this window or run at once.
    func restart(_ configuration: AuthoredPESessionConfiguration) {
        pendingRestart = configuration
        guard process != nil else {
            pendingRestart = nil
            start(configuration)
            return
        }
        cancelProcess()
    }

    /// Abandons the session without waiting for guest cleanup.
    func cancel() {
        pendingRestart = nil
        cancelProcess()
    }

    private func cancelProcess() {
        guard process != nil else { return }
        PerformanceSignposts.event("Session cancellation requested")
        cancelled = true
        setPhase(.stopping, "Cancelling the session…")
        process?.cancel()
    }

    // MARK: Process events

    private func receive(_ event: LiveGuestEvent) {
        liveDebugLog("model event \(event)")
        switch event {
        case .message(let message):
            receive(message)
        case .transportFailure(let message):
            fail("The presentation stream stopped: \(message)")
        case .exit(let exit):
            receive(exit)
        }
    }

    private func receive(_ message: LiveGuestMessage) {
        guard failure == nil, !cancelled else { return }
        switch message {
        case .ready:
            guard phase == .starting else {
                fail("The guest reported ready outside its startup phase.")
                return
            }
            if let signpost = startupSignpost {
                PerformanceSignposts.end("Session startup", id: signpost)
                startupSignpost = nil
            }
            setPhase(.ready, "Waiting for the first guest frame…")
            startControllerPolling()
            // Ask for one genuine frame with the resting input word. The guest
            // renders it; the host never substitutes a frame of its own.
            inputDirty = true
            flushInput()
        case .frame(let presented):
            PerformanceSignposts.event("Frame receipt")
            awaitingFrame = false
            receivedFirstFrame = true
            stats.record(presented)
            frame = presented
            if phase != .paused {
                setPhase(.presenting,
                         "Frame \(presented.sequence) · \(presented.width)×\(presented.height)")
            }
            flushInput()
        case .done:
            receivedDone = true
            stopControllerPolling()
            setPhase(.stopping, "Guest finished; waiting for the launcher to exit…")
        }
    }

    private func receive(_ exit: LiveGuestExit) {
        if let signpost = startupSignpost {
            PerformanceSignposts.end("Session startup", id: signpost)
            startupSignpost = nil
        }
        process = nil
        stopControllerPolling()
        diagnostics = exit.diagnostics
        if let restart = pendingRestart {
            pendingRestart = nil
            start(restart)
            return
        }
        if let failure {
            setPhase(.failed, failure)
            return
        }
        if cancelled {
            setPhase(.finished, "Session cancelled.")
            return
        }
        if let problem = exit.problem {
            setPhase(.failed, problem)
            return
        }
        if exit.status == 0, receivedDone {
            if receivedFirstFrame {
                setPhase(.finished, "Session finished with \(stats.frames) genuine guest frames.")
            } else {
                setPhase(.finished, "The guest finished without producing a frame.")
            }
        } else if let status = exit.status, status != 0 {
            setPhase(.failed, exit.diagnostics.isEmpty
                ? "The session launcher exited with status \(status)."
                : exit.diagnostics)
        } else {
            setPhase(.failed, exit.reaped
                ? "The session ended without a clean completion."
                : "The session launcher did not exit.")
        }
    }

    // MARK: Input pacing

    private func inputDidChange() {
        inputDirty = true
        flushInput()
    }

    /// Sends the current input word if the guest is at its input boundary.
    private func flushInput() {
        guard process != nil, !awaitingFrame, inputDirty else { return }
        guard phase == .ready || phase == .presenting else { return }
        guard inputsSent < UInt64(Self.maxFrames) else {
            inputDirty = false
            setPhase(.presenting,
                     "Frame limit reached (\(Self.maxFrames) inputs). Stop to finish the session.")
            return
        }
        request(frame: forwardedWord)
    }

    private func request(frame word: UInt32) {
        guard let process else { return }
        do {
            guard try process.send(word) else { return }
            awaitingFrame = true
            inputDirty = false
            inputsSent += 1
            if phase == .ready {
                setPhase(.presenting, "Rendering the first guest frame…")
            }
        } catch {
            abort("Could not write the session input.")
        }
    }

    private func fail(_ message: String) {
        failure = message
        setPhase(.failed, message)
        process?.cancel()
    }

    private func abort(_ message: String) {
        failure = message
        setPhase(.stopping, message)
        process?.cancel()
    }

    private func reset() {
        stopControllerPolling()
        generation &+= 1
        process = nil
        controllerWord = 0
        awaitingFrame = false
        inputDirty = false
        receivedFirstFrame = false
        receivedDone = false
        failure = nil
        cancelled = false
        pendingRestart = nil
        frame = nil
        stats.reset()
        diagnostics = ""
        controller = nil
        inputsSent = 0
        input = LiveGuestInputState()
        setPhase(.idle, "")
    }

    private func setPhase(_ value: Phase, _ message: String) {
        if !message.isEmpty { statusText = message }
        phase = value
    }

    // MARK: Controller

    private func startControllerPolling() {
        guard controllerTask == nil else { return }
        controllerTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(50))
                guard let self, !Task.isCancelled, self.isActive else { return }
                self.pollController()
            }
        }
    }

    private func stopControllerPolling() {
        controllerTask?.cancel()
        controllerTask = nil
        controller = nil
        controllerWord = 0
    }

    private func pollController() {
        let detected = pollGameControllers()
        let primary = detected.first
        if primary != controller { controller = primary }
        let word = primary.map { LiveGuestInputState.fromController($0.snapshot).word } ?? 0
        guard word != controllerWord else { return }
        controllerWord = word
        inputDidChange()
    }
}
