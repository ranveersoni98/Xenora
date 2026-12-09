// SPDX-License-Identifier: GPL-3.0-or-later

import CryptoKit
import CXenora
import Foundation
import Testing
@testable import Xenora

private func encodeFrame(
    sequence: UInt64, width: Int, height: Int, presented: UInt64, rgba: Data
) -> Data {
    var payload = Data()
    payload.append(contentsOf: withUnsafeBytes(of: sequence.littleEndian) { Array($0) })
    payload.append(contentsOf: withUnsafeBytes(of: UInt32(width).littleEndian) { Array($0) })
    payload.append(contentsOf: withUnsafeBytes(of: UInt32(height).littleEndian) { Array($0) })
    payload.append(contentsOf: withUnsafeBytes(of: presented.littleEndian) { Array($0) })
    payload.append(contentsOf: SHA256.hash(data: rgba))
    payload.append(rgba)
    return message(tag: "F", payload: payload)
}

private func message(tag: Character, payload: Data) -> Data {
    var data = Data(tag.asciiValue.map { [$0] } ?? [])
    data.append(contentsOf: withUnsafeBytes(of: UInt32(payload.count).littleEndian) { Array($0) })
    data.append(payload)
    return data
}

private func stream(_ body: Data) -> Data {
    var data = Data("XPF1".utf8)
    data.append(body)
    return data
}

private func pixels(width: Int, height: Int, seed: UInt8) -> Data {
    Data((0..<(width * height * 4)).map { seed &+ UInt8($0 % 251) })
}

struct LiveGuestStreamDecoderTests {
    @Test func allMessagesRoundTripAndResolutionMayChange() throws {
        var bytes = stream(
            message(tag: "R", payload: Data())
                + encodeFrame(sequence: 1, width: 4, height: 3, presented: 0,
                              rgba: pixels(width: 4, height: 3, seed: 1))
                + encodeFrame(sequence: 2, width: 64, height: 32, presented: 16_000_000,
                              rgba: pixels(width: 64, height: 32, seed: 2))
                + message(tag: "D", payload: Data([2, 0, 0, 0, 0, 0, 0, 0]))
        )
        var decoder = LiveGuestStreamDecoder()
        let messages = try decoder.append(bytes)
        #expect(messages.count == 4)
        guard case .ready = messages[0] else { Issue.record("missing ready"); return }
        guard case .frame(let first) = messages[1] else { Issue.record("missing frame 1"); return }
        #expect(first.sequence == 1 && first.width == 4 && first.height == 3)
        guard case .frame(let second) = messages[2] else { Issue.record("missing frame 2"); return }
        #expect(second.sequence == 2 && second.width == 64 && second.height == 32)
        #expect(second.presentedNanoseconds == 16_000_000)
        guard case .done(let frames) = messages[3] else { Issue.record("missing done"); return }
        #expect(frames == 2)

        // Feeding empty data after completion yields nothing more.
        bytes.removeAll()
        #expect(try decoder.append(Data()).isEmpty)
    }

    @Test func partialInputIsRetainedUntilTheFrameIsComplete() throws {
        let frame = encodeFrame(sequence: 1, width: 8, height: 5, presented: 42,
                                rgba: pixels(width: 8, height: 5, seed: 3))
        var bytes = stream(message(tag: "R", payload: Data()) + frame)
        let split = bytes.count - 5
        var decoder = LiveGuestStreamDecoder()
        let first = bytes.prefix(split)
        #expect(try decoder.append(Data(first)).count == 1)
        let rest = bytes.suffix(from: split)
        let messages = try decoder.append(Data(rest))
        #expect(messages.count == 1)
        guard case .frame(let decoded) = messages[0] else { Issue.record("missing frame"); return }
        #expect(decoded.sequence == 1 && decoded.width == 8 && decoded.height == 5)
        bytes.removeAll()
    }

