// SPDX-License-Identifier: GPL-3.0-or-later
import Darwin
import Foundation
import Testing
@testable import Xenora

struct ProgramRunnerTests {
    @Test func exportOptionsPrecedeOpaqueGuestArguments() {
        let program = URL(fileURLWithPath: "/temporary files/original guest.exe")
        let destination = URL(fileURLWithPath: "/temporary files/host output.bin")
        let guestPath = #"C:\Guest Files\report.bin"#
        let export = ProgramGuestFileExport(guestPath: guestPath, destination: destination)
        let programArguments = ["--export-guest-file", "two words", ""]

        #expect(ProgramRunner.arguments(
            for: program, trace: true, programArguments: programArguments, guestFileExport: export
        ) == [
            "run", "--experimental", "--trace", "--pe", program.path,
            "--export-guest-file", guestPath, destination.path, "--",
        ] + programArguments)
        #expect(ProgramRunner.arguments(for: program, trace: false, programArguments: []) == [
            "run", "--experimental", "--pe", program.path,
        ])
        #expect(ProgramRunner.arguments(for: program, trace: false, programArguments: ["--startup-report"],
                                        reportStartup: true) == [
            "run", "--experimental", "--pe", program.path, "--startup-report", "--", "--startup-report",
        ])
    }

    @Test func packagePathsPrecedeOpaqueGuestArguments() {
        let program = URL(fileURLWithPath: "/temporary files/package guest.exe")
        let first = URL(fileURLWithPath: #"/temporary files/math "provider".dll"#)
        let second = URL(fileURLWithPath: "/temporary files/chain provider.dll")
        let guestArguments = ["--package", #""guest value""#, "two words", ""]

        #expect(ProgramRunner.arguments(
            for: program, trace: false, programArguments: guestArguments,
            companionDLLs: [first, second]
        ) == [
            "run", "--experimental", "--pe", program.path,
            "--package", first.path, "--package", second.path, "--",
        ] + guestArguments)
        #expect(ProgramRunner.arguments(
            for: program, trace: false, programArguments: guestArguments, companionDLLs: []
        ) == ["run", "--experimental", "--pe", program.path, "--"] + guestArguments)
    }

    @Test func metalBackendOptionPrecedesOpaqueGuestArguments() {
        let program = URL(fileURLWithPath: "/temporary files/scene.exe")
        let companion = URL(fileURLWithPath: "/temporary files/provider.dll")
        let guest = ["--graphics-backend", "reference", ""]
        #expect(ProgramRunner.arguments(
            for: program, trace: true, programArguments: guest,
            companionDLLs: [companion], graphicsBackend: .metal, reportStartup: true
        ) == [
            "run", "--experimental", "--trace", "--pe", program.path,
            "--package", companion.path, "--graphics-backend", "metal", "--startup-report", "--",
        ] + guest)
    }

    @Test func guestEnvironmentKeepsEmptyValuesAndPrecedesGuestArguments() throws {
        let program = URL(fileURLWithPath: "/fixtures/guest.exe")
        let variables = [
            GuestEnvironmentEntry(name: "APP_LABEL", value: "  left=right Δ  "),
            GuestEnvironmentEntry(name: "APP_EMPTY", value: ""),
        ]
        let options = try GuestEnvironmentEntry.commandArguments(variables)
        #expect(ProgramRunner.arguments(
            for: program, trace: false, programArguments: ["--env", "opaque=guest"],
            guestEnvironmentArguments: options, reportStartup: true
        ) == [
            "run", "--experimental", "--pe", program.path, "--startup-report",
            "--env", "APP_LABEL=  left=right Δ  ", "--env", "APP_EMPTY=",
            "--", "--env", "opaque=guest",
        ])
    }

    @Test func invalidGuestEnvironmentIsRefusedBeforeTheWorkerStarts() {
        let program = URL(fileURLWithPath: "/fixtures/guest.exe")
        let worker = URL(fileURLWithPath: "/bin/echo")
        let rejected = ProgramRunner.run(
            program, trace: false,
            guestEnvironment: [GuestEnvironmentEntry(name: "INVALID=NAME", value: "value-canary")],
            worker: worker
        )
        #expect(rejected.exitStatus == nil)
        #expect(rejected.standardOutput.isEmpty)
        #expect(rejected.launchError != nil)
        #expect(rejected.launchError?.contains("value-canary") == false)
    }

    @Test func packageValidationUsesTheWorkersNameAndCountLimits() {
        let program = URL(fileURLWithPath: "/fixtures/Guest.exe")
        let valid = URL(fileURLWithPath: "/provider path/data file.dll")
        let duplicateRoot = URL(fileURLWithPath: "/other/guest.EXE")
        let invalid = URL(fileURLWithPath: "/fixtures/café.dll")

        #expect(ProgramRunner.companionValidationError(executable: program, companionDLLs: [valid]) == nil)
        #expect(ProgramRunner.companionValidationError(executable: program, companionDLLs: [duplicateRoot]) != nil)
        #expect(ProgramRunner.companionValidationError(executable: program, companionDLLs: [invalid]) != nil)
        #expect(ProgramRunner.companionValidationError(executable: invalid, companionDLLs: [valid]) != nil)
        #expect(ProgramRunner.companionValidationError(executable: invalid, companionDLLs: []) == nil)

        let libraries = (0..<256).map { URL(fileURLWithPath: "/fixtures/library-\($0).dll") }
        #expect(ProgramRunner.companionValidationError(executable: program, companionDLLs: Array(libraries.dropLast())) == nil)
        #expect(ProgramRunner.companionValidationError(executable: program, companionDLLs: libraries) != nil)
    }

    private static let repository = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent() // XenoraTests
        .deletingLastPathComponent() // Tests
        .deletingLastPathComponent() // app
        .deletingLastPathComponent()

    private static let packageTestWorker: URL? = {
        if let override = ProcessInfo.processInfo.environment["XENORA_PROGRAM_PACKAGE_TEST_WORKER"] {
            return URL(fileURLWithPath: override)
        }
        let bundled = repository.appendingPathComponent("build/Xenora.app/Contents/MacOS/xenora-cli")
        return FileManager.default.isExecutableFile(atPath: bundled.path) ? bundled : nil
    }()

    @Test(.enabled(if: ProgramRunnerTests.packageTestWorker != nil))
    func theNativeRunnerFailureExportsObservedStages() throws {
        let worker = try #require(Self.packageTestWorker)
        let fixture = Self.repository.appendingPathComponent("fixtures/pe/delay-imports.exe")
        let run = ProgramRunner.run(fixture, trace: true, worker: worker, reportStartup: true)
        #expect(run.exitStatus == 125)
        #expect(run.guestExitStatus == nil)
        #expect(run.standardError.contains("fixture-ordinary.dll"))
        let observed = try #require(run.sessionCompatibility)
        #expect(observed.status == "failed")
        #expect(observed.outcome.kind == "known_failure")
        #expect(observed.outcome.phase == "startup")
        #expect(observed.stages.first { $0.category == "relocation" }?.state == "observed_completed")
        #expect(observed.stages.first { $0.category == "import_binding" }?.state == "not_observed")
        let document = try ProgramRunDiagnosticExport(result: run)
        let object = try #require(JSONSerialization.jsonObject(with: document.data) as? [String: Any])
        #expect(object["session_report_available"] as? Bool == true)
        let text = String(decoding: document.data, as: UTF8.self)
        #expect(!text.contains("fixture-ordinary.dll"))
        #expect(!text.contains(fixture.path))
    }

    @Test(.enabled(if: ProgramRunnerTests.packageTestWorker != nil))
    func theNativeRunnerLoadsBothOriginalCompanionDLLs() throws {
        let worker = try #require(Self.packageTestWorker)
        let source = Self.repository.appendingPathComponent("fixtures/pe/multidll", isDirectory: true)
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("Xenora program package \(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }

        let images = ["multidll-consumer.exe", "xenora_chain.dll", "xenora_math.dll"].map {
            directory.appendingPathComponent($0)
        }
        for image in images {
            try FileManager.default.copyItem(at: source.appendingPathComponent(image.lastPathComponent), to: image)
        }
        let program = images[0]
        let packaged = ProgramRunner.run(
            program, trace: false, companionDLLs: Array(images.dropFirst()), worker: worker
        )
        #expect(packaged.launchError == nil)
        #expect(packaged.exitStatus == 70, "\(packaged.standardError)")
        #expect(packaged.guestExitStatus == 70)
        #expect(!packaged.truncated)

        let standalone = ProgramRunner.run(program, trace: false, worker: worker)
        #expect(standalone.launchError == nil)
        #expect(standalone.exitStatus == 125, "\(standalone.standardError)")
        #expect(standalone.guestExitStatus == nil)
        #expect(standalone.standardError.contains("xenora_math.dll!XenoraAdd"))
    }

    @Test(.enabled(if: ProgramRunnerTests.packageTestWorker != nil))
    func theNativeRunnerSuppliesOnlyTheExplicitGuestEnvironment() throws {
        let worker = try #require(Self.packageTestWorker)
        let program = Self.repository.appendingPathComponent(
            "fixtures/pe/xtre-startup-environment/xtre-startup-environment.exe"
        )
        let variables = [
            GuestEnvironmentEntry(name: "XTRE_UNICODE", value: "earlier=value"),
            GuestEnvironmentEntry(name: "XtRe_UnIcOdE", value: "Δ🚀"),
            GuestEnvironmentEntry(name: "XTRE_EMPTY", value: ""),
            GuestEnvironmentEntry(name: "XENORA_STORAGE_SCOPE", value: "env-scope"),
        ]
        let configured = ProgramRunner.run(program, trace: false, guestEnvironment: variables, worker: worker)
        #expect(configured.launchError == nil)
        #expect(configured.exitStatus == 0, "\(configured.standardError)")
        #expect(configured.guestExitStatus == 0)
        #expect(configured.standardOutput.isEmpty)
        #expect(!configured.truncated)

        let fresh = ProgramRunner.run(program, trace: false, worker: worker)
        #expect(fresh.launchError == nil)
        #expect(fresh.exitStatus == 48, "\(fresh.standardError)")
        #expect(fresh.guestExitStatus == 48)
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_TEST_PROGRAM_METAL"] == "1"))
    func theNativeRunnerExportsBothOriginalPackageSceneFramesWithMetal() throws {
        let worker = try #require(Self.packageTestWorker)
        let scene = Self.repository.appendingPathComponent("fixtures/pe/package-scene", isDirectory: true)
        let program = scene.appendingPathComponent("xenora-package-scene.exe")
        let companion = scene.appendingPathComponent("xenora_scene.dll")
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("Xenora Metal scene \(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }

        var expected = Data()
        let colors: [[UInt8]] = [[255, 0, 0, 255], [10, 20, 30, 255]]
        for color in colors {
            for _ in 0..<12 { expected.append(contentsOf: color) }
        }
        var referencePixels: Data?
        for backend in [AuthoredPESessionBackend.reference, .metal] {
            let destination = directory.appendingPathComponent("\(backend.rawValue).bin")
            let export = ProgramGuestFileExport(guestPath: #"C:\package-frames.bin"#, destination: destination)
            let result = ProgramRunner.run(
                program, trace: true, guestFileExport: export, companionDLLs: [companion],
                graphicsBackend: backend, worker: worker
            )
            #expect(result.launchError == nil)
            #expect(result.exitStatus == 0, "\(result.standardError)")
            #expect(result.guestExitStatus == 0)
            #expect(!result.truncated)
            let pixels = try Data(contentsOf: destination)
            #expect(pixels == expected)
            if backend == .metal {
                #expect(result.standardError.contains("trace graphics backend=metal frames=2 last_draws=1 width=4 height=3"))
                #expect(pixels == referencePixels)
            } else {
                referencePixels = pixels
            }
        }
    }

    @Test @MainActor
    func savePanelRequiresAnUnusedDestination() throws {
        let destination = FileManager.default.temporaryDirectory
            .appendingPathComponent("Xenora export \(UUID().uuidString).bin")
        let policy = GuestFileExportSaveDelegate.shared
        try policy.panel(self, validate: destination)
        try Data([1]).write(to: destination, options: .withoutOverwriting)
        defer { try? FileManager.default.removeItem(at: destination) }
        #expect(throws: CocoaError.self) {
            try policy.panel(self, validate: destination)
        }
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_GUEST_FILE_EXPORT_FIXTURE"] != nil))
    func theNativeRunnerExportsTheOriginalGuestBytes() throws {
        let fixturePath = try #require(ProcessInfo.processInfo.environment["XENORA_GUEST_FILE_EXPORT_FIXTURE"])
        let fixture = URL(fileURLWithPath: fixturePath)
        let worker = try #require(ProgramRunner.workerURL())
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("Xenora guest export \(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }

        let destination = directory.appendingPathComponent("host output.bin")
        let export = ProgramGuestFileExport(guestPath: #"C:\guest-export.bin"#, destination: destination)
        let result = ProgramRunner.run(fixture, trace: true, guestFileExport: export, worker: worker)
        #expect(result.launchError == nil)
        #expect(result.exitStatus == 0, "\(result.standardError)")
        #expect(result.guestExitStatus == 0)
        #expect(!result.truncated)
        #expect(try Data(contentsOf: destination) == Data([0, 0x41, 0x0a, 0x0d, 0, 0xff, 0x80]))

        let original = Data([0x31, 0x62, 0x93])
        try original.write(to: destination)
        let collision = ProgramRunner.run(fixture, trace: false, guestFileExport: export, worker: worker)
        #expect(collision.exitStatus == 125, "\(collision.standardError)")
        #expect(collision.guestExitStatus == nil)
        #expect(try Data(contentsOf: destination) == original)

        let unpublished = directory.appendingPathComponent("failed guest.bin")
        let failureExport = ProgramGuestFileExport(guestPath: export.guestPath, destination: unpublished)
        let failure = ProgramRunner.run(fixture, trace: false, programArguments: ["fail"],
                                        guestFileExport: failureExport, worker: worker)
        #expect(failure.exitStatus == 1, "\(failure.standardError)")
        #expect(failure.guestExitStatus == 256)
        #expect(failure.summary == "Exited with status 256.")
        #expect(!failure.standardError.contains("xenora-startup "))
        #expect(!FileManager.default.fileExists(atPath: unpublished.path))
    }

    private static func guestReport(_ guest: UInt64, code: Int32, protocolState: String = "complete",
                                    entryReturned: Bool = false) -> String {
        var stages = ["parsed", "mapped", "relocated", "imports_bound"]
        if entryReturned { stages += ["tls_completed", "entry_started", "entry_returned"] }
        let events = stages.map {
            #"{"stage":"\#($0)","completed":\#($0 != "entry_started")}"#
        }.joined(separator: ",")
        return #"xenora-startup {"schema_version":1,"events":[\#(events)],"last_completed_stage":"\#(entryReturned ? "entry_returned" : "imports_bound")","protocol":"\#(protocolState)","outcome":{"kind":"guest_exit","guest_status":\#(guest),"worker_code":\#(code)}}"#
    }

    @Test func showsExactGuestStatusRegardlessOfTheHostCode() throws {
        let cases: [(UInt32, Int32)] = [(0, 0), (2, 2), (124, 124), (125, 125), (256, 1), (.max, 255)]
        for (guest, code) in cases {
            let report = Self.guestReport(UInt64(guest), code: code)
            try Self.withWorker(script: """
                test "$5" = --startup-report
                printf '%s' 'unterminated diagnostic' >&2
                printf '\\n%s\\n' '\(report)' >&2
                exit \(code)
                """) { _, worker, program, _ in
                let result = ProgramRunner.run(program, trace: false, worker: worker)
                #expect(result.exitStatus == code)
                #expect(result.guestExitStatus == guest)
                #expect(result.summary == "Exited with status \(guest).")
                #expect(result.standardError == "unterminated diagnostic")
                #expect(!result.truncated)
            }
        }
    }

    @Test func parsesTheFinalReportEvenWhenDisplayedStderrIsBounded() throws {
        let cap = ProgramRunner.outputLimit
        let report = Self.guestReport(256, code: 1)
        for byteCount in [cap - 3, cap + 37] {
            try Self.withWorker(script: """
                printf '%0\(byteCount)d' 0 >&2
                printf '\\n%s\\n' '\(report)' >&2
                exit 1
                """) { _, worker, program, _ in
                let result = ProgramRunner.run(program, trace: false, worker: worker)
                #expect(result.guestExitStatus == 256)
                #expect(result.standardError == String(repeating: "0", count: min(byteCount, cap)))
                #expect(result.truncated == (byteCount > cap))
            }
        }
    }

    @Test func reportsExactExitWhileDescendantKeepsOutputPipesOpen() throws {
        let report = Self.guestReport(256, code: 1)
        try Self.withWorker(script: """
            /bin/sleep 8 </dev/null &
            printf '%s' "$!" > "${4}.started"
            printf '%s' 'captured stdout'
            printf '%s' 'captured stderr' >&2
            printf '\\n%s\\n' '\(report)' >&2
            exit 1
            """) { _, worker, program, marker in
            var descendant: Int32?
            defer {
                if let descendant { _ = Darwin.kill(descendant, SIGTERM) }
            }
            let started = DispatchTime.now()
            let result = ProgramRunner.run(program, trace: false, worker: worker)
            let elapsed = DispatchTime.now().uptimeNanoseconds - started.uptimeNanoseconds
            descendant = Int32(try String(contentsOf: marker, encoding: .utf8))
            let pid = try #require(descendant)
            #expect(elapsed < 4_000_000_000)
            #expect(Darwin.kill(pid, 0) == 0)
            #expect(result.exitStatus == 1)
            #expect(result.guestExitStatus == 256)
            #expect(result.summary == "Exited with status 256.")
            #expect(result.standardOutput == "captured stdout")
            #expect(result.standardError == "captured stderr")
            #expect(result.truncated)
        }
    }

    @Test func aRunnerThatIgnoresTerminationCannotBlockTheApp() throws {
        try Self.withWorker(script: """
            trap '' TERM
            printf '%s' "$$" > "${4}.started"
            printf '%s' 'waiting' >&2
            exec /bin/sleep 8
            """) { _, worker, program, marker in
            let started = DispatchTime.now()
            let result = ProgramRunner.run(program, trace: false, worker: worker, backstop: 0.5)
            let elapsed = DispatchTime.now().uptimeNanoseconds - started.uptimeNanoseconds
            let pid = try #require(Int32(String(contentsOf: marker, encoding: .utf8)))
            #expect(elapsed < 6_000_000_000)
            #expect(Darwin.kill(pid, 0) == -1)
            #expect(result.exitStatus == nil)
            #expect(result.guestExitStatus == nil)
            #expect(result.standardError == "waiting")
            #expect(!result.truncated)
        }
    }

    @Test func fallsBackUnlessTheFinalReportMatchesTheObservedExit() throws {
        let logs = [
            "plain runner error",
            "xenora-startup {",
            Self.guestReport(125, code: 124),
            Self.guestReport(124, code: 125),
            Self.guestReport(125, code: 125, protocolState: "partial"),
            Self.guestReport(125, code: 125).replacingOccurrences(of: "relocated", with: "skipped_stage"),
            Self.guestReport(UInt64(UInt32.max) + 1, code: 125),
            Self.guestReport(125, code: 125) + "\nmore stderr after the report",
        ]
        for log in logs {
            try Self.withWorker(script: """
                printf '\\n%s\\n' '\(log)' >&2
                exit 125
                """) { _, worker, program, _ in
                let result = ProgramRunner.run(program, trace: false, worker: worker)
                #expect(result.exitStatus == 125)
                #expect(result.guestExitStatus == nil)
                #expect(result.summary == "The run failed (exit 125).")
                #expect(result.standardError == "\n\(log)\n")
            }
        }
    }

    @Test func hidesOnlyTheValidatedFinalReport() throws {
        let earlier = Self.guestReport(125, code: 125)
        let failure = #"xenora-startup {"schema_version":1,"events":[],"last_completed_stage":null,"protocol":"complete","outcome":{"kind":"known_failure","phase":"admission","message":"actual runner error","message_truncated":false,"worker_code":125}}"#
        try Self.withWorker(script: """
            printf '\\n%s\\n' '\(earlier)' >&2
            printf '%s\\n' 'run failed: actual runner error' >&2
            printf '\\n%s\\n' '\(failure)' >&2
            exit 125
            """) { _, worker, program, _ in
            let result = ProgramRunner.run(program, trace: false, worker: worker)
            #expect(result.guestExitStatus == nil)
            #expect(result.summary == "The run failed (exit 125).")
            #expect(result.standardError == "\n\(earlier)\nrun failed: actual runner error\n")
        }
    }

    private static func sessionReport(guest: UInt64, code: Int32, entryReturned: Bool = false) -> String {
        let categories = [
            "runtime_initialization", "image_admission", "image_mapping", "relocation",
            "import_binding", "cpu_execution", "graphics_submission", "frame_presentation",
            "session_shutdown",
        ]
        let states = [
            entryReturned ? "observed_completed" : "not_observed", "observed_completed", "observed_completed",
            "observed_completed", "observed_completed", entryReturned ? "observed_completed" : "not_observed",
            "unsupported", "unsupported", "not_observed",
        ]
        let stages = zip(categories, states).map { category, state in
            #"{"category":"\#(category)","state":"\#(state)","detail":null}"#
        }.joined(separator: ",")
        return #"xenora-session-compat {"schema_version":1,"kind":"session_compatibility_report","status":"completed","scope":"runtime_observed","source":"cli","protocol":"complete","application":null,"graphics_backend":null,"stages":[\#(stages)],"unsupported_capabilities":["graphics_submission","frame_presentation"],"outcome":{"kind":"guest_exit","guest_status":\#(guest),"phase":null,"message":null,"message_truncated":false,"worker_code":\#(code),"worker_signal":null,"exit_reason":null,"exit_status":null},"resources":{"open_handles":null},"interpretation":"Stages are runtime observations; absence is not success."}"#
    }

    @Test func aValidSessionReportIsConsumedAfterTheStartupReport() throws {
        let session = Self.sessionReport(guest: 256, code: 1, entryReturned: true)
        let startup = Self.guestReport(256, code: 1, entryReturned: true)
        try Self.withWorker(script: """
            printf 'diagnostic\\n' >&2
            printf '%s\\n' '\(session)' >&2
            printf '\\n%s\\n' '\(startup)' >&2
            exit 1
            """) { _, worker, program, _ in
            let result = ProgramRunner.run(program, trace: false, worker: worker)
            #expect(result.exitStatus == 1)
            #expect(result.guestExitStatus == 256)
            let report = try #require(result.sessionCompatibility)
            #expect(report.status == "completed")
            #expect(report.summary().contains("cpu_execution: observed_completed"))
            #expect(report.summary().contains("graphics_submission: unsupported"))
            #expect(report.summary().contains("frame_presentation: unsupported"))
            #expect(result.standardError == "diagnostic\n")
        }
    }

    @Test func aGuestExitDuringInitializationDoesNotClaimEntryExecution() throws {
        let session = Self.sessionReport(guest: 256, code: 1)
        let startup = Self.guestReport(256, code: 1)
        try Self.withWorker(script: """
            printf '%s\\n' '\(session)' >&2
            printf '\\n%s\\n' '\(startup)' >&2
            exit 1
            """) { _, worker, program, _ in
            let result = ProgramRunner.run(program, trace: false, worker: worker)
            #expect(result.guestExitStatus == 256)
            #expect(result.standardError.isEmpty)
            let report = try #require(result.sessionCompatibility)
            #expect(report.stages.first { $0.category == "runtime_initialization" }?.state == "not_observed")
            #expect(report.stages.first { $0.category == "cpu_execution" }?.state == "not_observed")
        }
    }

    @Test func anInvalidSessionReportStaysVisibleAndIsNotDisplayed() throws {
        let valid = Self.sessionReport(guest: 256, code: 1)
        let startup = Self.guestReport(256, code: 1)
        let invalid = [
            valid.replacingOccurrences(of: "xenora-session-compat ", with: "", options: .anchored),
            valid.replacingOccurrences(of: "\"schema_version\":1", with: "\"schema_version\":2"),
            valid.replacingOccurrences(of: "\"worker_code\":1", with: "\"worker_code\":125"),
            valid.replacingOccurrences(of: "\"guest_status\":256", with: "\"guest_status\":257"),
            valid.replacingOccurrences(of: "\"image_admission\"", with: "\"bogus_stage\""),
            valid.replacingOccurrences(of: "\"state\":\"not_observed\"", with: "\"state\":\"unknown_state\""),
            valid.replacingOccurrences(of: "\"category\":\"cpu_execution\",\"state\":\"not_observed\"",
                                       with: "\"category\":\"cpu_execution\",\"state\":\"observed_completed\""),
            valid.replacingOccurrences(of: "\"status\":\"completed\"", with: "\"status\":\"failed\""),
        ]
        for session in invalid {
            try Self.withWorker(script: """
                printf '%s\\n' '\(session)' >&2
                printf '\\n%s\\n' '\(startup)' >&2
                exit 1
                """) { _, worker, program, _ in
                let result = ProgramRunner.run(program, trace: false, worker: worker)
                #expect(result.exitStatus == 1)
                #expect(result.guestExitStatus == 256)
                #expect(result.sessionCompatibility == nil)
                #expect(result.standardError == "\(session)\n")
            }
        }
    }

    @Test func aValidFailurePairRetainsTheObservedFailureAndRawDiagnostics() throws {
        let session = Self.failureSessionReport()
        let startup = Self.failureStartupReport
        try Self.withWorker(script: """
            printf '%s\\n' 'run failed: unresolved import' >&2
            printf '%s\\n' '\(session)' >&2
            printf '\\n%s\\n' '\(startup)' >&2
            exit 125
            """) { _, worker, program, _ in
            let result = ProgramRunner.run(program, trace: false, worker: worker)
            #expect(result.exitStatus == 125)
            #expect(result.guestExitStatus == nil)
            #expect(result.standardError == "run failed: unresolved import\n")
            let report = try #require(result.sessionCompatibility)
            #expect(report.status == "failed")
            #expect(report.outcome.kind == "known_failure")
            #expect(report.outcome.phase == "startup")
            #expect(report.stages.first(where: { $0.category == "import_binding" })?.state == "not_observed")
        }
    }

    @Test func failureSessionRequiresAnAdjacentMatchingStartupRecord() throws {
        let session = Self.failureSessionReport()
        let startup = Self.failureStartupReport
        let cases: [(String, String)] = [
            (session + "\n", session + "\n"),
            (session + "\n\nxenora-startup {\n", session + "\n\nxenora-startup {\n"),
            (session + "\nseparate diagnostic\n\n" + startup + "\n", session + "\nseparate diagnostic\n"),
            (Self.failureSessionReport(source: "xtre") + "\n\n" + startup + "\n", Self.failureSessionReport(source: "xtre") + "\n"),
            (Self.failureSessionReport(phase: "execution") + "\n\n" + startup + "\n", Self.failureSessionReport(phase: "execution") + "\n"),
        ]
        for (wire, expected) in cases {
            try Self.withWorker(script: """
                printf '%s' '\(wire)' >&2
                exit 125
                """) { _, worker, program, _ in
                let result = ProgramRunner.run(program, trace: false, worker: worker)
                #expect(result.exitStatus == 125)
                #expect(result.guestExitStatus == nil)
                #expect(result.sessionCompatibility == nil)
                #expect(result.standardError == expected)
            }
        }
    }

    private static let failureStartupReport = #"xenora-startup {"schema_version":1,"events":[{"stage":"parsed","completed":true},{"stage":"mapped","completed":true},{"stage":"relocated","completed":true}],"last_completed_stage":"relocated","protocol":"complete","outcome":{"kind":"known_failure","phase":"startup","message":"unresolved import","message_truncated":false,"worker_code":125}}"#

    private static func failureSessionReport(source: String = "cli", phase: String = "startup") -> String {
        let stages = [
            ("runtime_initialization", "not_observed"), ("image_admission", "observed_completed"),
            ("image_mapping", "observed_completed"), ("relocation", "observed_completed"),
            ("import_binding", "not_observed"), ("cpu_execution", "not_observed"),
            ("graphics_submission", "unsupported"), ("frame_presentation", "unsupported"),
            ("session_shutdown", "not_observed"),
        ].map { category, state in
            #"{"category":"\#(category)","state":"\#(state)","detail":null}"#
        }.joined(separator: ",")
        return #"xenora-session-compat {"schema_version":1,"kind":"session_compatibility_report","status":"failed","scope":"runtime_observed","source":"\#(source)","protocol":"complete","application":null,"graphics_backend":null,"stages":[\#(stages)],"unsupported_capabilities":["graphics_submission","frame_presentation"],"outcome":{"kind":"known_failure","guest_status":null,"phase":"\#(phase)","message":"unresolved import","message_truncated":false,"worker_code":125,"worker_signal":null,"exit_reason":null,"exit_status":null},"resources":{"open_handles":null},"interpretation":"Stages are runtime observations; absence is not success."}"#
    }

    @Test func environmentOverrideUsesTheLegacyCommandLine() throws {
        let report = Self.guestReport(125, code: 125)
        for trace in [false, true] {
            let optionCheck = trace ? "test \"$3\" = --trace\ntest \"$4\" = --pe" : "test \"$3\" = --pe"
            try Self.withWorker(script: """
                test "$#" = \(trace ? 5 : 4)
                \(optionCheck)
                printf '%s\\n' 'trace stage=exit entry_steps=1' >&2
                printf '\\n%s\\n' '\(report)' >&2
                exit 125
                """) { _, worker, program, _ in
                let result = ProgramRunner.run(program, trace: trace, environment: ["XENORA_CLI": worker.path])
                #expect(result.exitStatus == 125)
                #expect(result.guestExitStatus == nil)
                #expect(result.summary == "The run failed (exit 125) after stage exit.")
                #expect(result.lastStage == "exit")
                #expect(result.standardError == "trace stage=exit entry_steps=1\n\n\(report)\n")
            }
        }
    }

    private static func withWorker(
        script: String? = nil,
        _ body: (_ directory: URL, _ worker: URL, _ program: URL, _ marker: URL) throws -> Void
    ) throws {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("Xenora stdin \(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }

        let worker = directory.appendingPathComponent("test worker")
        let program = directory.appendingPathComponent("original guest.exe")
        let marker = program.appendingPathExtension("started")
        // The production CLI receives the guest path as argument four when
        // tracing is off. Use it only to mark that a process was launched.
        // The independent system tool reads stdin to EOF and displays raw bytes.
        let bodyScript = script ?? """
            printf 'started' > "${4}.started"
            exec /usr/bin/od -An -v -t x1
            """
        try Data("#!/bin/sh\nset -eu\n\(bodyScript)\n".utf8).write(to: worker)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: worker.path)
        try Data().write(to: program)
        try body(directory, worker, program, marker)
    }

    @Test func theWorkerReceivesExactInputAndEOF() throws {
        try Self.withWorker { directory, worker, program, marker in
            let input = directory.appendingPathComponent("input with spaces.bin")
            let empty = directory.appendingPathComponent("empty.bin")
            try Data([0x00, 0x41, 0x0d, 0x0a, 0xff, 0x80, 0x1a]).write(to: input)
            try Data().write(to: empty)

            let cases: [(URL?, [String])] = [
                (input, ["00", "41", "0d", "0a", "ff", "80", "1a"]),
                (nil, []),
                (empty, []),
            ]
            for (file, expected) in cases {
                let result = ProgramRunner.run(program, trace: false, standardInput: file, worker: worker)
                #expect(result.launchError == nil)
                #expect(result.exitStatus == 0)
                #expect(result.standardError.isEmpty)
                #expect(!result.truncated)
                let actual = result.standardOutput.split(whereSeparator: \.isWhitespace).map(String.init)
                #expect(actual == expected)
                try #require(FileManager.default.fileExists(atPath: marker.path))
                try FileManager.default.removeItem(at: marker)
            }
        }
    }

    @Test func refusedInputNeverLaunchesTheWorker() throws {
        try Self.withWorker { directory, worker, program, marker in
            let missing = directory.appendingPathComponent("missing.bin")
            let large = directory.appendingPathComponent("too large.bin")
            let fifo = directory.appendingPathComponent("input.fifo")
            let fifoLink = directory.appendingPathComponent("input link")
            try Data(repeating: 0x41, count: 1024 * 1024 + 1).write(to: large)
            try #require(Darwin.mkfifo(fifo.path, 0o600) == 0)
            try FileManager.default.createSymbolicLink(at: fifoLink, withDestinationURL: fifo)

            for input in [missing, directory, large, fifo, fifoLink] {
                let result = ProgramRunner.run(program, trace: false, standardInput: input, worker: worker)
                #expect(result.launchError != nil)
                #expect(result.exitStatus == nil)
                #expect(result.standardOutput.isEmpty)
                #expect(result.standardError.isEmpty)
                #expect(!FileManager.default.fileExists(atPath: marker.path))
            }
        }
    }
}
