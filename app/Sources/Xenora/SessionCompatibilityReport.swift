// SPDX-License-Identifier: GPL-3.0-or-later
import CXenora
import Foundation

/// A versioned report of stages Xenora actually observed during one run.
///
/// The CLI worker emits one line of this JSON immediately before its existing
/// startup record. A missing stage is `not_observed`, not success, and a
/// capability the worker knows it does not have is `unsupported`. This decoder
/// accepts only a complete record whose worker code and guest status match the
/// separately validated startup record, so guest-written stderr cannot become
/// an application-visible compatibility report.
struct SessionCompatibilityReport: Decodable, Equatable, Sendable {
    struct Stage: Decodable, Equatable, Sendable {
        let category: String
        let state: String
        let detail: String?
    }

    struct Outcome: Decodable, Equatable, Sendable {
        let kind: String
        let guestStatus: UInt32?
        let phase: String?
        let message: String?
        let messageTruncated: Bool?
        let workerCode: Int32?
        let workerSignal: Int32?
        let exitReason: String?
        let exitStatus: UInt32?
    }

    struct Resources: Decodable, Equatable, Sendable {
        let openHandles: Int?
    }

    private static let prefix = Array("xenora-session-compat ".utf8)
    private static let categories = [
        "runtime_initialization", "image_admission", "image_mapping", "relocation",
        "import_binding", "cpu_execution", "graphics_submission", "frame_presentation",
        "session_shutdown",
    ]
    private static let states = [
        "observed_completed", "observed_incomplete", "not_observed", "unsupported",
    ]

    let schemaVersion: Int
    let kind: String
    let status: String
    let scope: String
    let source: String
    let `protocol`: String
    let application: String?
    let graphicsBackend: String?
    let stages: [Stage]
    let unsupportedCapabilities: [String]
    let outcome: Outcome
    let resources: Resources
    let interpretation: String

    /// Consume the final session record after the caller has already consumed
    /// and validated the startup record immediately following it.
    static func consumeFinalRecord(from output: inout CapturedOutput,
                                   exitStatus: Int32?,
                                   guestExitStatus: UInt32?) -> SessionCompatibilityReport? {
        guard let exitStatus, output.tail.last == 10 else { return nil }
        let trimmed = output.tail.dropLast()
        // The supervisor writes one line; guest or worker diagnostics may
        // precede it without a separating blank line.
        let line = trimmed.lastIndex(of: 10).map { trimmed.suffix(from: trimmed.index(after: $0)) }
            ?? trimmed[...]
        guard line.starts(with: prefix) else { return nil }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        guard let report = try? decoder.decode(Self.self, from: Data(line.dropFirst(prefix.count))),
              report.matches(exitStatus: exitStatus, guestExitStatus: guestExitStatus) else { return nil }
        output.removeSuffix(byteCount: line.count + 1)
        return report
    }

    private func matches(exitStatus: Int32, guestExitStatus: UInt32?) -> Bool {
        guard schemaVersion == Int(XENORA_SESSION_COMPAT_REPORT_SCHEMA_VERSION),
              kind == "session_compatibility_report", scope == "runtime_observed",
              `protocol` == "complete", outcome.workerSignal == nil,
              outcome.workerCode == exitStatus, outcome.messageTruncated != nil,
              stages.map(\.category) == Self.categories,
              stages.allSatisfy({ Self.states.contains($0.state) }),
              Set(unsupportedCapabilities).isSubset(of: Self.categories) else { return false }
        let allowedKinds: [String]
        switch status {
        case "completed": allowedKinds = ["verified", "guest_exit"]
        case "failed": allowedKinds = ["known_failure", "supervisor_error"]
        case "partial": allowedKinds = ["wall_timeout", "unknown_worker_termination"]
        default: return false
        }
        guard allowedKinds.contains(outcome.kind) else { return false }
        switch outcome.kind {
        case "verified":
            return guestExitStatus == nil && outcome.guestStatus == nil
        case "guest_exit":
            guard let guest = outcome.guestStatus, guest == guestExitStatus else { return false }
            return stages.first(where: { $0.category == "cpu_execution" })?.state == "observed_completed"
        default:
            return guestExitStatus == nil && outcome.guestStatus == nil
        }
    }

    /// A stable text rendering for the app. No host path is included.
    func summary() -> String {
        var lines = [
            "Session compatibility report (schema \(schemaVersion))",
            "Status: \(status); scope: \(scope); source: \(source); protocol: \(`protocol`).",
        ]
        if let application { lines.append("Application: \(application)") }
        if let graphicsBackend { lines.append("Graphics backend: \(graphicsBackend)") }
        var outcomeLine = "Outcome: \(outcome.kind)"
        if let phase = outcome.phase { outcomeLine += "; phase \(phase)" }
        if let message = outcome.message { outcomeLine += "; message \(message)" }
        if let status = outcome.exitStatus { outcomeLine += "; guest exit status \(status)" }
        lines.append(outcomeLine)
        lines.append("Observed stages:")
        for stage in stages {
            var line = "  - \(stage.category): \(stage.state)"
            if let detail = stage.detail { line += " (\(detail))" }
            lines.append(line)
        }
        if unsupportedCapabilities.isEmpty {
            lines.append("Explicitly unsupported capabilities: none")
        } else {
            lines.append("Explicitly unsupported capabilities: \(unsupportedCapabilities.joined(separator: ", "))")
        }
        if let handles = resources.openHandles {
            lines.append("Open runtime handles at report: \(handles)")
        }
        lines.append(interpretation)
        return lines.joined(separator: "\n")
    }
}