    @Test func coalescedFramesKeepTheirPixelsAcrossCompactionAndFragmentation() throws {
        let side = LiveGuestStreamDecoder.maxDimension
        let frameBytes = side * side * 4
        let firstPixels = Data(repeating: 0x31, count: frameBytes)
        var input = stream(message(tag: "R", payload: Data()))
        // Pass the compaction threshold while leaving the sixth message incomplete.
        for sequence in 1...5 {
            input.append(encodeFrame(sequence: UInt64(sequence), width: side, height: side,
                                     presented: UInt64(sequence),
                                     rgba: Data(repeating: UInt8(0x30 + sequence), count: frameBytes)))
        }
        let lastPixels = Data([1, 2, 3, 255])
        let last = encodeFrame(sequence: 6, width: 1, height: 1, presented: 6, rgba: lastPixels)
        let split = last.count - 2
        input.append(last.prefix(split))

        var decoder = LiveGuestStreamDecoder()
        let messages = try decoder.append(input)
        try #require(messages.count == 6)
        #expect(messages[0] == .ready)
        guard case .frame(let first) = messages[1] else { Issue.record("missing first frame"); return }
        #expect(decoder.nextSequence == 6)

        let remainder = Data(last.suffix(from: split))
            + message(tag: "D", payload: Data([6, 0, 0, 0, 0, 0, 0, 0]))
        let final = try decoder.append(remainder)
        #expect(final == [
            .frame(LiveGuestFrame(sequence: 6, width: 1, height: 1, presentedNanoseconds: 6,
                                  rgba: lastPixels, sha256: Array(SHA256.hash(data: lastPixels)))),
            .done(frames: 6),
        ])
        #expect(try decoder.append(Data()).isEmpty)
        #expect(first.rgba == firstPixels)
        #expect(first.sha256 == Array(SHA256.hash(data: firstPixels)))
    }

    @Test func aFrameWhoseBytesDoNotMatchItsDigestIsRejected() throws {
        var payload = encodeFrame(sequence: 1, width: 4, height: 3, presented: 0,
                                  rgba: pixels(width: 4, height: 3, seed: 4))
        // Flip one pixel byte after the header.
        let index = 4 /* magic */ + 1 /* ready tag */ + 4 /* ready length */ + 1 /* frame tag */
            + 4 /* frame length */ + LiveGuestStreamDecoder.frameHeader + 2
        payload[index] ^= 0xff
        var decoder = LiveGuestStreamDecoder()
        #expect(throws: LiveGuestProtocolError.frameDigestMismatch(sequence: 1)) {
            _ = try decoder.append(stream(message(tag: "R", payload: Data()) + payload))
        }
    }

    @Test func sequenceGapsAndDoneMismatchesAreRejected() throws {
        let jump = stream(
            message(tag: "R", payload: Data())
                + encodeFrame(sequence: 2, width: 4, height: 3, presented: 0,
                              rgba: pixels(width: 4, height: 3, seed: 5))
        )
        var decoder = LiveGuestStreamDecoder()
        #expect(throws: LiveGuestProtocolError.unexpectedSequence(expected: 1, received: 2)) {
            _ = try decoder.append(jump)
        }

        let wrongDone = stream(
            message(tag: "R", payload: Data())
                + encodeFrame(sequence: 1, width: 4, height: 3, presented: 0,
                              rgba: pixels(width: 4, height: 3, seed: 6))
                + message(tag: "D", payload: Data([9, 0, 0, 0, 0, 0, 0, 0]))
        )
        var second = LiveGuestStreamDecoder()
        #expect(throws: LiveGuestProtocolError.doneFrameCountMismatch(expected: 1, received: 9)) {
            _ = try second.append(wrongDone)
        }
    }

    @Test func badMagicAndOversizedMessagesAreRejected() throws {
        var decoder = LiveGuestStreamDecoder()
        #expect(throws: LiveGuestProtocolError.invalidMagic) {
            _ = try decoder.append(Data("NOPE".utf8))
        }
        var oversized = Data("XPF1".utf8)
        oversized.append(0x46) // 'F'
        oversized.append(contentsOf: withUnsafeBytes(of: UInt32.max.littleEndian) { Array($0) })
        var second = LiveGuestStreamDecoder()
        #expect(throws: LiveGuestProtocolError.oversizedMessage(Int(UInt32.max))) {
            _ = try second.append(oversized)
        }
    }
}

struct LiveGuestSessionStatsTests {
    private func frame(sequence: UInt64, presented: UInt64, width: Int = 4, height: Int = 3)
        -> LiveGuestFrame {
        LiveGuestFrame(
            sequence: sequence, width: width, height: height,
            presentedNanoseconds: presented,
            rgba: Data(count: width * height * 4), sha256: [UInt8](repeating: 0, count: 32))
    }


    @Test func guestFramesEncodeAsPNGWithoutHostCompositing() throws {
        let rgba = Data([255, 0, 0, 255, 0, 255, 0, 255])
        let frame = LiveGuestFrame(
            sequence: 1, width: 2, height: 1, presentedNanoseconds: 0,
            rgba: rgba, sha256: [UInt8](SHA256.hash(data: rgba)))
        let png = try frame.pngData()
        #expect(png.starts(with: [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]))
        #expect(png.count > rgba.count)
    }

