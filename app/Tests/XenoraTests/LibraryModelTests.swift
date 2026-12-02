// SPDX-License-Identifier: GPL-3.0-or-later

import AppKit
import Foundation
import Testing
@testable import Xenora

@MainActor
struct LibraryModelTests {
    let root = URL(fileURLWithPath: NSTemporaryDirectory())
        .appendingPathComponent("xenora-library-tests-\(UUID().uuidString)", isDirectory: true)
    static let repository = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent()
        .deletingLastPathComponent()
        .deletingLastPathComponent()
        .deletingLastPathComponent()

    init() throws {
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
    }

    private func model(limits: LibraryScanLimits = LibraryScanLimits()) -> LibraryModel {
        LibraryModel(
            store: LibraryStore(directory: root.appendingPathComponent("store-\(UUID().uuidString)", isDirectory: true)),
            scanLimits: limits,
            autoload: false
        )
    }

    private func waitForScan(_ model: LibraryModel) async throws {
        let deadline = ContinuousClock.now + .seconds(10)
        while model.scanning {
            guard ContinuousClock.now < deadline else { throw CancellationError() }
            try await Task.sleep(for: .milliseconds(5))
        }
        await model.waitForSaveToFinish()
    }

    private func fixture(named name: String = "delay-imports.exe") -> URL {
        Self.repository.appendingPathComponent("fixtures/pe/\(name)")
    }

    private func copyFixture(as name: String, in folder: URL) throws -> URL {
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let destination = folder.appendingPathComponent(name)
        try FileManager.default.copyItem(at: fixture(), to: destination)
        return destination
    }

    private func sessionReport(completed: Set<String>) -> SessionCompatibilityReport {
        let categories = [
            "runtime_initialization", "image_admission", "image_mapping", "relocation",
            "import_binding", "cpu_execution", "graphics_submission", "frame_presentation",
            "session_shutdown",
        ]
        return SessionCompatibilityReport(
            schemaVersion: 1,
            kind: "session_compatibility_report",
            status: "completed",
            scope: "runtime_observed",
            source: "test",
            protocol: "complete",
            application: "Evidence",
            graphicsBackend: "reference",
            stages: categories.map { category in
                SessionCompatibilityReport.Stage(
                    category: category,
                    state: completed.contains(category) ? "observed_completed" : "not_observed",
                    detail: nil
                )
            },
            unsupportedCapabilities: [],
            outcome: SessionCompatibilityReport.Outcome(
                kind: "guest_exit", guestStatus: 0, phase: nil, message: nil,
                messageTruncated: false, workerCode: 0, workerSignal: nil, exitReason: nil, exitStatus: 0
            ),
            resources: SessionCompatibilityReport.Resources(openHandles: 0),
            interpretation: "test"
        )
    }

    @Test func fileReferencesResolveAndMatchCaseInsensitively() throws {
        let file = try copyFixture(as: "Reference Game.exe", in: root.appendingPathComponent("refs", isDirectory: true))
        let reference = LibraryFileReference(url: file)
        let resolved = try #require(reference.resolve())
        #expect(resolved.key == LibraryFileReference.key(for: file))
        var components = URLComponents()
        components.scheme = "file"
        components.path = file.path.replacingOccurrences(of: "Reference Game.exe", with: "reference game.exe")
        if let caseChanged = components.url, FileManager.default.fileExists(atPath: caseChanged.path) {
            #expect(reference.matches(caseChanged))
        }
        #expect(reference.bookmarkData != nil)
    }

    @Test func folderScanFindsExecutablesRecordsMetadataAndDetectsDuplicateContent() async throws {
        let library = model()
        let scan = root.appendingPathComponent("scan", isDirectory: true)
        let first = try copyFixture(as: "First.exe", in: scan)
        let nested = scan.appendingPathComponent("nested/deeper", isDirectory: true)
        let second = try copyFixture(as: "Second.exe", in: nested)
        try "not an executable".write(to: scan.appendingPathComponent("notes.txt"), atomically: true, encoding: .utf8)

        #expect(library.addFolder(scan) != nil)
        try await waitForScan(library)

        #expect(library.items.count == 2)
        let names = Set(library.items.map(\.displayName))
        #expect(names == ["First", "Second"])
        #expect(library.items.allSatisfy { $0.availability == .available })
        #expect(library.items.allSatisfy { $0.sha256?.isEmpty == false })
        #expect(library.items.allSatisfy { $0.compatibilityLevel == .parsingVerified })
        #expect(library.items.allSatisfy { $0.staticInspection?.status == "accepted" })
        #expect(Set(library.items.compactMap(\.sha256)).count == 1)
        #expect(library.duplicateCounts.count == 2)
        #expect(library.duplicateCounts.values.allSatisfy { $0 == 2 })
        #expect(library.folders.first?.lastScanFileCount == 2)
        #expect(first.exists && second.exists)
    }

