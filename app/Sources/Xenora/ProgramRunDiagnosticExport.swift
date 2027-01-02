// SPDX-License-Identifier: GPL-3.0-or-later

import Foundation
import SwiftUI
import UniformTypeIdentifiers

/// A local, versioned snapshot of one program-run result. Only structured
/// observations and fixed vocabulary are serialized. Free-form diagnostics,
/// names, paths and guest-supplied data are deliberately omitted.
struct ProgramRunDiagnosticExport: FileDocument {
    static let readableContentTypes: [UTType] = [.json]
    let data: Data

    private struct Snapshot: Encodable {
        let schemaVersion = 1
        let kind = "program_run_diagnostic"
        let exitStatus: Int32?
        let guestExitStatus: UInt32?
        let outputTruncated: Bool
        let launchFailed: Bool
        let hostMilliseconds: Double?
        let sessionReportAvailable: Bool
        let session: Session?

        init(result: ProgramRunResult) {
            exitStatus = result.exitStatus
            guestExitStatus = result.guestExitStatus
            outputTruncated = result.truncated
            launchFailed = result.launchError != nil
            hostMilliseconds = result.hostMilliseconds.isFinite && result.hostMilliseconds >= 0
                ? result.hostMilliseconds : nil
            session = result.sessionCompatibility.flatMap { report in
                guard report.outcome.workerCode == result.exitStatus,
                      report.outcome.guestStatus == result.guestExitStatus else { return nil }
                return Session(report)
            }
            sessionReportAvailable = session != nil
        }
    }

    private struct Session: Encodable {
        struct Stage: Encodable {
            let category: String
            let state: String
        }

        let schemaVersion: Int
        let status: String
        let outcomeKind: String
        let failurePhase: String?
        let messageTruncated: Bool
        let stages: [Stage]
        let unsupportedCapabilities: [String]

        init?(_ report: SessionCompatibilityReport) {
            guard report.hasSupportedStructure, let truncated = report.outcome.messageTruncated else { return nil }
            schemaVersion = report.schemaVersion
            status = report.status
            outcomeKind = report.outcome.kind
            failurePhase = report.outcome.phase.flatMap {
                SessionCompatibilityReport.cliFailurePhases.contains($0) ? $0 : nil
            }
            messageTruncated = truncated
            stages = report.stages.map { Stage(category: $0.category, state: $0.state) }
            unsupportedCapabilities = report.unsupportedCapabilities
        }
    }

    init(result: ProgramRunResult) throws {
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        data = try encoder.encode(Snapshot(result: result))
    }

    init(configuration: ReadConfiguration) throws {
        throw CocoaError(.fileReadUnknown)
    }

    func fileWrapper(configuration: WriteConfiguration) throws -> FileWrapper {
        FileWrapper(regularFileWithContents: data)
    }
}

@MainActor
struct ProgramRunDiagnosticExportView: View {
    @ViewState private var doctor = BundledToolModel()
    let result: ProgramRunResult?
    @ViewState private var exporting = false
    @ViewState private var document: ProgramRunDiagnosticExport?
    @ViewState private var exportError: String?

    var body: some View {
        VStack(alignment: .leading) {
            Button("Run host diagnostics") {
                doctor.runCLI(ToolCommands.doctor(json: true), timeout: 60, parseDoctorJSON: true)
            }
            .disabled(doctor.running)
            if doctor.running {
                ProgressView("Running Doctor…")
            } else if let error = doctor.launchError {
                Text(error).foregroundStyle(.red)
            } else if doctor.timedOut || doctor.truncated {
                Text("Doctor timed out or exceeded the output limit. Report incomplete.").foregroundStyle(.red)
            } else if let status = doctor.status {
                Text("Doctor exit status: \(status)")
                if let report = doctor.doctorReport {
                    DoctorReportView(report: report)
                    DisclosureGroup("Review local JSON before sharing") {
                        ScrollView {
                            Text(doctor.stdoutText).font(.caption.monospaced()).textSelection(.enabled)
                        }.frame(maxHeight: 180)
                    }
                } else {
                    Text("Doctor returned no readable report. See Tools for detailed diagnostics.")
                }
            }
            if let result {
                Button("Save diagnostic report…") {
                    exportError = nil
                    do {
                        document = try ProgramRunDiagnosticExport(result: result)
                        exporting = true
                    } catch {
                        exportError = "Could not prepare the diagnostic report: \(error.localizedDescription)"
                    }
                }
                .disabled(exporting)
                .accessibilityIdentifier("program-diagnostic-save")
                Text("Includes structured run observations. Program output and file paths are excluded.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            if let exportError {
                Text(exportError).foregroundStyle(.red)
            }
        }
        .onChange(of: result) { _, _ in exportError = nil }
        .fileExporter(
            isPresented: $exporting,
            document: document,
            contentTypes: [.json],
            defaultFilename: "xenora-run-diagnostic"
        ) { result in
            document = nil
            if case let .failure(error) = result, (error as? CocoaError)?.code != .userCancelled {
                exportError = "Could not save the diagnostic report: \(error.localizedDescription)"
            }
        } onCancellation: {
            document = nil
        }
    }
}