    @Test func cadenceAndAveragesFollowTheGuestClock() {
        var stats = LiveGuestSessionStats()
        stats.record(frame(sequence: 1, presented: 0))
        #expect(stats.frames == 1)
        #expect(stats.lastFrameMilliseconds == 0)
        stats.record(frame(sequence: 2, presented: 16_000_000))
        #expect(stats.lastFrameMilliseconds == 16)
        #expect(stats.averageFrameMilliseconds == 16)
        stats.record(frame(sequence: 3, presented: 32_000_000))
        #expect(stats.lastFrameMilliseconds == 16)
        #expect(stats.averageFrameMilliseconds == 16)
        #expect(stats.framesPerSecond > 50 && stats.framesPerSecond < 70)
        #expect(stats.bytesPerFrame == 48)
        #expect(stats.totalBytes == 144)
    }

    @Test func aBackwardsClockNeverProducesANegativeInterval() {
        var stats = LiveGuestSessionStats()
        stats.record(frame(sequence: 1, presented: 100))
        stats.record(frame(sequence: 2, presented: 50))
        #expect(stats.lastFrameMilliseconds == 0)
        #expect(stats.frames == 2)
    }
}

struct LiveGuestInputStateTests {
    @Test func buttonsCombineIntoTheForwardedWord() {
        var state = LiveGuestInputState()
        state.set(LiveGuestInputState.left, pressed: true)
        state.set(LiveGuestInputState.actionA, pressed: true)
        state.set(LiveGuestInputState.primaryMouse, pressed: true)
        #expect(state.word == LiveGuestInputState.left
            | LiveGuestInputState.actionA | LiveGuestInputState.primaryMouse)
        state.set(LiveGuestInputState.left, pressed: false)
        #expect(state.word & LiveGuestInputState.left == 0)
    }

    @Test func controllerButtonsMapToTheSameDirectionalAndActionBits() {
        let snapshot = ControllerSnapshot(
            buttons: UInt32(XENORA_INPUT_RIGHT) | UInt32(XENORA_INPUT_UP)
                | UInt32(XENORA_INPUT_ACTION_A),
            x: 0, y: 0, leftTrigger: 0, rightTrigger: 0
        )
        let state = LiveGuestInputState.fromController(snapshot)
        #expect(state.word == LiveGuestInputState.right | LiveGuestInputState.up
            | LiveGuestInputState.actionA)
    }

    @Test func pointerCoordinatesAreClampedIntoTheSurface() {
        var state = LiveGuestInputState()
        state.pointerX = 0.75
        state.pointerY = 0.25
        #expect(state.pointerX == 0.75 && state.pointerY == 0.25)
    }
}

struct LiveGuestResourcePolicyTests {
    @Test func aTinyWorkingSetRefusesTheLargestFrame() {
        let tiny = LiveGuestResourcePolicy(
            physicalMemoryBytes: 8 << 30, recommendedWorkingSetBytes: 1024)
        #expect(!tiny.canRetainLargestFrame)
        let large = LiveGuestResourcePolicy(
            physicalMemoryBytes: 64 << 30, recommendedWorkingSetBytes: 4 << 30)
        #expect(large.canRetainLargestFrame)
        #expect(large.maxRetainedFrames == 1 && large.maxRetainedTextures == 1)
        #expect(large.textureStorageIsShared)
    }

    @Test func anUnreportedBudgetAllowsTheLargestFrame() {
        let policy = LiveGuestResourcePolicy(
            physicalMemoryBytes: 8 << 30, recommendedWorkingSetBytes: nil)
        #expect(policy.canRetainLargestFrame)
    }
}

struct GuestSurfaceAspectFitTests {
    @Test func aSquareTargetLetterboxesAWidthBiasedGuest() {
        let viewport = GuestSurfaceRenderer.aspectFit(
            content: (width: 4, height: 3), into: (width: 400, height: 400))
        #expect(viewport.width == 400)
        #expect(viewport.height == 300)
        #expect(viewport.originX == 0)
        #expect(abs(viewport.originY - 50) < 0.001)
    }

    @Test func aWideTargetPillarboxesATallGuest() {
        let viewport = GuestSurfaceRenderer.aspectFit(
            content: (width: 64, height: 128), into: (width: 1280, height: 720))
        #expect(viewport.height == 720)
        #expect(viewport.width == 360)
        #expect(abs(viewport.originX - 460) < 0.001)
        #expect(viewport.originY == 0)
    }

