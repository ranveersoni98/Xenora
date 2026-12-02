// SPDX-License-Identifier: GPL-3.0-or-later

import Darwin
import Foundation
import Testing
@testable import Xenora

@MainActor
struct AuthoredPESessionTests {
    // SHA-256 of ff 00 00 ff, computed independently of the transcript parser.
    private let redDigest = "34aaa746c25a0f105c4316bbb1f009aa359f49582656ee97d73c58132d563423"
    private var redFrame: String { "frame 1 width=1 height=1 sha256=\(redDigest) rgba=ff0000ff" }

    @Test func packageArgumentsPreservePathsWithoutExecutablePins() throws {
        let executable = AuthoredPESessionImage(url: URL(fileURLWithPath: "/tmp/root image.exe"))
        let companion = AuthoredPESessionImage(url: URL(fileURLWithPath: "/tmp/extra module.dll"))
        var config = AuthoredPESessionConfiguration(executable: executable, companions: [companion], backend: .metal)
        #expect(try config.arguments() == [
            "--experimental", "--pe", "/tmp/root image.exe",
            "--graphics-backend", "metal", "--pixels", "--package", "/tmp/extra module.dll",
            "--deterministic-clock",
        ])
        config.deterministicClock = false
        #expect(try !config.arguments().contains("--deterministic-clock"))

        let remote = AuthoredPESessionImage(url: URL(string: "https://example.invalid/root.exe")!)
        let malformed = AuthoredPESessionConfiguration(executable: remote, companions: [], backend: .reference)
        #expect(throws: AuthoredPESessionError.self) { try malformed.arguments() }
        let oversized = AuthoredPESessionConfiguration(
            executable: executable, companions: Array(repeating: companion, count: 256), backend: .reference
        )
        #expect(throws: AuthoredPESessionError.self) { try oversized.arguments() }
    }

    @Test func startupInputOptionsPreserveFilesAndLiteralArgumentBoundaries() throws {
        var config = configuration()
        let defaults = try config.arguments()
        config.standardInputFile = URL(fileURLWithPath: "/tmp/guest input.bin")
        config.programArguments = ["two words", "", "say\"hello", "Δ🚀", "--stdin-file", "--"]
        #expect(try config.arguments() == Array(defaults.dropLast()) + [
            "--stdin-file", "/tmp/guest input.bin", "--deterministic-clock",
            "--", "two words", "", "say\"hello", "Δ🚀", "--stdin-file", "--",
        ])

        config.standardInputFile = URL(string: "https://example.invalid/guest.bin")
        #expect(throws: AuthoredPESessionError.self) { try config.arguments() }
        config.standardInputFile = nil
        config.programArguments = ["invalid\0argument"]
        #expect(throws: AuthoredPESessionError.self) { try config.arguments() }
    }

    @Test func environmentArgumentsPreserveExactValues() throws {
        var config = configuration()
        config.environment = [
            GuestEnvironmentEntry(name: "GuestUnicode", value: "Δ🚀 = true"),
            GuestEnvironmentEntry(name: "GUEST_EMPTY", value: ""),
        ]
        let arguments = try config.arguments()
        #expect(Array(arguments.suffix(5)) == [
            "--env", "GuestUnicode=Δ🚀 = true", "--env", "GUEST_EMPTY=", "--deterministic-clock",
        ])

        config.environment.append(GuestEnvironmentEntry(name: "INVALID=NAME", value: "rejected"))
        #expect(throws: (any Error).self) { try config.arguments() }
    }

    @Test func exportArgumentsKeepGuestAndHostPathsAsSeparateTokens() throws {
        let root = AuthoredPESessionImage(url: URL(fileURLWithPath: "/tmp/root image.exe"))
        let companion = AuthoredPESessionImage(url: URL(fileURLWithPath: "/tmp/extra module.dll"))
        let destination = URL(fileURLWithPath: "/tmp/host output with spaces.bin")
        let guestPath = #"c:/Guest Folder/session journal.bin"#
        var config = AuthoredPESessionConfiguration(
            executable: root, companions: [companion], backend: .reference,
            environment: [GuestEnvironmentEntry(name: "MODE", value: "one=two")],
            guestFileExport: ProgramGuestFileExport(guestPath: guestPath, destination: destination)
        )
        #expect(try config.arguments() == [
            "--experimental", "--pe", root.url.path, "--graphics-backend", "reference", "--pixels",
            "--package", companion.url.path, "--env", "MODE=one=two",
            "--export-guest-file", guestPath, destination.path, "--deterministic-clock",
        ])

        for invalid in [
            ProgramGuestFileExport(guestPath: "relative.bin", destination: destination),
            ProgramGuestFileExport(guestPath: #"D:\journal.bin"#, destination: destination),
            ProgramGuestFileExport(guestPath: #"C:\folder\"#, destination: destination),
            ProgramGuestFileExport(
                guestPath: guestPath, destination: URL(string: "https://example.invalid/export.bin")!
            ),
        ] {
            config.guestFileExport = invalid
            #expect(throws: AuthoredPESessionError.self) { try config.arguments() }
        }
    }

    @Test func replayKeepsLiteralPathAndRejectsInteractiveRequests() async throws {
        let worker = try sample("""
            replay=
            while [ "$#" -gt 0 ]; do
                if [ "$1" = --replay ]; then replay="$2"; shift; fi
                shift
            done
            [ "$replay" = "$0.plan with spaces.txt" ] || exit 3
            [ ! -p /dev/fd/0 ] || exit 4
            printf 'ready\\n'
            exec /bin/sleep 8
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let replay = worker.appendingPathExtension("plan with spaces.txt")
        try Data("10\n".utf8).write(to: replay)
        var config = configuration()
        config.replayInputFile = replay
        let arguments = try config.arguments()
        let option = try #require(arguments.firstIndex(of: "--replay"))
        #expect(Array(arguments.dropFirst(option + 1).prefix(1)) == [replay.path])

        let model = AuthoredPESessionModel(executable: worker, shutdownGrace: 0.1)
        defer { model.cancel() }
        let snapshot = config
        model.start(config)
        try await wait(for: .replaying, in: model)
        config.replayInputFile = nil
        model.start(config)
        #expect(model.launchConfiguration == snapshot)
        #expect(model.canCancel)

        model.send(7)
        model.finish()
        #expect(model.phase == .replaying)
        #expect(model.frames == 0)
        model.cancel()
        try await wait(for: .cancelled, in: model)
    }

    @Test func replayDoneDisablesCancellationWhileWaitingForOutputToClose() async throws {
        let worker = try sample("""
            trap 'exit 0' TERM
            printf 'ready\\ndone frames=0\\n'
            while :; do :; done
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let replay = worker.appendingPathExtension("txt")
        try Data().write(to: replay)
        var config = configuration()
        config.replayInputFile = replay
        let model = AuthoredPESessionModel(executable: worker, shutdownGrace: 1)
        defer { model.cancel() }
        model.start(config)
        #expect(model.canCancel)
        try await wait(for: .stopping, in: model)
        #expect(!model.canCancel)
        model.cancel()
        try await wait(for: .failed, in: model)
        #expect(model.statusText == "The session output did not close before the shutdown deadline.")
    }

    @Test func replayShutdownDeadlineStartsWhileCompletionDeliveryIsBlocked() async throws {
        let worker = try sample("""
            trap 'printf timeout > "$0.timeout"; exit 0' TERM
            printf 'ready\\n'
            while [ ! -f "$0.start" ]; do /bin/sleep 0.01; done
            printf 'done frames=0\\n'
            while [ ! -f "$0.release" ]; do /bin/sleep 0.01; done
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let replay = worker.appendingPathExtension("txt")
        try Data().write(to: replay)
        var config = configuration()
        config.replayInputFile = replay
        let model = AuthoredPESessionModel(executable: worker, shutdownGrace: 0.25)
        defer { model.cancel() }
        model.start(config)
        try await wait(for: .replaying, in: model)

        func observeTimeoutBeforeDeliveringCompletion() throws -> Bool {
            try Data().write(to: worker.appendingPathExtension("start"))
            let timeoutMarker = worker.appendingPathExtension("timeout")
            let deadline = ContinuousClock.now + .seconds(2)
            // Delay delivery to the main actor while the reader and launcher keep running.
            while !FileManager.default.fileExists(atPath: timeoutMarker.path), ContinuousClock.now < deadline {
                Thread.sleep(forTimeInterval: 0.01)
            }
            let timedOut = FileManager.default.fileExists(atPath: timeoutMarker.path)
            try Data().write(to: worker.appendingPathExtension("release"))
            return timedOut
        }

        #expect(try observeTimeoutBeforeDeliveringCompletion())
        try await wait(for: .failed, in: model)
        #expect(model.statusText == "The session output did not close before the shutdown deadline.")
    }

    @Test func anEmptyPollBeforeExitDoesNotDiscardBufferedDone() throws {
        let pipe = Pipe()
        let reader = pipe.fileHandleForReading
        let writer = pipe.fileHandleForWriting
        defer {
            try? reader.close()
            try? writer.close()
        }
        func pollReader() -> Int32 {
            var watched = pollfd(fd: reader.fileDescriptor, events: Int16(POLLIN), revents: 0)
            return Darwin.poll(&watched, 1, 0)
        }

        var exited = false
        var written = 0
        let done = Array("done frames=0\n".utf8)
        let stale = pollAuthoredSessionOutput(hasExited: { exited }) {
            let available = pollReader()
            written = done.withUnsafeBytes { buffer in
                Darwin.write(writer.fileDescriptor, buffer.baseAddress, buffer.count)
            }
            exited = true
            return available
        }
        try #require(written == done.count)
        try #require(stale.available == 0)
        #expect(!stale.drained)

        let ready = pollAuthoredSessionOutput(hasExited: { exited }, poll: pollReader)
        try #require(ready.available == 1 && !ready.drained)
        var received = [UInt8](repeating: 0, count: done.count)
        let count = received.withUnsafeMutableBytes { buffer in
            Darwin.read(reader.fileDescriptor, buffer.baseAddress, buffer.count)
        }
        try #require(count == done.count)
        #expect(received == done)

        // Keep the writer open, as if a descendant inherited it. A fresh
        // post-exit poll with no buffered bytes can still finish the drain.
        let empty = pollAuthoredSessionOutput(hasExited: { exited }, poll: pollReader)
        #expect(empty.available == 0 && empty.drained)
    }

    @Test func anOnTimeExitAllowsBufferedDoneToBeDrainedAfterTheDeadline() throws {
        let deadline = DispatchTime(uptimeNanoseconds: 100_000_000)
        let onTime = DispatchTime(uptimeNanoseconds: 90_000_000)
        let later = DispatchTime(uptimeNanoseconds: 110_000_000)
        #expect(authoredSessionOutputPollTimeout(now: onTime, deadline: deadline, exitObservedAt: nil) == 100)
        #expect(authoredSessionOutputPollTimeout(now: later, deadline: deadline, exitObservedAt: nil) == nil)
        #expect(authoredSessionOutputPollTimeout(now: later, deadline: deadline, exitObservedAt: deadline) == nil)
        #expect(authoredSessionOutputPollTimeout(now: later, deadline: deadline, exitObservedAt: later) == nil)
        let timeout = try #require(
            authoredSessionOutputPollTimeout(now: later, deadline: deadline, exitObservedAt: onTime)
        )
        #expect(timeout == 0)

        let pipe = Pipe()
        let reader = pipe.fileHandleForReading
        let writer = pipe.fileHandleForWriting
        defer {
            try? reader.close()
            try? writer.close()
        }
        let completion = Data("ready\ndone frames=0\n".utf8)
        try writer.write(contentsOf: completion)
        func pollReader() -> Int32 {
            var watched = pollfd(fd: reader.fileDescriptor, events: Int16(POLLIN), revents: 0)
            return Darwin.poll(&watched, 1, timeout)
        }
        let ready = pollAuthoredSessionOutput(hasExited: { true }, poll: pollReader)
        try #require(ready.available == 1 && !ready.drained)
        let bytes = try reader.read(upToCount: completion.count)
        let received = try #require(bytes)
        var transcript = AuthoredPESessionTranscript()
        var records: [AuthoredPESessionRecord] = []
        try Array(received).withUnsafeBufferPointer { bytes in
            try transcript.append(bytes) { records.append($0) }
        }
        try transcript.end()
        #expect(records == [.ready, .done])
        let empty = pollAuthoredSessionOutput(hasExited: { true }, poll: pollReader)
        #expect(empty.available == 0 && empty.drained)
    }

    @Test func aPendingExitSignalDoesNotMakeALateExitSuccessful() throws {
        let deadline = DispatchTime(uptimeNanoseconds: 100_000_000)
        let onTime = DispatchTime(uptimeNanoseconds: 90_000_000)
        let late = DispatchTime(uptimeNanoseconds: 110_000_000)
        let result = DispatchSemaphore(value: 0)
        result.signal()
        try #require(DispatchTime.now() > deadline)
        try #require(result.wait(timeout: deadline) == .success)

        let timeout = "The session launcher did not exit before the shutdown deadline."
        #expect(authoredSessionExitProblem(observedAt: onTime, deadline: deadline) == nil)
        #expect(authoredSessionExitProblem(observedAt: deadline, deadline: deadline) == timeout)
        #expect(authoredSessionExitProblem(observedAt: late, deadline: deadline) == timeout)
        #expect(authoredSessionExitProblem(observedAt: nil, deadline: deadline) != nil)
    }

    @Test func transcriptAcceptsSplitAndCoalescedRecords() throws {
        var transcript = AuthoredPESessionTranscript()
        var records: [AuthoredPESessionRecord] = []
        let chunks = ["rea", "dy\n" + redFrame.prefix(31), redFrame.dropFirst(31) + "\ndone frames=1\n"]
        for chunk in chunks {
            try Array(chunk.utf8).withUnsafeBufferPointer { bytes in
                try transcript.append(bytes) { records.append($0) }
            }
        }
        try transcript.end()
        let frame = AuthoredPESessionFrame(index: 1, width: 1, height: 1, rgba: Data([255, 0, 0, 255]), sha256: redDigest)
        #expect(records == [.ready, .frame(frame), .done])
        #expect(frame.image?.width == 1)
    }

    @Test func transcriptRejectsInvalidOutput() {
        let badRecords = [
            redFrame + "\n",
            "ready\nready\n",
            "ready\n" + redFrame.replacingOccurrences(of: "frame 1", with: "frame 2") + "\n",
            "ready\n" + redFrame.replacingOccurrences(of: "width=1", with: "width=257") + "\n",
            "ready\n" + redFrame.replacingOccurrences(of: "rgba=ff0000ff", with: "rgba=ff00") + "\n",
            "ready\n" + redFrame.replacingOccurrences(of: "rgba=ff0000ff", with: "rgba=ff0000fe") + "\n",
            "ready\n" + redFrame.replacingOccurrences(of: "rgba=ff0000ff", with: "rgba=ff0000fZ") + "\n",
            "ready\ndone frames=1\n",
            "ready\ndone frames=0\nready\n",
            "ready\nunfinished",
            "ready\n" + String(repeating: "x", count: 256 * 256 * 8 + 129),
        ]
        for output in badRecords {
            var transcript = AuthoredPESessionTranscript()
            #expect(throws: AuthoredPESessionError.self) {
                try Array(output.utf8).withUnsafeBufferPointer { bytes in
                    try transcript.append(bytes) { _ in }
                }
                try transcript.end()
            }
        }
    }

    @Test func sessionSendsOneInputThenFinishesOnEOF() async throws {
        let worker = try sample("""
            printf 'ready\\n'
            IFS= read -r value
            [ "$value" = "4294967295" ] || exit 3
            printf '%s\\n' '\(redFrame)'
            if IFS= read -r unexpected; then exit 4; fi
            printf 'done frames=1\\n'
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let model = AuthoredPESessionModel(executable: worker)
        let first = configuration()
        let next = configuration(path: "/tmp/other/original.exe")
        #expect(model.launchConfiguration == nil)
        model.start(first)
        try await wait(for: .ready, in: model)
        model.start(next)
        #expect(model.launchConfiguration == first)
        model.send(UInt32.max)
        model.send(8)
        try await wait(for: .ready, in: model)
        #expect(model.frames == 1)
        #expect(model.frame?.rgba == Data([255, 0, 0, 255]))
        #expect(model.completedReplayPlan == nil)
        model.finish()
        try await wait(for: .finished, in: model)
        #expect(model.launchConfiguration == first)
        #expect(model.frame?.sha256 == redDigest)
        let plan = try #require(model.completedReplayPlan)
        #expect(plan.inputs == [UInt32.max])
        let destination = worker.appendingPathExtension("replay.txt")
        try plan.write(to: destination)
        #expect(try Data(contentsOf: destination) == Data("4294967295\n".utf8))

        model.start(next)
        #expect(model.completedReplayPlan == nil)
        #expect(model.launchConfiguration == next)
        #expect(model.frame == nil && model.frames == 0)
        try await wait(for: .ready, in: model)
        model.cancel()
        try await wait(for: .cancelled, in: model)
        #expect(model.launchConfiguration == next)
    }

    @Test func restartingTheSameExecutableReplacesItsLaunchConfiguration() async throws {
        let worker = try sample("""
            printf 'ready\\n'
            if IFS= read -r _; then
                printf '%s\\n' '\(redFrame)'
                if IFS= read -r _; then exit 4; fi
                printf 'done frames=1\\n'
            else
                printf 'done frames=0\\n'
            fi
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let model = AuthoredPESessionModel(executable: worker)
        let executable = configuration().executable
        let companion = URL(fileURLWithPath: "/tmp/companion.dll")
        let first = AuthoredPESessionConfiguration(
            executable: executable,
            companions: [AuthoredPESessionImage(url: companion)],
            backend: .reference,
            environment: [GuestEnvironmentEntry(name: "MODE", value: "first")]
        )
        let next = AuthoredPESessionConfiguration(
            executable: executable,
            companions: [AuthoredPESessionImage(url: companion)],
            backend: .metal,
            environment: [GuestEnvironmentEntry(name: "MODE", value: "next")]
        )
        model.start(first)
        try await wait(for: .ready, in: model)
        model.send(10)
        try await wait(for: .ready, in: model)
        model.start(next)
        #expect(model.launchConfiguration == first)
        #expect(model.frames == 1 && model.frame?.sha256 == redDigest)
        model.finish()
        try await wait(for: .finished, in: model)
        #expect(model.launchConfiguration == first)
        #expect(model.frame?.sha256 == redDigest)

        model.start(next)
        #expect(model.launchConfiguration == next)
        #expect(model.frame == nil && model.frames == 0)
        try await wait(for: .ready, in: model)
        model.finish()
        try await wait(for: .finished, in: model)
        #expect(model.launchConfiguration == next)
    }

    @Test func processStatusAndCompleteTranscriptBothMatter() async throws {
        for script in [
            "printf 'ready\\n'; read -r _",
            "printf 'ready\\n'; read -r _; printf 'done frames=0\\n'; exit 37",
            "printf 'ready\\n'; read -r _; printf 'done frames=0\\ntrailing\\n'",
        ] {
            let worker = try sample(script)
            defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
            let model = AuthoredPESessionModel(executable: worker)
            model.start(configuration())
            try await wait(for: .ready, in: model)
            model.finish()
            try await wait(for: .failed, in: model)
            #expect(model.completedReplayPlan == nil)
        }
    }

    @Test func onlyDeterministicManualCompletionExposesAnEmptyReplayPlan() async throws {
        let worker = try sample("""
            printf 'ready\\n'
            if IFS= read -r unexpected; then exit 4; fi
            printf 'done frames=0\\n'
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let model = AuthoredPESessionModel(executable: worker)
        defer { model.cancel() }
        var config = configuration()
        model.start(config)
        try await wait(for: .ready, in: model)
        #expect(model.completedReplayPlan == nil)
        model.finish()
        try await wait(for: .finished, in: model)
        let plan = try #require(model.completedReplayPlan)
        #expect(plan.inputs.isEmpty)
        let destination = worker.appendingPathExtension("empty-replay.txt")
        try plan.write(to: destination)
        #expect(try Data(contentsOf: destination).isEmpty)

        config.deterministicClock = false
        model.start(config)
        try await wait(for: .ready, in: model)
        model.finish()
        try await wait(for: .finished, in: model)
        #expect(model.completedReplayPlan == nil)
    }

    @Test func cancellationWaitsForExitAndCanRestart() async throws {
        let worker = try sample("""
            printf 'ready\\n'
            read -r _ || exit 0
            printf '%s\\n' '\(redFrame)'
            read -r _ || exit 0
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let model = AuthoredPESessionModel(executable: worker)
        model.start(configuration())
        try await wait(for: .ready, in: model)
        model.send(10)
        try await wait(for: .ready, in: model)
        #expect(model.frames == 1)
        model.cancel()
        #expect(model.phase == .stopping)
        try await wait(for: .cancelled, in: model)
        #expect(model.completedReplayPlan == nil)

        model.start(configuration())
        try await wait(for: .ready, in: model)
        model.cancel()
        try await wait(for: .cancelled, in: model)
    }

    @Test func cancellationStillDeliversInputEOFAfterTheLauncherClosesOutput() async throws {
        let worker = try sample("""
            printf 'ready\\n'
            exec 1>&-
            printf 'closed' > "$0.stdout-closed"
            if IFS= read -r unexpected; then exit 4; fi
            printf 'graceful EOF' > "$0.received-eof"
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let closed = worker.appendingPathExtension("stdout-closed")
        let received = worker.appendingPathExtension("received-eof")
        let model = AuthoredPESessionModel(executable: worker, shutdownGrace: 8)
        defer { model.cancel() }
        model.start(configuration())
        try await wait(for: .ready, in: model)

        let deadline = ContinuousClock.now + .seconds(2)
        while !FileManager.default.fileExists(atPath: closed.path), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        try #require(FileManager.default.fileExists(atPath: closed.path))
        // Give the background reader time to observe EOF before cancelling.
        try await Task.sleep(for: .seconds(1))
        model.cancel()
        try await wait(for: .cancelled, in: model)
        #expect(try String(contentsOf: received, encoding: .utf8) == "graceful EOF")
    }

    @Test func cancellationAndInvalidOutputReapAStuckLauncher() async throws {
        for (message, cancel) in [("ready", true), ("invalid", false)] {
            let worker = try sample("""
                trap '' TERM
                printf '%s\\n' '\(message)'
                exec /bin/sleep 8
                """)
            defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
            let model = AuthoredPESessionModel(executable: worker, shutdownGrace: 0.1)
            model.start(configuration())
            if cancel {
                try await wait(for: .ready, in: model)
                model.cancel()
                try await wait(for: .cancelled, in: model)
            } else {
                try await wait(for: .failed, in: model)
                #expect(model.statusText == "The session did not start with a ready record.")
            }
        }
    }

    @Test func invalidOutputClosesTheOutputBeforeFinishingInput() async throws {
        let worker = try sample("""
            trap 'printf forced > "$0.outcome"; exit 7' TERM
            trap '' PIPE
            printf 'ready\\ninvalid\\n'
            if IFS= read -r unexpected; then exit 8; fi
            if LC_ALL=C /bin/dd if=/dev/zero bs=1 count=1 2>"$0.probe"; then
                printf input-first > "$0.outcome"
            else
                printf graceful-eof > "$0.outcome"
            fi
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let model = AuthoredPESessionModel(executable: worker, shutdownGrace: 0.5)
        defer { model.cancel() }
        model.start(configuration())
        try await wait(for: .failed, in: model)

        #expect(model.statusText == "The session returned an invalid frame or completion record.")
        #expect(model.completedReplayPlan == nil)
        let outcome = try String(contentsOf: worker.appendingPathExtension("outcome"), encoding: .utf8)
        try #require(outcome == "graceful-eof")
        let probe = try String(contentsOf: worker.appendingPathExtension("probe"), encoding: .utf8)
        #expect(probe.contains("Broken pipe"))
    }

    @Test(arguments: [0, 9])
    func manualDoneDisablesCancellationAndStillRequiresSuccessfulExit(exitStatus: Int) async throws {
        let worker = try sample("""
            printf 'ready\\n'
            IFS= read -r input && [ "$input" = 10 ] || exit 4
            printf '%s\\n' '\(redFrame)'
            if IFS= read -r unexpected; then exit 5; fi
            printf 'done frames=1\\n'
            attempts=0
            until [ -f "$0.release" ]; do
                [ "$attempts" -lt 100 ] || exit 6
                attempts=$((attempts + 1))
                sleep 0.05
            done
            exit \(exitStatus)
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let release = worker.appendingPathExtension("release")
        let model = AuthoredPESessionModel(executable: worker)
        defer { model.cancel() }
        model.start(configuration())
        try await wait(for: .ready, in: model)
        model.send(10)
        try await wait(for: .ready, in: model)
        #expect(model.frames == 1 && model.frame?.sha256 == redDigest)
        model.finish()

        let awaitingExit = "Waiting for the session launcher to exit…"
        let deadline = ContinuousClock.now + .seconds(2)
        while model.statusText != awaitingExit && model.phase == .stopping && ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        try #require(model.statusText == awaitingExit)
        #expect(!model.canCancel)
        #expect(model.completedReplayPlan == nil)
        model.cancel()
        #expect(model.phase == .stopping && model.statusText == awaitingExit)

        try Data().write(to: release)
        if exitStatus == 0 {
            try await wait(for: .finished, in: model)
            #expect(model.completedReplayPlan?.inputs == [10])
        } else {
            try await wait(for: .failed, in: model)
            #expect(model.statusText.contains("status \(exitStatus)"))
            #expect(model.completedReplayPlan == nil)
        }
    }

    @Test func doneAndStdoutEOFStillRequireLauncherExit() async throws {
        let worker = try sample("""
            printf 'ready\\n'
            read -r _
            printf 'done frames=0\\n'
            exec 1>&-
            exec /bin/sleep 8
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let model = AuthoredPESessionModel(executable: worker, shutdownGrace: 0.1)
        model.start(configuration())
        try await wait(for: .ready, in: model)
        model.finish()
        try await wait(for: .failed, in: model)
        #expect(model.statusText == "The session launcher had to be terminated after shutdown.")
    }

    @Test func inheritedStderrDoesNotDelayCompletion() async throws {
        let worker = try sample("""
            printf 'ready\\n'
            read -r _
            /bin/sleep 3 >&2 &
            printf 'done frames=0\\n'
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let model = AuthoredPESessionModel(executable: worker)
        model.start(configuration())
        try await wait(for: .ready, in: model)
        let start = ContinuousClock.now
        model.finish()
        try await wait(for: .finished, in: model)
        #expect(start.duration(to: .now) < .seconds(2))
    }

    @Test func doneWithoutOutputClosureFailsOnShutdownDeadline() async throws {
        let worker = try sample("""
            trap 'exit 0' TERM
            printf 'ready\\n'
            read -r _
            printf 'done frames=0\\n'
            while :; do :; done
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let model = AuthoredPESessionModel(executable: worker, shutdownGrace: 0.25)
        model.start(configuration())
        try await wait(for: .ready, in: model)
        model.finish()
        try await wait(for: .failed, in: model)
        #expect(model.statusText == "The session output did not close before the shutdown deadline.")
    }

    @Test func launchAndDiagnosticFailuresAreReported() async throws {
        let first = configuration()
        let missing = AuthoredPESessionModel(executable: URL(fileURLWithPath: "/nonexistent/xenora-pe-session"))
        missing.start(first)
        #expect(missing.phase == .failed)
        #expect(!missing.statusText.isEmpty)
        #expect(missing.launchConfiguration == first)

        let worker = try sample("""
            printf 'guest rejected\\n' >&2
            printf '%20000s' '' >&2
            exit 125
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let model = AuthoredPESessionModel(executable: worker)
        let rejected = configuration(path: "/tmp/rejected.exe")
        model.start(rejected)
        try await wait(for: .failed, in: model)
        #expect(model.statusText.hasPrefix("guest rejected"))
        #expect(model.statusText.hasSuffix("Session diagnostics were truncated."))
        #expect(model.launchConfiguration == rejected)
        #expect(model.frame == nil)
    }

    @Test func outputClosingBeforeReadyStillReportsTheLauncherDiagnostic() async throws {
        let worker = try sample("""
            trap 'printf forced > "$0.outcome"; exit 7' TERM
            exec 1>&-
            if IFS= read -r unexpected; then exit 8; fi
            printf eof > "$0.outcome"
            printf 'startup rejected the package\\n' >&2
            exit 23
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let model = AuthoredPESessionModel(executable: worker, shutdownGrace: 0.5)
        defer { model.cancel() }
        model.start(configuration())
        try await wait(for: .failed, in: model)

        #expect(model.statusText == "startup rejected the package")
        #expect(model.completedReplayPlan == nil)
        let outcome = try String(contentsOf: worker.appendingPathExtension("outcome"), encoding: .utf8)
        #expect(outcome == "eof")
    }

    @Test func aClosedWorkerInputReportsAWriteFailure() async throws {
        let worker = try sample("""
            exec 0<&-
            printf 'ready\\n'
            while [ ! -f "$0.release" ]; do /bin/sleep 0.01; done
            """)
        defer { try? FileManager.default.removeItem(at: worker.deletingLastPathComponent()) }
        let model = AuthoredPESessionModel(executable: worker)
        defer { model.cancel() }
        model.start(configuration())
        try await wait(for: .ready, in: model)
        model.send(10)
        #expect(model.phase == .stopping)
        #expect(!model.canCancel)
        model.cancel()
        #expect(model.statusText == "Could not write the session input.")
        try Data().write(to: worker.appendingPathExtension("release"))
        try await wait(for: .failed, in: model)
        #expect(model.statusText == "Could not write the session input.")
        #expect(model.completedReplayPlan == nil)
    }

    private func configuration(path: String = "/tmp/original.exe") -> AuthoredPESessionConfiguration {
        AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(url: URL(fileURLWithPath: path)),
            companions: [],
            backend: .reference
        )
    }

    private func sample(_ script: String) throws -> URL {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        let url = directory.appendingPathComponent("worker")
        try ("#!/bin/sh\n" + script + "\n").write(to: url, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: url.path)
        return url
    }

    private func wait(for phase: AuthoredPESessionModel.Phase, in model: AuthoredPESessionModel) async throws {
        let deadline = ContinuousClock.now + .seconds(4)
        while model.phase != phase, ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        try #require(model.phase == phase, "\(model.phase): \(model.statusText)")
    }
}
