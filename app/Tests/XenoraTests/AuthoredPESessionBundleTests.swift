// SPDX-License-Identifier: GPL-3.0-or-later

import CoreGraphics
import CryptoKit
import Foundation
import ImageIO
import Testing
@testable import Xenora

@MainActor
struct AuthoredPESessionBundleTests {
    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_PE_SESSION_TEST_DIRECTORY"] != nil))
    func bundledReferenceRunnerReplaysAnAuthoredPackageThroughTheAppModel() async throws {
        try await replay(backend: .reference)
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_PE_SESSION_TEST_METAL"] == "1"))
    func bundledMetalRunnerReplaysAnAuthoredPackageThroughTheAppModel() async throws {
        try await replay(backend: .metal)
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_PE_SESSION_TEST_DIRECTORY"] != nil))
    func bundledRunnerInstallsExplicitEnvironmentBeforeGuestExecution() async throws {
        let runner = URL(fileURLWithPath: try #require(ProcessInfo.processInfo.environment["XENORA_PE_SESSION"]))
        let executable = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("fixtures/pe/xtre-startup-environment/xtre-startup-environment-persistent.exe")
        let model = AuthoredPESessionModel(executable: runner)
        defer { model.cancel() }

        model.start(AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(url: executable),
            companions: [],
            backend: .reference,
            environment: [
                GuestEnvironmentEntry(name: "XtRe_UnIcOdE", value: "Δ🚀"),
                GuestEnvironmentEntry(name: "XTRE_EMPTY", value: ""),
                GuestEnvironmentEntry(name: "XENORA_STORAGE_SCOPE", value: "env-scope"),
            ]
        ))
        try await reach(.ready, with: model)
        model.finish()
        try await reach(.finished, with: model)
        #expect(model.frames == 0 && model.frame == nil)
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_PE_SESSION_TEST_DIRECTORY"] != nil))
    func bundledReferenceRunnerExportsTheOriginalJournalOnlyAfterFinish() async throws {
        let environment = ProcessInfo.processInfo.environment
        let fixtures = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION_TEST_DIRECTORY"]))
        let runner = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION"]))
        let executable = AuthoredPESessionImage(url: fixtures.appendingPathComponent("authored-session-package.exe"))
        let companion = AuthoredPESessionImage(url: fixtures.appendingPathComponent("xenora-authored-companion.dll"))
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("Xenora session journal \(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }

        let model = AuthoredPESessionModel(executable: runner)
        defer { model.cancel() }
        let destination = directory.appendingPathComponent("finished journal.bin")
        var config = AuthoredPESessionConfiguration(
            executable: executable, companions: [companion], backend: .reference,
            guestFileExport: ProgramGuestFileExport(
                guestPath: #"C:\authored-session.bin"#, destination: destination
            )
        )
        model.start(config)
        try await reach(.ready, with: model)
        #expect(!FileManager.default.fileExists(atPath: destination.path))
        for (index, input) in [UInt32(10), 21, 10].enumerated() {
            model.send(input)
            try await reach(.ready, with: model)
            #expect(model.frame?.index == index + 1)
            #expect(!FileManager.default.fileExists(atPath: destination.path))
        }

        let cancelled = directory.appendingPathComponent("cancelled journal.bin")
        config.guestFileExport = ProgramGuestFileExport(
            guestPath: #"C:\authored-session.bin"#, destination: cancelled
        )
        #expect(model.launchConfiguration?.guestFileExport?.destination == destination)
        model.finish()
        try await reach(.finished, with: model)
        #expect(model.frames == 3)
        #expect(try Data(contentsOf: destination) == Data([
            1, 0, 0, 0, 10, 0, 0, 0,
            2, 0, 0, 0, 21, 0, 0, 0,
            3, 0, 0, 0, 10, 0, 0, 0,
        ]))
        #expect(!FileManager.default.fileExists(atPath: cancelled.path))

        model.start(config)
        try await reach(.ready, with: model)
        model.send(10)
        try await reach(.ready, with: model)
        #expect(model.frame?.index == 1)
        #expect(!FileManager.default.fileExists(atPath: cancelled.path))
        model.cancel()
        try await reach(.cancelled, with: model)
        #expect(!FileManager.default.fileExists(atPath: cancelled.path))
        #expect(try FileManager.default.contentsOfDirectory(atPath: directory.path) == [destination.lastPathComponent])
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_PE_SESSION_TEST_DIRECTORY"] != nil))
    func bundledRunnerExportsTheSelectedFrameAfterTheGuestPresentsAnother() async throws {
        let environment = ProcessInfo.processInfo.environment
        let fixtures = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION_TEST_DIRECTORY"]))
        let runner = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION"]))
        let model = AuthoredPESessionModel(executable: runner)
        defer { model.cancel() }
        model.start(AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(url: fixtures.appendingPathComponent("authored-session-package.exe")),
            companions: [AuthoredPESessionImage(url: fixtures.appendingPathComponent("xenora-authored-companion.dll"))],
            backend: .reference
        ))
        try await reach(.ready, with: model)
        model.send(10)
        try await reach(.ready, with: model)
        let first = try #require(model.frame)
        try #require(first.index == 1)
        let export = AuthoredPEFrameExport(frame: first)

        model.send(21)
        try await reach(.ready, with: model)
        let second = try #require(model.frame)
        try #require(second.index == 2 && second.rgba == expectedPixels(index: 2, input: 21, blue: 0x5f))

        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("Xenora session frame \(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }
        let unavailable = directory.appendingPathComponent("missing/frame.png")
        #expect(throws: (any Error).self) { try export.write(to: unavailable) }
        #expect(!FileManager.default.fileExists(atPath: unavailable.path))

        let destination = directory.appendingPathComponent("first frame.png")
        try export.write(to: destination)
        let source = try #require(CGImageSourceCreateWithURL(destination as CFURL, nil))
        #expect(CGImageSourceGetType(source) as String? == "public.png")
        #expect(CGImageSourceGetCount(source) == 1)
        let image = try #require(CGImageSourceCreateImageAtIndex(source, 0, nil))
        try #require(image.width == 4 && image.height == 3)
        let colorSpace = try #require(CGColorSpace(name: CGColorSpace.sRGB))
        var pixels = [UInt8](repeating: 0, count: 48)
        let decoded = pixels.withUnsafeMutableBytes { buffer -> Bool in
            guard let context = CGContext(
                data: buffer.baseAddress, width: 4, height: 3, bitsPerComponent: 8, bytesPerRow: 16,
                space: colorSpace,
                bitmapInfo: CGBitmapInfo.byteOrder32Big.rawValue | CGImageAlphaInfo.premultipliedLast.rawValue
            ) else { return false }
            context.draw(image, in: CGRect(x: 0, y: 0, width: 4, height: 3))
            return true
        }
        try #require(decoded)
        #expect(Data(pixels) == expectedPixels(index: 1, input: 10, blue: 0x4a))
        model.finish()
        try await reach(.finished, with: model)
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_PE_SESSION_TEST_DIRECTORY"] != nil))
    func bundledRunnerCompletesAnAuthoredPackageFromAReplayFile() async throws {
        let environment = ProcessInfo.processInfo.environment
        let fixtures = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION_TEST_DIRECTORY"]))
        let runner = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION"]))
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("Xenora replay \(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }

        let plan = directory.appendingPathComponent("mixed replay.txt")
        let journal = directory.appendingPathComponent("replay journal.bin")
        try Data("10\r\n21\n10\r\n".utf8).write(to: plan)
        var configuration = AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(url: fixtures.appendingPathComponent("authored-session-package.exe")),
            companions: [AuthoredPESessionImage(url: fixtures.appendingPathComponent("xenora-authored-companion.dll"))],
            backend: .reference,
            guestFileExport: ProgramGuestFileExport(guestPath: #"C:\authored-session.bin"#, destination: journal)
        )
        configuration.replayInputFile = plan
        let model = AuthoredPESessionModel(executable: runner)
        defer { model.cancel() }

        model.start(configuration)
        try await reach(.finished, with: model)
        #expect(model.launchConfiguration?.replayInputFile == plan)
        #expect(model.frames == 3)
        let frame = try #require(model.frame)
        let pixels = expectedPixels(index: 3, input: 10, blue: 0x69)
        #expect(frame.index == 3 && frame.width == 4 && frame.height == 3)
        #expect(frame.rgba == pixels)
        #expect(frame.sha256 == digest(pixels))
        #expect(try Data(contentsOf: journal) == Data([
            1, 0, 0, 0, 10, 0, 0, 0,
            2, 0, 0, 0, 21, 0, 0, 0,
            3, 0, 0, 0, 10, 0, 0, 0,
        ]))

        let empty = directory.appendingPathComponent("empty replay.txt")
        try Data().write(to: empty)
        configuration.replayInputFile = empty
        configuration.guestFileExport = nil
        model.start(configuration)
        try await reach(.finished, with: model)
        #expect(model.frames == 0 && model.frame == nil)

        let invalid = directory.appendingPathComponent("invalid replay.txt")
        let refused = directory.appendingPathComponent("must not publish.bin")
        try Data("10\n21\n4294967296\n".utf8).write(to: invalid)
        configuration.replayInputFile = invalid
        configuration.guestFileExport = ProgramGuestFileExport(
            guestPath: #"C:\authored-session.bin"#, destination: refused
        )
        model.start(configuration)
        try await reach(.failed, with: model)
        #expect(model.statusText.contains("line 3"))
        #expect(model.frames == 0 && model.frame == nil)
        #expect(!FileManager.default.fileExists(atPath: refused.path))
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_PE_SESSION_TEST_DIRECTORY"] != nil))
    func bundledRunnerReplaysAPlanRecordedFromACleanManualSession() async throws {
        let environment = ProcessInfo.processInfo.environment
        let fixtures = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION_TEST_DIRECTORY"]))
        let runner = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION"]))
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("Xenora recorded replay \(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }

        let recorded = directory.appendingPathComponent("recorded session.txt")
        let manualJournal = directory.appendingPathComponent("manual journal.bin")
        let replayJournal = directory.appendingPathComponent("replay journal.bin")
        let guestJournal = #"C:\authored-session.bin"#
        var configuration = AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(url: fixtures.appendingPathComponent("authored-session-package.exe")),
            companions: [AuthoredPESessionImage(url: fixtures.appendingPathComponent("xenora-authored-companion.dll"))],
            backend: .reference,
            guestFileExport: ProgramGuestFileExport(guestPath: guestJournal, destination: manualJournal)
        )
        let model = AuthoredPESessionModel(executable: runner)
        defer { model.cancel() }

        model.start(configuration)
        try await reach(.ready, with: model)
        #expect(model.completedReplayPlan == nil)
        let inputs: [UInt32] = [10, 21, 10]
        for input in inputs {
            model.send(input)
            try await reach(.ready, with: model)
            #expect(model.completedReplayPlan == nil)
        }
        model.finish()
        #expect(model.completedReplayPlan == nil)
        try await reach(.finished, with: model)

        let plan = try #require(model.completedReplayPlan)
        #expect(plan.inputs == inputs)
        try plan.write(to: recorded)
        #expect(try Data(contentsOf: recorded) == Data("10\n21\n10\n".utf8))
        let manualFrame = try #require(model.frame)

        configuration.replayInputFile = recorded
        configuration.guestFileExport = ProgramGuestFileExport(guestPath: guestJournal, destination: replayJournal)
        model.start(configuration)
        #expect(model.completedReplayPlan == nil)
        try await reach(.finished, with: model)
        #expect(model.completedReplayPlan == nil)
        #expect(model.frames == 3)

        let replayFrame = try #require(model.frame)
        let pixels = expectedPixels(index: 3, input: 10, blue: 0x69)
        let hash = digest(pixels)
        for frame in [manualFrame, replayFrame] {
            #expect(frame.index == 3 && frame.width == 4 && frame.height == 3)
            #expect(frame.rgba == pixels)
            #expect(frame.sha256 == hash)
        }
        let journal = Data([
            1, 0, 0, 0, 10, 0, 0, 0,
            2, 0, 0, 0, 21, 0, 0, 0,
            3, 0, 0, 0, 10, 0, 0, 0,
        ])
        #expect(try Data(contentsOf: manualJournal) == journal)
        #expect(try Data(contentsOf: replayJournal) == journal)
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_PE_SESSION_TEST_DIRECTORY"] != nil))
    func bundledRunnerInstallsLiteralStartupArgumentsAndBinaryGuestInput() async throws {
        let runner = URL(fileURLWithPath: try #require(ProcessInfo.processInfo.environment["XENORA_PE_SESSION"]))
        let fixture = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("fixtures/pe/xtre-startup-inputs/xtre-startup-inputs-persistent.exe")
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("Xenora guest startup \(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }
        let executable = directory.appendingPathComponent("Boot guest.exe")
        try FileManager.default.copyItem(at: fixture, to: executable)
        let input = directory.appendingPathComponent("guest input.bin")
        try Data([0x41, 0, 0x0d, 0x0a, 0xff, 0x0d, 0x42, 0x0a]).write(to: input)

        let config = AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(url: executable), companions: [], backend: .reference,
            programArguments: ["two words", "", "say\"hello", "Δ🚀"], standardInputFile: input
        )
        let model = AuthoredPESessionModel(executable: runner)
        defer { model.cancel() }
        model.start(config)
        try await reach(.ready, with: model)
        #expect(model.launchConfiguration == config)
        model.finish()
        try await reach(.finished, with: model)
        #expect(model.frames == 0 && model.frame == nil)
    }

    private func replay(backend: AuthoredPESessionBackend) async throws {
        let environment = ProcessInfo.processInfo.environment
        let directory = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION_TEST_DIRECTORY"]))
        let executable = directory.appendingPathComponent("authored-session-package.exe")
        let companion = directory.appendingPathComponent("xenora-authored-companion.dll")
        let runner = URL(fileURLWithPath: try #require(environment["XENORA_PE_SESSION"]))
        let model = AuthoredPESessionModel(executable: runner)
        defer { model.cancel() }

        let root = AuthoredPESessionImage(url: executable)
        let dll = AuthoredPESessionImage(url: companion)
        model.start(AuthoredPESessionConfiguration(
            executable: root,
            companions: [AuthoredPESessionImage(url: runner)],
            backend: backend
        ))
        try await reach(.failed, with: model)
        #expect(model.statusText.contains("companion DLL"))
        #expect(model.frame == nil)

        model.start(AuthoredPESessionConfiguration(executable: root, companions: [dll], backend: backend))
        try await reach(.ready, with: model)
        for (position, input, blue) in [(1, UInt32(10), UInt8(0x4a)), (2, 21, 0x5f), (3, 10, 0x69)] {
            model.send(input)
            try await reach(.ready, with: model)
            let frame = try #require(model.frame)
            let expected = expectedPixels(index: position, input: input, blue: blue)
            #expect(frame.index == position && frame.width == 4 && frame.height == 3)
            #expect(frame.rgba == expected)
            #expect(frame.sha256 == digest(expected))
            #expect(frame.image?.width == 4 && frame.image?.height == 3)
        }
        model.finish()
        try await reach(.finished, with: model)
        #expect(model.frames == 3)
    }

    private func reach(_ phase: AuthoredPESessionModel.Phase, with model: AuthoredPESessionModel) async throws {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: .seconds(20))
        while model.phase != phase && model.phase != .failed && clock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        try #require(model.phase == phase, "Session state is \(model.phase). \(model.statusText)")
    }

    private func expectedPixels(index: Int, input: UInt32, blue: UInt8) -> Data {
        let triangleColumn = input.isMultiple(of: 2) ? 0 : 3
        var rgba = Data()
        for _ in 0..<3 {
            for column in 0..<4 {
                let pixel: [UInt8] = column == triangleColumn
                    ? [255, 0, 0, 255]
                    : [UInt8(input), UInt8(index), blue, 255]
                rgba.append(contentsOf: pixel)
            }
        }
        return rgba
    }

    private func digest(_ bytes: Data) -> String {
        SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined()
    }
}