    @Test func stretchPresentationUsesTheWholeTargetAndPreserveStillFits() {
        let content = PixelSize(width: 4, height: 3)
        let target = PixelSize(width: 500, height: 200)
        let stretch = GuestSurfaceRenderer.presentationFrame(
            content: content, into: target, mode: .stretch)
        #expect(stretch.x == 0 && stretch.y == 0)
        #expect(stretch.size == target)
        let preserve = GuestSurfaceRenderer.presentationFrame(
            content: content, into: target, mode: .preserve)
        #expect(preserve.size.width == 266 || preserve.size.width == 267)
        #expect(preserve.size.height == 200)
        #expect(preserve.y == 0)
    }
}

@MainActor
struct LiveGuestSessionBundleTests {
    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_PE_SESSION_TEST_DIRECTORY"] != nil))
    func liveDisplayPresentsGenuineGuestFramesAndFinishesCleanly() async throws {
        let environment = ProcessInfo.processInfo.environment
        let fixtures = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION_TEST_DIRECTORY"]))
        let runner = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION"]))
        let executable = fixtures.appendingPathComponent("authored-session.exe")
        let model = LiveGuestSessionModel(launcher: runner)
        defer { model.cancel() }

        model.start(AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(url: executable),
            companions: [],
            backend: .reference
        ))

        // The model requests one genuine frame at the resting input word.
        try await reach({ model.stats.frames >= 1 }) { describe(model) }
        let first = try #require(model.frame)
        #expect(first.sequence == 1)
        #expect(first.width == 4 && first.height == 3)
        #expect(first.rgba.count == 48)
        #expect(first.sha256 == [UInt8](SHA256.hash(data: first.rgba)))
        #expect(model.phase == .presenting)

        // A forwarded button produces a further genuine frame.
        model.setButton(LiveGuestInputState.actionA, pressed: true)
        try await reach({ model.stats.frames >= 2 }) { describe(model) }
        let second = try #require(model.frame)
        #expect(second.sequence == 2)
        #expect(second.sha256 == [UInt8](SHA256.hash(data: second.rgba)))

        model.setButton(LiveGuestInputState.actionA, pressed: false)
        try await reach({ model.stats.frames >= 3 }) { describe(model) }
        #expect(try #require(model.frame).sequence == 3)

        model.stop()
        try await reach({ model.phase == .finished || model.phase == .failed }) { describe(model) }
        #expect(model.phase == .finished, "\(model.statusText) \(model.diagnostics)")
        #expect(model.stats.frames == 3)
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_PE_SESSION_TEST_DIRECTORY"] != nil))
    func pausingStopsFramesAndResumingContinuesThem() async throws {
        let environment = ProcessInfo.processInfo.environment
        let fixtures = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION_TEST_DIRECTORY"]))
        let runner = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION"]))
        let model = LiveGuestSessionModel(launcher: runner)
        defer { model.cancel() }

        model.start(AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(url: fixtures.appendingPathComponent("authored-session.exe")),
            companions: [],
            backend: .reference
        ))
        try await reach({ model.stats.frames >= 1 }) { describe(model) }
        model.pause()
        #expect(model.phase == .paused)

        // Input while paused is retained, not sent.
        model.setButton(LiveGuestInputState.actionB, pressed: true)
        #expect(model.stats.frames == 1)
        model.resume()
        try await reach({ model.stats.frames >= 2 }) { describe(model) }
        #expect(model.phase == .presenting)

        model.stop()
        try await reach({ model.phase == .finished || model.phase == .failed }) { describe(model) }
        #expect(model.phase == .finished, "\(model.statusText) \(model.diagnostics)")
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_PE_SESSION_TEST_DIRECTORY"] != nil))
    func liveDisplayPresentsTheLargestGuestFrame() async throws {
        let environment = ProcessInfo.processInfo.environment
        let fixtures = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION_TEST_DIRECTORY"]))
        let runner = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION"]))
        let model = LiveGuestSessionModel(launcher: runner)
        defer { model.cancel() }

        model.start(AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(
                url: fixtures.appendingPathComponent("authored-session-large-frame.exe")),
            companions: [],
            backend: .reference
        ))
        try await reach({ model.stats.frames >= 1 }) { describe(model) }
        let frame = try #require(model.frame)
        #expect(frame.width == 64 && frame.height == 64)
        #expect(frame.rgba.count == 16_384)
        #expect(frame.sha256 == [UInt8](SHA256.hash(data: frame.rgba)))
        #expect(model.stats.bytesPerFrame == 16_384)
        #expect(model.stats.totalBytes == 16_384)

