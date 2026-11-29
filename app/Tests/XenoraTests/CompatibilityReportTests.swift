// SPDX-License-Identifier: GPL-3.0-or-later
import Testing

@testable import Xenora

struct CompatibilityReportTests {
    private let accepted = """
    {"schema_version":1,"kind":"static_compatibility_report","status":"accepted","scope":"static_only","file":{"size_bytes":3072,"sha256":"abc123"},"image":{"machine":34404,"image_base":"0x0000000140000000","entry_rva":"0x00001000","size_of_image":"0x00004000"},"loader_validation":"accepted","sections":[],"imports":{"ordinary":{"total":2,"by_name":1,"by_ordinal":1,"implemented":0,"partial":0,"stub":0,"missing":2,"unsupported":0},"delayed":{"total":3,"by_name":2,"by_ordinal":1,"implemented":0,"partial":0,"stub":0,"missing":3,"unsupported":0},"ordinary_table_truncated":false,"delay_table_truncated":false},"relocations":{"total":4,"by_type":{"dir64":3}},"tls":{"callback_count":0},"instructions":{"decoded":1,"dbt_supported":1,"dbt_unsupported":0,"interpreter_supported":1,"interpreter_unsupported":0,"first_unsupported_static":null},"findings":[{"code":"static_import_gap","severity":"potential_blocker","scope":"static","category":"sample","count":2}],"interpretation":"Findings are static potential blockers, not observed runtime failures."}
    """

    @Test func decodesAndPresentsTheSharedCounts() throws {
        let report = try #require(CompatibilityReport.parse(accepted))
        #expect(report.schema_version == 1)
        #expect(report.status == "accepted")
        #expect(report.imports?.ordinary.total == 2)
        #expect(report.imports?.delayed.by_ordinal == 1)
        let summary = report.summary()
        #expect(summary.contains("Ordinary imports: 2 slots (1 named, 1 by ordinal)"))
        #expect(summary.contains("Delayed imports: 3 slots (2 named, 1 by ordinal)"))
        #expect(summary.contains("static_import_gap: 2 in sample"))
        #expect(summary.contains("static potential blockers"))
    }

    @Test func rejectsForeignSchemaVersions() {
        let foreign = accepted.replacingOccurrences(of: "\"schema_version\":1", with: "\"schema_version\":2")
        #expect(CompatibilityReport.parse(foreign) == nil)
    }

    @Test func presentsMachineReadableRejection() throws {
        let rejected = """
        {"schema_version":1,"kind":"static_compatibility_report","status":"rejected","scope":"static_only","reason":"not a PE32+ image","findings":[{"code":"static_probe_rejected","severity":"blocker","scope":"static"}],"interpretation":"Findings are static potential blockers, not observed runtime failures."}
        """
        let report = try #require(CompatibilityReport.parse(rejected))
        let summary = report.summary()
        #expect(report.status == "rejected")
        #expect(summary.contains("Reason: not a PE32+ image"))
        #expect(summary.contains("static_probe_rejected"))
    }
}