    @Test func manualItemsReportMissingFilesWithoutLosingUserMetadata() async throws {
        let library = model()
        let file = try copyFixture(as: "Vanishing.exe", in: root.appendingPathComponent("manual", isDirectory: true))
        let id = try #require(library.addExecutable(file))
        try await waitForScan(library)
        library.renameItem(id, to: "Custom title")
        library.setNotes("local note", for: id)
        library.toggleFavorite(id)
        try FileManager.default.removeItem(at: file)
        library.scanNow()
        try await waitForScan(library)

        let item = try #require(library.items.first)
        #expect(item.availability == .missing)
        #expect(item.displayName == "Custom title")
        #expect(item.notes == "local note")
        #expect(item.isFavorite)
        #expect(item.compatibilityLevel == .notTested, "evidence for previous content is not presented as current evidence")
        #expect(item.compatibilityEvidence.contains { $0.level == .parsingVerified && $0.sha256 != nil })
    }

    @Test func persistenceRoundTripsItemsFoldersViewStateAndPerApplicationSettings() async throws {
        let storeDirectory = root.appendingPathComponent("persistent-store", isDirectory: true)
        let first = LibraryModel(store: LibraryStore(directory: storeDirectory), autoload: false)
        let file = try copyFixture(as: "Persisted.exe", in: root.appendingPathComponent("persisted", isDirectory: true))
        let scan = root.appendingPathComponent("persisted", isDirectory: true)
        let id = try #require(first.addExecutable(file))
        _ = first.addFolder(scan)
        try await waitForScan(first)
        first.toggleFavorite(id)
        first.renameItem(id, to: "Persisted title")
        first.setProgramArguments(["one", "", "three"], for: id)
        first.setGraphicsBackend(.metal, for: id)
        first.viewMode = .grid
        first.sortOrder = .size
        await first.waitForSaveToFinish()

        let reopened = LibraryModel(store: LibraryStore(directory: storeDirectory), autoload: false)
        await reopened.load()
        let item = try #require(reopened.items.first { $0.id == id })
        #expect(item.displayName == "Persisted title")
        #expect(item.isFavorite)
        #expect(item.settings.programArguments == ["one", "", "three"])
        #expect(item.settings.graphicsBackend == "metal")
        #expect(reopened.folders.count == 1)
        #expect(reopened.viewMode == .grid)
        #expect(reopened.sortOrder == .size)
        #expect(reopened.persistenceError == nil)
    }

    @Test func runtimeObservedReportsPromoteCompatibilityOnlyToTheObservedStage() throws {
        let library = model()
        let file = try copyFixture(as: "Evidence.exe", in: root.appendingPathComponent("evidence", isDirectory: true))
        let id = try #require(library.addExecutable(file))
        let stages = [
            "runtime_initialization", "image_admission", "image_mapping", "relocation",
            "import_binding", "cpu_execution", "graphics_submission", "frame_presentation",
            "session_shutdown",
        ].map { category in
            SessionCompatibilityReport.Stage(
                category: category,
                state: category == "frame_presentation" || category == "graphics_submission" ? "not_observed" : "observed_completed",
                detail: nil
            )
        }
        let report = SessionCompatibilityReport(
            schemaVersion: 1,
            kind: "session_compatibility_report",
            status: "completed",
            scope: "runtime_observed",
            source: "test",
            protocol: "complete",
            application: "Evidence",
            graphicsBackend: "reference",
            stages: stages,
            unsupportedCapabilities: ["graphics_submission", "frame_presentation"],
            outcome: SessionCompatibilityReport.Outcome(
                kind: "guest_exit", guestStatus: 0, phase: nil, message: nil,
                messageTruncated: false, workerCode: 0, workerSignal: nil, exitReason: nil, exitStatus: 0
            ),
            resources: SessionCompatibilityReport.Resources(openHandles: 0),
            interpretation: "test"
        )
        library.recordLaunch(for: file, result: ProgramRunResult(
            exitStatus: 0, guestExitStatus: 0, standardOutput: "", standardError: "",
            truncated: false, lastStage: nil, launchError: nil, hostMilliseconds: 1,
            sessionCompatibility: report
        ))
        let item = try #require(library.items.first { $0.id == id })
        #expect(item.compatibilityLevel == .guestExecutionVerified)
        #expect(item.compatibilityLevel != .interactiveExecutionVerified)
        #expect(item.lastLaunch?.summary == "Exited with status 0.")
        #expect(item.lastLaunch?.stageStates.count == 9)
    }