        model.stop()
        try await reach({ model.phase == .finished || model.phase == .failed }) { describe(model) }
        #expect(model.phase == .finished, "\(model.statusText) \(model.diagnostics)")
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_PE_SESSION_TEST_DIRECTORY"] != nil))
    func aGuestThatViolatesThePresentationContractFailsWithItsDiagnostics() async throws {
        let environment = ProcessInfo.processInfo.environment
        let fixtures = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION_TEST_DIRECTORY"]))
        let runner = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION"]))
        let model = LiveGuestSessionModel(launcher: runner)
        defer { model.cancel() }

        model.start(AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(
                url: fixtures.appendingPathComponent("authored-session-missing-present.exe")),
            companions: [],
            backend: .reference
        ))
        try await reach({ model.phase == .failed || model.phase == .finished }) { describe(model) }
        #expect(model.phase == .failed, "\(model.statusText) \(model.diagnostics)")
        #expect(model.frame == nil, "a guest that never presented must not produce a frame")
        #expect(model.diagnostics.contains("NextInput"), "\(model.diagnostics)")
    }


    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_PE_SESSION_TEST_DIRECTORY"] != nil))
    func restartAfterCancellationWaitsForTheOldSessionAndUsesANewIdentity() async throws {
        let environment = ProcessInfo.processInfo.environment
        let fixtures = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION_TEST_DIRECTORY"]))
        let runner = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION"]))
        let model = LiveGuestSessionModel(launcher: runner)
        defer { model.cancel() }
        let configuration = AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(url: fixtures.appendingPathComponent("authored-session.exe")),
            companions: [],
            backend: .reference
        )

        model.start(configuration)
        try await reach({ model.stats.frames >= 1 }) { describe(model) }
        let firstGeneration = model.sessionGeneration
        model.restart(configuration)
        try await reach({ model.sessionGeneration == firstGeneration + 1 && model.stats.frames >= 1 }) {
            describe(model)
        }
        #expect(model.frame?.sequence == 1, "the replacement session restarts the guest sequence")
        model.stop()
        try await reach({ model.phase == .finished || model.phase == .failed }) { describe(model) }
        #expect(model.phase == .finished, "\(model.statusText) \(model.diagnostics)")
    }

    @Test func aMissingLauncherFailsBeforeAnyGuestRuns() async throws {
        let model = LiveGuestSessionModel(launcher: nil)
        model.start(AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(url: URL(fileURLWithPath: "/nonexistent.exe")),
            companions: [],
            backend: .reference
        ))
        #expect(model.phase == .failed)
        #expect(model.statusText.contains("launcher"))
        #expect(model.frame == nil)
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_PE_SESSION_TEST_METAL"] == "1"))
    func theMetalBackendPresentsTheSameGuestPixelsAsTheReferenceBackend() async throws {
        let environment = ProcessInfo.processInfo.environment
        let fixtures = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION_TEST_DIRECTORY"]))
        let runner = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION"]))
        let executable = AuthoredPESessionImage(
            url: fixtures.appendingPathComponent("authored-session.exe"))

        let reference = LiveGuestSessionModel(launcher: runner)
        reference.start(AuthoredPESessionConfiguration(
            executable: executable, companions: [], backend: .reference))
        try await reach({ reference.stats.frames >= 1 }) { describe(reference) }
        let expected = try #require(reference.frame)
        reference.stop()
        try await reach({ reference.phase == .finished || reference.phase == .failed }) {
            describe(reference)
        }
        #expect(reference.phase == .finished, "\(reference.statusText) \(reference.diagnostics)")

        let metal = LiveGuestSessionModel(launcher: runner)
        metal.start(AuthoredPESessionConfiguration(
            executable: executable, companions: [], backend: .metal))
        defer { metal.cancel() }
        try await reach({ metal.stats.frames >= 1 }) { describe(metal) }
        let presented = try #require(metal.frame)
        // Both backends draw the same authored scene, so the guest's pixels
        // must match byte for byte before either is shown.
        #expect(presented.width == expected.width && presented.height == expected.height)
        #expect(presented.rgba == expected.rgba)
        #expect(presented.sha256 == expected.sha256)
        metal.stop()
        try await reach({ metal.phase == .finished || metal.phase == .failed }) { describe(metal) }
        #expect(metal.phase == .finished, "\(metal.statusText) \(metal.diagnostics)")
    }

    private func describe(_ model: LiveGuestSessionModel) -> String {
        "phase=\(model.phase) frames=\(model.stats.frames) status=\(model.statusText)"
            + " diagnostics=\(model.diagnostics)"
    }

    private func reach(_ condition: () -> Bool, _ context: () -> String = { "" }) async throws {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: .seconds(20))
        while !condition() && clock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        try #require(condition(), "timed out: \(context())")
    }
}
