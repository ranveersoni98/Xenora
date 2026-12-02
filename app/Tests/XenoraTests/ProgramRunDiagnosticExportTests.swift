// SPDX-License-Identifier: GPL-3.0-or-later
import Foundation
import Testing
@testable import Xenora

struct ProgramRunDiagnosticExportTests {
    private static let privateText = "/Users/example/private-title.exe ARG_SECRET ENV_SECRET STDIN_SECRET GUEST_PAYLOAD"
    private static let categories = [
        "runtime_initialization", "image_admission", "image_mapping", "relocation",
        "import_binding", "cpu_execution", "graphics_submission", "frame_presentation", "session_shutdown",
    ]
    private static let failureStates = [
        "not_observed", "observed_completed", "observed_completed", "observed_completed",
        "not_observed", "not_observed", "unsupported", "unsupported", "not_observed",
    ]

    private func report(status: String = "failed", outcome: String = "known_failure", phase: String? = "startup",
                        workerCode: Int32 = 125, guest: UInt32? = nil,
                        states: [String] = ProgramRunDiagnosticExportTests.failureStates,
                        unsupported: [String] = ["graphics_submission", "frame_presentation"]) -> SessionCompatibilityReport {
        SessionCompatibilityReport(
            schemaVersion: 1, kind: "session_compatibility_report", status: status,
            scope: "runtime_observed", source: "cli", protocol: "complete",
            application: Self.privateText, graphicsBackend: Self.privateText,
            stages: zip(Self.categories, states).map {
                SessionCompatibilityReport.Stage(category: $0, state: $1, detail: Self.privateText)
            },
            unsupportedCapabilities: unsupported,
            outcome: SessionCompatibilityReport.Outcome(
                kind: outcome, guestStatus: guest, phase: phase, message: Self.privateText,
                messageTruncated: true, workerCode: workerCode, workerSignal: nil,
                exitReason: Self.privateText, exitStatus: nil
            ), resources: SessionCompatibilityReport.Resources(openHandles: 42), interpretation: Self.privateText
        )
    }

    private func result(exit: Int32? = 125, guest: UInt32? = nil, launchError: String? = nil,
                        duration: Double = 17.25, session: SessionCompatibilityReport? = nil) -> ProgramRunResult {
        ProgramRunResult(
            exitStatus: exit, guestExitStatus: guest, standardOutput: Self.privateText,
            standardError: Self.privateText, truncated: true, lastStage: Self.privateText,
            launchError: launchError, hostMilliseconds: duration, sessionCompatibility: session
        )
    }

    private func json(_ data: Data) throws -> [String: Any] {
        try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
    }