    @Test func filteringSortingAndPerApplicationRunPreparationUseTheRecordedModel() throws {
        let library = model()
        let first = try copyFixture(as: "Alpha.exe", in: root.appendingPathComponent("sort", isDirectory: true))
        let second = try copyFixture(as: "Beta.exe", in: root.appendingPathComponent("sort", isDirectory: true))
        let alpha = try #require(library.addExecutable(first))
        let beta = try #require(library.addExecutable(second))
        library.toggleFavorite(beta)
        library.setProgramArguments(["--flag", "value with spaces"], for: beta)
        library.setGraphicsBackend(.metal, for: beta)

        library.filter = .favorites
        #expect(library.visibleItems.map(\.id) == [beta])
        library.filter = .all
        library.searchText = "alph"
        #expect(library.visibleItems.map(\.id) == [alpha])
        library.searchText = ""

        let run = ProgramRunModel()
        let url = try #require(library.prepareRun(beta, in: run))
        #expect(LibraryFileReference.key(for: url) == LibraryFileReference.key(for: second))
        #expect(run.arguments.map(\.value) == ["--flag", "value with spaces"])
        #expect(run.graphicsBackend == .metal)
    }




    @Test func compatibilityEvidenceIsScopedToTheScannedContentHash() async throws {
        let library = model()
        let file = try copyFixture(as: "Mutable.exe", in: root.appendingPathComponent("mutable", isDirectory: true))
        let id = try #require(library.addExecutable(file))
        try await waitForScan(library)
        #expect(library.items.first { $0.id == id }?.compatibilityLevel == .parsingVerified)

        try "replacement".write(to: file, atomically: true, encoding: .utf8)
        library.scanNow()
        try await waitForScan(library)
        var item = try #require(library.items.first { $0.id == id })
        #expect(item.compatibilityLevel == .notTested)
        #expect(item.compatibilityEvidence.contains { $0.level == .parsingVerified })

        try FileManager.default.removeItem(at: file)
        try FileManager.default.copyItem(at: fixture(), to: file)
        library.scanNow()
        try await waitForScan(library)
        item = try #require(library.items.first { $0.id == id })
        #expect(item.compatibilityLevel == .parsingVerified)
        #expect(item.sha256 == item.compatibilityEvidence.first { $0.level == .parsingVerified }?.sha256)
    }

    @Test func runtimeEvidenceCannotSkipEarlierLadderStages() throws {
        let library = model()
        let file = try copyFixture(as: "Skipped Evidence.exe", in: root.appendingPathComponent("skipped-evidence", isDirectory: true))
        let id = try #require(library.addExecutable(file))
        library.recordLaunch(for: file, result: ProgramRunResult(
            exitStatus: 0, guestExitStatus: 0, standardOutput: "", standardError: "",
            truncated: false, lastStage: nil, launchError: nil, hostMilliseconds: 1,
            sessionCompatibility: sessionReport(completed: ["runtime_initialization", "frame_presentation"])
        ))
        #expect(library.items.first { $0.id == id }?.compatibilityLevel == .notTested)

        library.recordLaunch(for: file, result: ProgramRunResult(
            exitStatus: 0, guestExitStatus: 0, standardOutput: "", standardError: "",
            truncated: false, lastStage: nil, launchError: nil, hostMilliseconds: 1,
            sessionCompatibility: sessionReport(completed: [
                "runtime_initialization", "image_admission", "image_mapping", "relocation",
                "import_binding", "cpu_execution", "graphics_submission",
            ])
        ))
        #expect(library.items.first { $0.id == id }?.compatibilityLevel == .graphicsSubmissionVerified)
    }

