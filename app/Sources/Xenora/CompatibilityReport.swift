// SPDX-License-Identifier: GPL-3.0-or-later
import CXenora
import Foundation

/// The additive, versioned JSON contract shared by the CLI and the app.
///
/// This decoder never executes a file. Every finding is a static potential
/// blocker from Xenora's read-only probe, not an observed runtime failure.
struct CompatibilityReport: Decodable, Sendable {
    struct FileInfo: Decodable, Sendable {
        let size_bytes: Int
        let sha256: String
    }

    struct Image: Decodable, Sendable {
        let machine: UInt64
        let image_base: String
        let entry_rva: String
        let size_of_image: String
    }

    struct Section: Decodable, Sendable {
        let name: String
        let rva: String
        let read: Bool
        let write: Bool
        let execute: Bool
    }

    struct ImportCounts: Decodable, Sendable {
        let total: Int
        let by_name: Int
        let by_ordinal: Int
        let implemented: Int
        let partial: Int
        let stub: Int
        let missing: Int
        let unsupported: Int

        var summary: String {
            "\(total) slots (\(by_name) named, \(by_ordinal) by ordinal); "
            + "\(implemented) implemented, \(partial) partial, \(stub) stub, "
            + "\(missing) missing, \(unsupported) unsupported"
        }
    }

    struct Imports: Decodable, Sendable {
        let ordinary: ImportCounts
        let delayed: ImportCounts
        let ordinary_table_truncated: Bool
        let delay_table_truncated: Bool
    }

    struct Relocations: Decodable, Sendable {
        let total: Int
        let by_type: [String: Int]
    }

    struct Tls: Decodable, Sendable {
        let callback_count: Int
    }

    struct FirstUnsupported: Decodable, Sendable {
        let rva: String
        let mnemonic: String
    }

    struct Instructions: Decodable, Sendable {
        let decoded: Int
        let dbt_unsupported: Int
        let interpreter_unsupported: Int
        let first_unsupported_static: FirstUnsupported?
    }

    struct Finding: Decodable, Sendable {
        let code: String
        let severity: String
        let scope: String
        let category: String?
        let count: Int?

        var summary: String {
            if let category, let count {
                return "\(code): \(count) in \(category)"
            }
            return "\(code) (\(severity), \(scope))"
        }
    }

    let schema_version: Int
    let kind: String
    let status: String
    let scope: String
    let reason: String?
    let file: FileInfo?
    let image: Image?
    let loader_validation: String?
    let sections: [Section]?
    let imports: Imports?
    let relocations: Relocations?
    let tls: Tls?
    let instructions: Instructions?
    let findings: [Finding]
    let interpretation: String

    static func parse(_ json: String) -> CompatibilityReport? {
        guard let data = json.data(using: .utf8),
              let report = try? JSONDecoder().decode(Self.self, from: data),
              report.kind == "static_compatibility_report",
              report.schema_version == Int(XENORA_COMPAT_REPORT_SCHEMA_VERSION),
              report.scope == "static_only" else { return nil }
        return report
    }

    /// Counts and findings in the same order as the machine-readable report.
    /// No host path is included.
    func summary() -> String {
        var lines = [
            "Static compatibility report (schema \(schema_version))",
            "Status: \(status); scope: \(scope). Nothing was executed.",
        ]
        if let reason { lines.append("Reason: \(reason)") }
        if let file {
            lines.append("File: \(file.size_bytes) bytes, sha256 \(file.sha256)")
        }
        if let image {
            lines.append(
                "Image: machine 0x\(String(format: "%04x", image.machine)), "
                + "base \(image.image_base), entry \(image.entry_rva), size \(image.size_of_image)"
            )
        }
        if let loader_validation {
            lines.append("Loader validation: \(loader_validation)")
        }
        if let sections {
            lines.append("Sections: \(sections.count)")
        }
        if let imports {
            lines.append("Ordinary imports: \(imports.ordinary.summary)")
            lines.append("Delayed imports: \(imports.delayed.summary)")
            if imports.ordinary_table_truncated || imports.delay_table_truncated {
                lines.append("Import tables: truncated inventory; the totals are lower bounds.")
            }
        }
        if let relocations {
            lines.append("Relocations: \(relocations.total) entries")
        }
        if let tls {
            lines.append("TLS callbacks discovered: \(tls.callback_count)")
        }
        if let instructions {
            lines.append(
                "Static disassembly: \(instructions.decoded) decoded, "
                + "\(instructions.dbt_unsupported) unsupported by the ARM64 DBT, "
                + "\(instructions.interpreter_unsupported) unsupported by the interpreter"
            )
            if let first = instructions.first_unsupported_static {
                lines.append("First static DBT finding: RVA \(first.rva) \(first.mnemonic)")
            }
        }
        if findings.isEmpty {
            lines.append("Findings: none")
        } else {
            lines.append("Findings (static potential blockers, not runtime failures):")
            lines += findings.map { "  - \($0.summary)" }
        }
        lines.append(interpretation)
        return lines.joined(separator: "\n")
    }
}
