// SPDX-License-Identifier: GPL-3.0-or-later

import CryptoKit
import Foundation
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