    @Test func aStructureChangeDuringScanDiscardsTheStaleOutcome() async throws {
        let library = model()
        let scan = root.appendingPathComponent("stale-scan", isDirectory: true)
        for index in 0..<12 {
            _ = try copyFixture(as: "Game\(index).exe", in: scan)
        }
        let folderID = try #require(library.addFolder(scan))
        library.removeFolder(folderID)
        try await waitForScan(library)
        #expect(library.items.isEmpty)
        #expect(library.folders.isEmpty)
    }

    @Test func artworkImportUsesTheItemThatOpenedThePicker() async throws {
        let library = model()
        let first = try copyFixture(as: "First Art.exe", in: root.appendingPathComponent("art-target", isDirectory: true))
        let second = try copyFixture(as: "Second Art.exe", in: root.appendingPathComponent("art-target", isDirectory: true))
        let firstID = try #require(library.addExecutable(first))
        let secondID = try #require(library.addExecutable(second))
        library.select(firstID)

        let bitmap = try #require(NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: 8, pixelsHigh: 8,
            bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
            colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
        ))
        let png = try #require(bitmap.representation(using: .png, properties: [:]))
        let source = root.appendingPathComponent("target-artwork.png")
        try png.write(to: source)
        library.requestArtwork(for: secondID)
        library.importArtworkFinished(.success(source))
        let deadline = ContinuousClock.now + .seconds(5)
        while (library.items.first { $0.id == secondID }?.artwork) == nil {
            guard ContinuousClock.now < deadline else { throw CancellationError() }
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(library.items.first { $0.id == firstID }?.artwork == nil)
        #expect(library.items.first { $0.id == secondID }?.artwork != nil)
    }

    @Test func anUnreadableSavedSchemaIsNotOverwritten() async throws {
        let storeDirectory = root.appendingPathComponent("future-schema-store", isDirectory: true)
        try FileManager.default.createDirectory(at: storeDirectory, withIntermediateDirectories: true)
        try #"{"schemaVersion":999,"items":[],"folders":[]}"#.write(
            to: storeDirectory.appendingPathComponent("library.json"), atomically: true, encoding: .utf8
        )
        let original = try Data(contentsOf: storeDirectory.appendingPathComponent("library.json"))
        let library = LibraryModel(store: LibraryStore(directory: storeDirectory), autoload: false)
        await library.load()
        #expect(library.persistenceError != nil)
        let file = try copyFixture(as: "Future.exe", in: root.appendingPathComponent("future", isDirectory: true))
        _ = library.addExecutable(file)
        await library.waitForSaveToFinish()
        #expect(try Data(contentsOf: storeDirectory.appendingPathComponent("library.json")) == original)
    }

    @Test func artworkThumbnailsAreBoundedAndPersistedSeparately() async throws {
        let width = 512
        let height = 512
        let bitmap = try #require(NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: width, pixelsHigh: height,
            bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
            colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
        ))
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: bitmap)
        NSColor.red.setFill()
        NSRect(x: 0, y: 0, width: width, height: height).fill()
        NSGraphicsContext.restoreGraphicsState()
        let png = try #require(bitmap.representation(using: .png, properties: [:]))
        let thumbnail = try LibraryArtworkThumbnail.pngData(from: png)
        #expect(thumbnail.count <= LibraryStore.artworkByteLimit)
        let image = try #require(NSImage(data: thumbnail))
        #expect(image.size.width <= 192 && image.size.height <= 192)

        let library = model()
        let file = try copyFixture(as: "Artwork.exe", in: root.appendingPathComponent("artwork", isDirectory: true))
        let id = try #require(library.addExecutable(file))
        let source = root.appendingPathComponent("artwork.png")
        try png.write(to: source)
        library.setArtwork(source, for: id)
        let deadline = ContinuousClock.now + .seconds(5)
        while library.items.first?.artwork == nil {
            guard ContinuousClock.now < deadline else { throw CancellationError() }
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(await library.artworkData(for: id) != nil)
    }
}

private extension URL {
    var exists: Bool { FileManager.default.fileExists(atPath: path) }
}