    @Test func aFailedSessionExportsOnlyTheFixedAllowlistedSchema() throws {
        let document = try ProgramRunDiagnosticExport(result: result(session: report()))
        let object = try json(document.data)
        #expect(Set(object.keys) == ["schema_version", "kind", "exit_status", "output_truncated", "launch_failed",
                                     "host_milliseconds", "session_report_available", "session"])
        #expect(object["schema_version"] as? Int == 1)
        #expect(object["kind"] as? String == "program_run_diagnostic")
        #expect(object["exit_status"] as? Int == 125)
        #expect(object["guest_exit_status"] == nil)
        #expect(object["output_truncated"] as? Bool == true)
        #expect(object["launch_failed"] as? Bool == false)
        #expect(object["host_milliseconds"] as? Double == 17.25)
        #expect(object["session_report_available"] as? Bool == true)
        let session = try #require(object["session"] as? [String: Any])
        #expect(Set(session.keys) == ["schema_version", "status", "outcome_kind", "failure_phase",
                                      "message_truncated", "stages", "unsupported_capabilities"])
        #expect(session["schema_version"] as? Int == 1)
        #expect(session["status"] as? String == "failed")
        #expect(session["outcome_kind"] as? String == "known_failure")
        #expect(session["failure_phase"] as? String == "startup")
        #expect(session["message_truncated"] as? Bool == true)
        let stages = try #require(session["stages"] as? [[String: String]])
        #expect(stages.map { $0["category"] } == Self.categories.map(Optional.some))
        #expect(stages.map { $0["state"] } == Self.failureStates.map(Optional.some))
        #expect(stages.allSatisfy { Set($0.keys) == ["category", "state"] })
        #expect(session["unsupported_capabilities"] as? [String] == ["graphics_submission", "frame_presentation"])
        let exported = String(decoding: document.data, as: UTF8.self)
        for marker in ["private-title.exe", "ARG_SECRET", "ENV_SECRET", "STDIN_SECRET", "GUEST_PAYLOAD"] {
            #expect(!exported.contains(marker))
        }
    }

    @Test func unsupportedVocabularyDoesNotEnterTheExport() throws {
        var states = Self.failureStates
        states[0] = Self.privateText
        let unknownState = try json(ProgramRunDiagnosticExport(result: result(session: report(states: states))).data)
        #expect(unknownState["session_report_available"] as? Bool == false)
        #expect(unknownState["session"] == nil)

        let unknownPhase = try json(ProgramRunDiagnosticExport(result: result(session: report(phase: Self.privateText))).data)
        if let session = unknownPhase["session"] as? [String: Any] {
            #expect(session["failure_phase"] == nil)
        }
    }

    @Test func mismatchedOrRepeatedCapabilitiesDoNotEnterTheExport() throws {
        let badCapabilities = report(unsupported: ["graphics_submission", "frame_presentation", "frame_presentation"])
        let repeated = try json(ProgramRunDiagnosticExport(result: result(session: badCapabilities)).data)
        #expect(repeated["session_report_available"] as? Bool == false)
        let wrongWorker = try json(ProgramRunDiagnosticExport(result: result(exit: 124, session: report())).data)
        #expect(wrongWorker["session_report_available"] as? Bool == false)
    }

    @Test func absentEvidenceAndObservedPartialEvidenceAreDistinct() throws {
        let unavailable = try json(ProgramRunDiagnosticExport(result: result(exit: 124)).data)
        #expect(unavailable["exit_status"] as? Int == 124)
        #expect(unavailable["session_report_available"] as? Bool == false)
        #expect(unavailable["session"] == nil)

        let states = ["observed_completed", "observed_completed", "observed_completed", "observed_completed",
                      "observed_completed", "observed_incomplete", "unsupported", "unsupported", "not_observed"]
        let partial = report(status: "partial", outcome: "wall_timeout", phase: nil, workerCode: 124, states: states)
        let observed = try json(ProgramRunDiagnosticExport(result: result(exit: 124, session: partial)).data)
        #expect(observed["session_report_available"] as? Bool == true)
        let session = try #require(observed["session"] as? [String: Any])
        #expect(session["status"] as? String == "partial")
        #expect(session["outcome_kind"] as? String == "wall_timeout")
        #expect(session["failure_phase"] == nil)
        let stages = try #require(session["stages"] as? [[String: String]])
        #expect(stages.first { $0["category"] == "cpu_execution" }?["state"] == "observed_incomplete")
    }

    @Test func exportSnapshotsTheExactGuestStatusAndRemainsImmutableAcrossResults() throws {
        let states = ["observed_completed", "observed_completed", "observed_completed", "observed_completed",
                      "observed_completed", "observed_completed", "unsupported", "unsupported", "not_observed"]
        let completed = report(status: "completed", outcome: "guest_exit", phase: nil,
                               workerCode: 1, guest: 256, states: states)
        var latest = result(exit: 1, guest: 256, session: completed)
        let first = try ProgramRunDiagnosticExport(result: latest)
        let snapshot = first.data
        latest = result(exit: nil, launchError: Self.privateText, duration: .infinity)
        let second = try ProgramRunDiagnosticExport(result: latest)
        #expect(first.data == snapshot)
        let old = try json(first.data)
        #expect(old["exit_status"] as? Int == 1)
        #expect(old["guest_exit_status"] as? UInt32 == 256)
        #expect(old["session_report_available"] as? Bool == true)
        let new = try json(second.data)
        #expect(new["launch_failed"] as? Bool == true)
        #expect(new["exit_status"] == nil)
        #expect(new["guest_exit_status"] == nil)
        #expect(new["session_report_available"] as? Bool == false)
        #expect(new["host_milliseconds"] == nil)
        #expect(!String(decoding: second.data, as: UTF8.self).contains("private-title.exe"))
    }
}
