// SPDX-License-Identifier: GPL-3.0-or-later

import AppKit
import CXenora
import CryptoKit
import Foundation
import ImageIO
import Observation
import UniformTypeIdentifiers

private let libraryTextLimit = 4 * 1024
private let libraryEvidenceLimit = 64

private func boundedLibraryText(_ text: String) -> String {
    text.count <= libraryTextLimit ? text : String(text.prefix(libraryTextLimit - 1)) + "…"
}

enum LibraryAvailability: String, Codable, CaseIterable, Sendable {
    case unknown
    case available
    case missing
    case unreadable
    case notRegular

    var title: String {
        switch self {
        case .unknown: "Not scanned"
        case .available: "Available"
        case .missing: "Missing"
        case .unreadable: "Unreadable"
        case .notRegular: "Not a regular file"
        }
    }
}

enum LibraryCompatibilityLevel: Int, Codable, CaseIterable, Comparable, Sendable {
    case notTested = 0
    case parsingVerified = 1
    case loadingVerified = 2
    case importBindingVerified = 3
    case guestExecutionVerified = 4
    case graphicsSubmissionVerified = 5
    case framePresentationVerified = 6
    case interactiveExecutionVerified = 7

    var title: String {
        switch self {
        case .notTested: "Not tested"
        case .parsingVerified: "Parsing verified"
        case .loadingVerified: "Loading verified"
        case .importBindingVerified: "Import binding verified"
        case .guestExecutionVerified: "Guest execution verified"
        case .graphicsSubmissionVerified: "Graphics submission verified"
        case .framePresentationVerified: "Frame presentation verified"
        case .interactiveExecutionVerified: "Interactive execution verified"
        }
    }

    var explanation: String {
        switch self {
        case .notTested:
            "No acceptable static scan or runtime-observed report has been recorded."
        case .parsingVerified:
            "Xenora parsed the image statically, or observed image admission in a session. Nothing further is implied."
        case .loadingVerified:
            "A validated session report observed image mapping and relocation complete."
        case .importBindingVerified:
            "A validated session report observed import binding complete."
        case .guestExecutionVerified:
            "A validated session report observed guest CPU execution complete."
        case .graphicsSubmissionVerified:
            "A validated session report observed graphics submission complete."
        case .framePresentationVerified:
            "A validated session report observed frame presentation complete."
        case .interactiveExecutionVerified:
            "Reserved for evidence of interactive execution. The app does not infer this level automatically."
        }
    }

    static func < (lhs: Self, rhs: Self) -> Bool { lhs.rawValue < rhs.rawValue }
}

enum LibraryViewMode: String, Codable, CaseIterable, Sendable {
    case list
    case grid

    var title: String { self == .list ? "List" : "Grid" }
}

enum LibrarySortOrder: String, Codable, CaseIterable, Sendable {
    case title
    case recentlyLaunched
    case dateAdded
    case size

    var title: String {
        switch self {
        case .title: "Title"
        case .recentlyLaunched: "Recently launched"
        case .dateAdded: "Date added"
        case .size: "Size"
        }
    }
}

enum LibraryFilter: String, CaseIterable, Sendable {
    case all
    case favorites
    case recent
    case duplicates

    var title: String {
        switch self {
        case .all: "All"
        case .favorites: "Favorites"
        case .recent: "Recent"
        case .duplicates: "Duplicates"
        }
    }
}

struct LibraryFileReference: Codable, Equatable, Sendable {
    var bookmarkData: Data?
    var usesSecurityScope: Bool
    var fallbackPath: String

    init(url: URL) {
        fallbackPath = url.path
        let scopedOptions: URL.BookmarkCreationOptions = [
            .withSecurityScope, .securityScopeAllowOnlyReadAccess, .minimalBookmark,
        ]
        if let data = try? url.bookmarkData(options: scopedOptions) {
            bookmarkData = data
            usesSecurityScope = true
        } else if let data = try? url.bookmarkData(options: [.minimalBookmark]) {
            bookmarkData = data
            usesSecurityScope = false
        } else {
            bookmarkData = try? url.bookmarkData()
            usesSecurityScope = false
        }
    }

    init(bookmarkData: Data?, usesSecurityScope: Bool, fallbackPath: String) {
        self.bookmarkData = bookmarkData
        self.usesSecurityScope = usesSecurityScope
        self.fallbackPath = fallbackPath
    }

    func resolve() -> ResolvedLibraryFile? {
        if let bookmarkData {
            var stale = false
            var options: URL.BookmarkResolutionOptions = [.withoutUI, .withoutMounting]
            if usesSecurityScope { options.insert(.withSecurityScope) }
            if let url = try? URL(
                resolvingBookmarkData: bookmarkData,
                options: options,
                relativeTo: nil,
                bookmarkDataIsStale: &stale
            ) {
                return ResolvedLibraryFile(url: url, key: Self.key(for: url), bookmarkIsStale: stale)
            }
        }
        guard !fallbackPath.isEmpty else { return nil }
        let url = URL(fileURLWithPath: fallbackPath)
        return ResolvedLibraryFile(url: url, key: Self.key(for: url), bookmarkIsStale: false)
    }

    static func key(for url: URL) -> String {
        url.resolvingSymlinksInPath()
            .standardizedFileURL
            .path
            .precomposedStringWithCanonicalMapping
            .lowercased()
    }

    func matches(_ url: URL) -> Bool {
        if let resolved = resolve() {
            return resolved.key == Self.key(for: url)
        }
        return Self.key(for: URL(fileURLWithPath: fallbackPath)) == Self.key(for: url)
    }
}

struct ResolvedLibraryFile: Equatable, Sendable {
    let url: URL
    let key: String
    let bookmarkIsStale: Bool
}

struct LibraryCompatibilityEvidence: Codable, Equatable, Sendable {
    var level: LibraryCompatibilityLevel
    var date: Date
    var source: String
    var detail: String
    /// SHA-256 of the executable content this evidence describes, when known.
    var sha256: String?
}

struct LibraryStageObservation: Codable, Equatable, Sendable {
    var category: String
    var state: String
}

struct LibraryLaunchRecord: Codable, Equatable, Sendable {
    var date: Date
    var summary: String
    /// SHA-256 from the most recent scan when this launch was recorded.
    var sha256: String?
    var workerExitStatus: Int32?
    var guestExitStatus: UInt32?
    var compatibilityLevel: LibraryCompatibilityLevel
    var stageStates: [LibraryStageObservation]
}

struct LibraryStaticInspection: Codable, Equatable, Sendable {
    var date: Date
    var status: String
    var schemaVersion: Int?
    var loaderValidation: String?
    var findingCount: Int
    var summary: String
    var limitedToHashOnly: Bool
    var imageParsed: Bool?
}

struct LibraryItemSettings: Codable, Equatable, Sendable {
    var programArguments: [String]
    var graphicsBackend: String

    init(
        programArguments: [String] = [],
        graphicsBackend: String = AuthoredPESessionBackend.reference.rawValue
    ) {
        self.programArguments = programArguments
        self.graphicsBackend = graphicsBackend
    }
}

struct LibraryArtworkReference: Codable, Equatable, Sendable {
    var fileName: String
    var sourceName: String
    var updatedAt: Date
}

struct LibraryItem: Codable, Equatable, Identifiable, Sendable {
    var id: UUID
    var displayName: String
    var usesCustomName: Bool
    var notes: String
    var executable: LibraryFileReference
    var addedAt: Date
    var updatedAt: Date
    var lastSeenAt: Date?
    var sizeBytes: UInt64?
    var sha256: String?
    var availability: LibraryAvailability
    var compatibilityLevel: LibraryCompatibilityLevel
    var compatibilityEvidence: [LibraryCompatibilityEvidence]
    var staticInspection: LibraryStaticInspection?
    var lastLaunch: LibraryLaunchRecord?
    var isFavorite: Bool
    var settings: LibraryItemSettings
    var artwork: LibraryArtworkReference?
    var scanError: String?

    init(
        id: UUID = UUID(),
        displayName: String,
        executable: LibraryFileReference,
        addedAt: Date = Date(),
        usesCustomName: Bool = false
    ) {
        self.id = id
        self.displayName = displayName
        self.usesCustomName = usesCustomName
        self.notes = ""
        self.executable = executable
        self.addedAt = addedAt
        self.updatedAt = addedAt
        self.lastSeenAt = nil
        self.sizeBytes = nil
        self.sha256 = nil
        self.availability = .unknown
        self.compatibilityLevel = .notTested
        self.compatibilityEvidence = []
        self.staticInspection = nil
        self.lastLaunch = nil
        self.isFavorite = false
        self.settings = LibraryItemSettings()
        self.artwork = nil
        self.scanError = nil
    }

    private enum CodingKeys: String, CodingKey {
        case id, displayName, usesCustomName, notes, executable, addedAt, updatedAt, lastSeenAt
        case sizeBytes, sha256, availability, compatibilityLevel, compatibilityEvidence, staticInspection
        case lastLaunch, isFavorite, settings, artwork, scanError
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        id = try container.decode(UUID.self, forKey: .id)
        displayName = try container.decode(String.self, forKey: .displayName)
        usesCustomName = try container.decodeIfPresent(Bool.self, forKey: .usesCustomName) ?? false
        notes = try container.decodeIfPresent(String.self, forKey: .notes) ?? ""
        executable = try container.decode(LibraryFileReference.self, forKey: .executable)
        addedAt = try container.decodeIfPresent(Date.self, forKey: .addedAt) ?? Date.distantPast
        updatedAt = try container.decodeIfPresent(Date.self, forKey: .updatedAt) ?? addedAt
        lastSeenAt = try container.decodeIfPresent(Date.self, forKey: .lastSeenAt)
        sizeBytes = try container.decodeIfPresent(UInt64.self, forKey: .sizeBytes)
        sha256 = try container.decodeIfPresent(String.self, forKey: .sha256)
        availability = try container.decodeIfPresent(LibraryAvailability.self, forKey: .availability) ?? .unknown
        compatibilityLevel = try container.decodeIfPresent(
            LibraryCompatibilityLevel.self, forKey: .compatibilityLevel) ?? .notTested
        compatibilityEvidence = try container.decodeIfPresent(
            [LibraryCompatibilityEvidence].self, forKey: .compatibilityEvidence) ?? []
        staticInspection = try container.decodeIfPresent(LibraryStaticInspection.self, forKey: .staticInspection)
        lastLaunch = try container.decodeIfPresent(LibraryLaunchRecord.self, forKey: .lastLaunch)
        isFavorite = try container.decodeIfPresent(Bool.self, forKey: .isFavorite) ?? false
        settings = try container.decodeIfPresent(LibraryItemSettings.self, forKey: .settings) ?? LibraryItemSettings()
        artwork = try container.decodeIfPresent(LibraryArtworkReference.self, forKey: .artwork)
        scanError = try container.decodeIfPresent(String.self, forKey: .scanError)
    }
}

struct LibraryScanFolder: Codable, Equatable, Identifiable, Sendable {
    var id: UUID
    var displayName: String
    var reference: LibraryFileReference
    var addedAt: Date
    var lastScanAt: Date?
    var lastScanFileCount: Int?
    var lastScanError: String?
    var lastScanTruncated: Bool

    init(id: UUID = UUID(), displayName: String, reference: LibraryFileReference, addedAt: Date = Date()) {
        self.id = id
        self.displayName = displayName
        self.reference = reference
        self.addedAt = addedAt
        lastScanAt = nil
        lastScanFileCount = nil
        lastScanError = nil
        lastScanTruncated = false
    }
}

struct LibraryScanLimits: Sendable {
    var maximumItems: Int
    var maximumFolders: Int
    var maximumFolderResults: Int
    var maximumDepth: Int
    var staticInspectionLimit: Int

    init(
        maximumItems: Int = 512,
        maximumFolders: Int = 64,
        maximumFolderResults: Int = 1024,
        maximumDepth: Int = 4,
        staticInspectionLimit: Int = Int(XENORA_MAX_INSPECT_BYTES)
    ) {
        self.maximumItems = maximumItems
        self.maximumFolders = maximumFolders
        self.maximumFolderResults = maximumFolderResults
        self.maximumDepth = maximumDepth
        self.staticInspectionLimit = staticInspectionLimit
    }
}

enum LibrarySchemaError: Error, Equatable {
    case unsupportedVersion(Int)
}

struct LibrarySnapshot: Codable, Sendable {
    static let currentVersion = 1

    var schemaVersion: Int
    var savedAt: Date
    var items: [LibraryItem]
    var folders: [LibraryScanFolder]
    var viewMode: LibraryViewMode
    var sortOrder: LibrarySortOrder

    init(
        savedAt: Date = Date(),
        items: [LibraryItem],
        folders: [LibraryScanFolder],
        viewMode: LibraryViewMode,
        sortOrder: LibrarySortOrder
    ) {
        schemaVersion = Self.currentVersion
        self.savedAt = savedAt
        self.items = items
        self.folders = folders
        self.viewMode = viewMode
        self.sortOrder = sortOrder
    }

    private enum CodingKeys: String, CodingKey {
        case schemaVersion, savedAt, items, folders, viewMode, sortOrder
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let version = try container.decodeIfPresent(Int.self, forKey: .schemaVersion) ?? 1
        guard version == Self.currentVersion else { throw LibrarySchemaError.unsupportedVersion(version) }
        schemaVersion = version
        savedAt = try container.decodeIfPresent(Date.self, forKey: .savedAt) ?? Date.distantPast
        items = try container.decodeIfPresent([LibraryItem].self, forKey: .items) ?? []
        folders = try container.decodeIfPresent([LibraryScanFolder].self, forKey: .folders) ?? []
        viewMode = try container.decodeIfPresent(LibraryViewMode.self, forKey: .viewMode) ?? .list
        sortOrder = try container.decodeIfPresent(LibrarySortOrder.self, forKey: .sortOrder) ?? .title
    }
}

enum LibraryStoreError: Error, Equatable {
    case invalidArtworkFileName
    case artworkTooLarge
}

actor LibraryStore {
    static let artworkByteLimit = 128 * 1024

    private let directory: URL
    private let snapshotURL: URL
    private let artworkDirectory: URL
    private var highestSaveRevision: UInt64 = 0

    init(directory: URL) {
        self.directory = directory
        snapshotURL = directory.appendingPathComponent("library.json")
        artworkDirectory = directory.appendingPathComponent("artwork", isDirectory: true)
    }

    static func defaultDirectory() -> URL {
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSTemporaryDirectory())
        return base.appendingPathComponent("local.xenora.Xenora/Library", isDirectory: true)
    }

    func load() throws -> LibrarySnapshot? {
        guard FileManager.default.fileExists(atPath: snapshotURL.path) else { return nil }
        let data = try Data(contentsOf: snapshotURL)
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        return try decoder.decode(LibrarySnapshot.self, from: data)
    }

    func save(_ snapshot: LibrarySnapshot, revision: UInt64) throws {
        guard revision > highestSaveRevision else { return }
        highestSaveRevision = revision
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        encoder.outputFormatting = [.sortedKeys]
        let data = try encoder.encode(snapshot)
        try data.write(to: snapshotURL, options: [.atomic])
    }

    func saveArtworkPNG(_ data: Data, itemID: UUID, sourceName: String) throws -> LibraryArtworkReference {
        guard data.count <= Self.artworkByteLimit else { throw LibraryStoreError.artworkTooLarge }
        try FileManager.default.createDirectory(at: artworkDirectory, withIntermediateDirectories: true)
        let fileName = "\(itemID.uuidString).png"
        try data.write(to: artworkDirectory.appendingPathComponent(fileName), options: [.atomic])
        return LibraryArtworkReference(fileName: fileName, sourceName: sourceName, updatedAt: Date())
    }

    func loadArtwork(_ reference: LibraryArtworkReference) throws -> Data {
        let url = try artworkURL(for: reference.fileName)
        let attributes = try FileManager.default.attributesOfItem(atPath: url.path)
        let size = (attributes[.size] as? NSNumber)?.intValue ?? 0
        guard size <= Self.artworkByteLimit else { throw LibraryStoreError.artworkTooLarge }
        return try Data(contentsOf: url)
    }

    func removeArtwork(fileName: String) throws {
        let url = try artworkURL(for: fileName)
        if FileManager.default.fileExists(atPath: url.path) {
            try FileManager.default.removeItem(at: url)
        }
    }

    private func artworkURL(for fileName: String) throws -> URL {
        guard fileName == fileName.replacingOccurrences(of: "/", with: ""),
              fileName == fileName.replacingOccurrences(of: "\\", with: ""),
              !fileName.isEmpty, !fileName.hasPrefix(".") else {
            throw LibraryStoreError.invalidArtworkFileName
        }
        return artworkDirectory.appendingPathComponent(fileName)
    }
}

struct LibraryScanProgress: Equatable, Sendable {
    var discoveredFiles: Int
    var scannedFiles: Int
    var currentName: String?
}

struct LibraryScannedFile: Equatable, Sendable {
    var itemID: UUID?
    var reference: LibraryFileReference
    var resolvedKey: String
    var resolvedPath: String
    var defaultDisplayName: String
    var scannedAt: Date
    var availability: LibraryAvailability
    var sizeBytes: UInt64?
    var sha256: String?
    var staticInspection: LibraryStaticInspection?
    var parsingVerified: Bool
    var scanError: String?
}

struct LibraryFolderScanResult: Equatable, Sendable {
    var folderID: UUID
    var scannedAt: Date
    var fileCount: Int
    var error: String?
    var truncated: Bool
}

struct LibraryScanOutcome: Equatable, Sendable {
    var files: [LibraryScannedFile]
    var folders: [LibraryFolderScanResult]
}

enum LibraryScanner {
    typealias ProgressHandler = @Sendable (LibraryScanProgress) async -> Void

    static func scan(
        items: [LibraryItem],
        folders: [LibraryScanFolder],
        limits: LibraryScanLimits,
        progress: ProgressHandler? = nil
    ) async throws -> LibraryScanOutcome {
        var files: [LibraryScannedFile] = []
        var folderResults: [LibraryFolderScanResult] = []
        var seenKeys: Set<String> = []
        var discovered = 0
        var scanned = 0

        for item in items {
            try Task.checkCancellation()
            discovered += 1
            let file = scanExistingItem(item, limits: limits)
            files.append(file)
            seenKeys.insert(file.resolvedKey)
            scanned += 1
            await progress?(LibraryScanProgress(
                discoveredFiles: discovered, scannedFiles: scanned, currentName: file.defaultDisplayName))
        }

        for folder in folders {
            try Task.checkCancellation()
            let scanDate = Date()
            guard let resolved = folder.reference.resolve() else {
                folderResults.append(LibraryFolderScanResult(
                    folderID: folder.id, scannedAt: scanDate, fileCount: 0,
                    error: "The folder bookmark could not be resolved.", truncated: false))
                continue
            }
            let enumeration = try enumerateExecutables(
                in: resolved.url,
                limits: limits,
                alreadyDiscovered: discovered
            )
            var folderCount = 0
            var stoppedAtLibraryLimit = false
            for url in enumeration.urls {
                try Task.checkCancellation()
                if scanned >= limits.maximumItems {
                    stoppedAtLibraryLimit = true
                    break
                }
                let key = LibraryFileReference.key(for: url)
                guard !seenKeys.contains(key) else { continue }
                seenKeys.insert(key)
                discovered += 1
                let file = scanURL(url, itemID: nil, limits: limits)
                files.append(file)
                folderCount += 1
                scanned += 1
                await progress?(LibraryScanProgress(
                    discoveredFiles: discovered, scannedFiles: scanned, currentName: file.defaultDisplayName))
            }
            folderResults.append(LibraryFolderScanResult(
                folderID: folder.id,
                scannedAt: scanDate,
                fileCount: folderCount,
                error: enumeration.error,
                truncated: enumeration.truncated || stoppedAtLibraryLimit
            ))
        }
        return LibraryScanOutcome(files: files, folders: folderResults)
    }

    private static func scanExistingItem(_ item: LibraryItem, limits: LibraryScanLimits) -> LibraryScannedFile {
        guard let resolved = item.executable.resolve() else {
            return missingFile(
                itemID: item.id,
                reference: item.executable,
                key: LibraryFileReference.key(for: URL(fileURLWithPath: item.executable.fallbackPath)),
                path: item.executable.fallbackPath,
                displayName: item.displayName,
                error: "The saved file reference could not be resolved."
            )
        }
        return scanResolved(resolved, itemID: item.id, originalReference: item.executable, limits: limits)
    }

    private static func scanURL(_ url: URL, itemID: UUID?, limits: LibraryScanLimits) -> LibraryScannedFile {
        scanResolved(
            ResolvedLibraryFile(url: url, key: LibraryFileReference.key(for: url), bookmarkIsStale: false),
            itemID: itemID,
            originalReference: nil,
            limits: limits
        )
    }

    private static func scanResolved(
        _ resolved: ResolvedLibraryFile,
        itemID: UUID?,
        originalReference: LibraryFileReference?,
        limits: LibraryScanLimits
    ) -> LibraryScannedFile {
        let url = resolved.url
        let reference = resolved.bookmarkIsStale ? LibraryFileReference(url: url) : originalReference
        let name = url.deletingPathExtension().lastPathComponent
        let scoped = url.startAccessingSecurityScopedResource()
        defer { if scoped { url.stopAccessingSecurityScopedResource() } }

        do {
            let data = try InspectionInput.read(url, limit: limits.staticInspectionLimit)
            let parsed = data.withUnsafeBytes { raw -> (inspection: LibraryStaticInspection?, sha256: String?, parsingVerified: Bool) in
                guard let bytes = raw.bindMemory(to: UInt8.self).baseAddress,
                      let json = InspectionModel.compatJSON(bytes, count: data.count),
                      let report = CompatibilityReport.parse(json) else {
                    return (nil, nil, false)
                }
                return (
                    staticInspection(report: report, limitedToHashOnly: false),
                    report.file?.sha256,
                    report.image != nil
                )
            }
            let sha = parsed.sha256 ?? SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
            let inspection = parsed.inspection
            return LibraryScannedFile(
                itemID: itemID,
                reference: reference ?? LibraryFileReference(url: url),
                resolvedKey: resolved.key,
                resolvedPath: url.path,
                defaultDisplayName: name,
                scannedAt: Date(),
                availability: .available,
                sizeBytes: UInt64(data.count),
                sha256: sha,
                staticInspection: inspection,
                parsingVerified: parsed.parsingVerified,
                scanError: nil
            )
        } catch InspectionInputError.tooLarge {
            do {
                let streamed = try streamSHA256(url)
                return LibraryScannedFile(
                    itemID: itemID,
                    reference: reference ?? LibraryFileReference(url: url),
                    resolvedKey: resolved.key,
                    resolvedPath: url.path,
                    defaultDisplayName: name,
                    scannedAt: Date(),
                    availability: .available,
                    sizeBytes: streamed.size,
                    sha256: streamed.hex,
                    staticInspection: LibraryStaticInspection(
                        date: Date(), status: "unavailable", schemaVersion: nil, loaderValidation: nil,
                        findingCount: 0,
                        summary: "The file is larger than Xenora's static inspection limit; only its size and SHA-256 were recorded.",
                        limitedToHashOnly: true,
                        imageParsed: false
                    ),
                    parsingVerified: false,
                    scanError: "Static inspection skipped because the file exceeds the bounded input limit."
                )
            } catch InspectionInputError.notRegular {
                return missingFile(
                    itemID: itemID, reference: reference ?? LibraryFileReference(url: url), key: resolved.key,
                    path: url.path, displayName: name, error: "The path is not a regular file.", availability: .notRegular
                )
            } catch {
                return missingFile(
                    itemID: itemID, reference: reference ?? LibraryFileReference(url: url), key: resolved.key,
                    path: url.path, displayName: name, error: "The file could not be read.", availability: .unreadable
                )
            }
        } catch InspectionInputError.notRegular {
            return missingFile(
                itemID: itemID, reference: reference ?? LibraryFileReference(url: url), key: resolved.key,
                path: url.path, displayName: name, error: "The path is not a regular file.", availability: .notRegular
            )
        } catch InspectionInputError.cannotRead(let code) {
            return missingFile(
                itemID: itemID,
                reference: reference ?? LibraryFileReference(url: url),
                key: resolved.key,
                path: url.path,
                displayName: name,
                error: code == ENOENT ? "The file is missing." : "The file could not be read.",
                availability: code == ENOENT ? .missing : .unreadable
            )
        } catch {
            return missingFile(
                itemID: itemID, reference: reference ?? LibraryFileReference(url: url), key: resolved.key,
                path: url.path, displayName: name, error: "The file is missing or unreadable.", availability: .missing
            )
        }
    }

    private static func missingFile(
        itemID: UUID?,
        reference: LibraryFileReference,
        key: String,
        path: String,
        displayName: String,
        error: String,
        availability: LibraryAvailability = .missing
    ) -> LibraryScannedFile {
        LibraryScannedFile(
            itemID: itemID,
            reference: reference,
            resolvedKey: key,
            resolvedPath: path,
            defaultDisplayName: displayName,
            scannedAt: Date(),
            availability: availability,
            sizeBytes: nil,
            sha256: nil,
            staticInspection: nil,
            parsingVerified: false,
            scanError: error
        )
    }

    private static func staticInspection(report: CompatibilityReport, limitedToHashOnly: Bool) -> LibraryStaticInspection {
        var lines = [
            "Status: \(report.status); loader validation: \(report.loader_validation ?? "unavailable")",
        ]
        if let imports = report.imports {
            lines.append("Ordinary imports: \(imports.ordinary.summary)")
            lines.append("Delayed imports: \(imports.delayed.summary)")
        }
        if let instructions = report.instructions {
            lines.append(
                "Static disassembly: \(instructions.decoded) decoded, "
                + "\(instructions.dbt_unsupported) unsupported by the ARM64 DBT, "
                + "\(instructions.interpreter_unsupported) unsupported by the interpreter"
            )
        }
        lines.append("Findings: \(report.findings.count)")
        return LibraryStaticInspection(
            date: Date(),
            status: report.status,
            schemaVersion: report.schema_version,
            loaderValidation: report.loader_validation,
            findingCount: report.findings.count,
            summary: boundedLibraryText(lines.joined(separator: "\n")),
            limitedToHashOnly: limitedToHashOnly,
            imageParsed: report.image != nil
        )
    }

    private static func streamSHA256(_ url: URL) throws -> (size: UInt64, hex: String) {
        try InspectionInput.withRegularFileDescriptor(url) { descriptor, size in
            var hasher = SHA256()
            var remaining = UInt64(max(size, 0))
            var buffer = [UInt8](repeating: 0, count: 1024 * 1024)
            while remaining > 0 {
                let request = min(buffer.count, Int(remaining))
                let count = buffer.withUnsafeMutableBytes {
                    Darwin.read(descriptor, $0.baseAddress, request)
                }
                if count == 0 { break }
                if count < 0 {
                    if errno == EINTR { continue }
                    throw InspectionInputError.cannotRead(errno)
                }
                buffer.withUnsafeBytes { raw in
                    hasher.update(bufferPointer: UnsafeRawBufferPointer(
                        start: raw.baseAddress, count: count))
                }
                remaining -= UInt64(count)
            }
            let digest = hasher.finalize()
            return (UInt64(max(size, 0)), digest.map { String(format: "%02x", $0) }.joined())
        }
    }

    private static func enumerateExecutables(
        in folder: URL,
        limits: LibraryScanLimits,
        alreadyDiscovered: Int
    ) throws -> (urls: [URL], error: String?, truncated: Bool) {
        let scoped = folder.startAccessingSecurityScopedResource()
        defer { if scoped { folder.stopAccessingSecurityScopedResource() } }
        var firstError: String?
        var urls: [URL] = []
        var truncated = false
        let manager = FileManager()
        guard let enumerator = manager.enumerator(
            at: folder,
            includingPropertiesForKeys: [.isRegularFileKey, .isDirectoryKey],
            options: [.skipsHiddenFiles, .skipsPackageDescendants],
            errorHandler: { _, error in
                if firstError == nil { firstError = error.localizedDescription }
                return true
            }
        ) else {
            return ([], "The folder could not be opened for scanning.", false)
        }
        while let url = enumerator.nextObject() as? URL {
            try Task.checkCancellation()
            if urls.count + alreadyDiscovered >= limits.maximumFolderResults {
                truncated = true
                break
            }
            let values = try? url.resourceValues(forKeys: [.isRegularFileKey, .isDirectoryKey])
            if values?.isDirectory == true, enumerator.level >= limits.maximumDepth {
                enumerator.skipDescendants()
                continue
            }
            guard values?.isRegularFile == true,
                  url.pathExtension.caseInsensitiveCompare("exe") == .orderedSame else { continue }
            urls.append(url)
        }
        return (urls, firstError, truncated)
    }
}

@MainActor
@Observable
final class LibraryModel {
    private(set) var items: [LibraryItem] = [] {
        didSet { rebuildDerivedState() }
    }
    private(set) var folders: [LibraryScanFolder] = []
    private(set) var visibleItems: [LibraryItem] = []
    private(set) var duplicateCounts: [UUID: Int] = [:]
    var selectedItemID: UUID?
    var searchText = "" {
        didSet { rebuildDerivedState() }
    }
    var filter: LibraryFilter = .all {
        didSet { rebuildDerivedState() }
    }
    var viewMode: LibraryViewMode = .list {
        didSet { persist() }
    }
    var sortOrder: LibrarySortOrder = .title {
        didSet {
            rebuildDerivedState()
            persist()
        }
    }
    var addingExecutables = false
    var addingFolder = false
    var choosingArtwork = false
    @ObservationIgnored private var artworkTargetID: UUID?
    @ObservationIgnored private var structureRevision: UInt64 = 0
    private(set) var loading = false
    private(set) var scanning = false
    private(set) var scanProgress = LibraryScanProgress(discoveredFiles: 0, scannedFiles: 0, currentName: nil)
    private(set) var scanError: String?
    private(set) var persistenceError: String?
    @ObservationIgnored private var persistenceLocked = false

    @ObservationIgnored private let store: LibraryStore
    @ObservationIgnored private let scanLimits: LibraryScanLimits
    @ObservationIgnored private var didLoad = false
    @ObservationIgnored private var saveRevision: UInt64 = 0
    @ObservationIgnored private var saveTask: Task<Void, Never>?
    @ObservationIgnored private var scanTask: Task<Void, Never>?
    @ObservationIgnored private var scanQueued = false

    init(
        store: LibraryStore = LibraryStore(directory: LibraryStore.defaultDirectory()),
        scanLimits: LibraryScanLimits = LibraryScanLimits(),
        autoload: Bool = true
    ) {
        self.store = store
        self.scanLimits = scanLimits
        if autoload {
            Task { await load() }
        }
    }

    func load() async {
        guard !didLoad else { return }
        didLoad = true
        loading = true
        defer { loading = false }
        do {
            if let snapshot = try await store.load() {
                items = Array(snapshot.items.prefix(scanLimits.maximumItems))
                folders = Array(snapshot.folders.prefix(scanLimits.maximumFolders))
                viewMode = snapshot.viewMode
                sortOrder = snapshot.sortOrder
                if let selectedItemID, !items.contains(where: { $0.id == selectedItemID }) {
                    self.selectedItemID = nil
                }
            }
            persistenceError = nil
        } catch {
            persistenceLocked = true
            persistenceError = "The saved library could not be read and will not be overwritten: \(error.localizedDescription)"
        }
        rebuildDerivedState()
    }

    var selectedItem: LibraryItem? {
        guard let selectedItemID else { return nil }
        return items.first { $0.id == selectedItemID }
    }

    func noteImportFailure(_ subject: String, error: Error) {
        if (error as? CocoaError)?.code == .userCancelled { return }
        scanError = "The \(subject) could not be opened: \(error.localizedDescription)"
    }

    func requestAddExecutables() { addingExecutables = true }
    func requestAddFolder() { addingFolder = true }
    func requestArtwork(for id: UUID? = nil) {
        artworkTargetID = id ?? selectedItemID
        choosingArtwork = true
    }

    @discardableResult
    func addExecutable(_ url: URL) -> UUID? {
        guard url.pathExtension.caseInsensitiveCompare("exe") == .orderedSame else {
            scanError = "Only files with the .exe extension can be added to the library."
            return nil
        }
        guard items.count < scanLimits.maximumItems else {
            scanError = "The library is full (\(scanLimits.maximumItems) items)."
            return nil
        }
        let key = LibraryFileReference.key(for: url)
        if let existing = items.first(where: { referenceKey($0.executable) == key }) {
            selectedItemID = existing.id
            return existing.id
        }
        let item = LibraryItem(
            displayName: url.deletingPathExtension().lastPathComponent,
            executable: LibraryFileReference(url: url)
        )
        structureRevision &+= 1
        items.append(item)
        selectedItemID = item.id
        scanError = nil
        persist()
        scanNow()
        return item.id
    }

    func addExecutables(_ urls: [URL]) {
        scanTask?.cancel()
        scanQueued = false
        for url in urls where items.count < scanLimits.maximumItems {
            guard url.pathExtension.caseInsensitiveCompare("exe") == .orderedSame else { continue }
            let key = LibraryFileReference.key(for: url)
            guard !items.contains(where: { referenceKey($0.executable) == key }) else { continue }
            let item = LibraryItem(
                displayName: url.deletingPathExtension().lastPathComponent,
                executable: LibraryFileReference(url: url)
            )
            structureRevision &+= 1
            items.append(item)
            selectedItemID = item.id
        }
        persist()
        scanNow()
    }

    @discardableResult
    func addFolder(_ url: URL) -> UUID? {
        guard folders.count < scanLimits.maximumFolders else {
            scanError = "The scan-folder limit is \(scanLimits.maximumFolders)."
            return nil
        }
        let key = LibraryFileReference.key(for: url)
        if let existing = folders.first(where: { referenceKey($0.reference) == key }) {
            scanNow()
            return existing.id
        }
        let folder = LibraryScanFolder(
            displayName: url.lastPathComponent,
            reference: LibraryFileReference(url: url)
        )
        structureRevision &+= 1
        folders.append(folder)
        scanError = nil
        persist()
        scanNow()
        return folder.id
    }

    func removeFolder(_ id: UUID) {
        guard folders.contains(where: { $0.id == id }) else { return }
        structureRevision &+= 1
        folders.removeAll { $0.id == id }
        persist()
    }

    func removeItem(_ id: UUID) {
        guard let index = items.firstIndex(where: { $0.id == id }) else { return }
        let artwork = items[index].artwork
        structureRevision &+= 1
        items.remove(at: index)
        if selectedItemID == id { selectedItemID = nil }
        if let artwork {
            Task { try? await store.removeArtwork(fileName: artwork.fileName) }
        }
        persist()
    }

    func toggleFavorite(_ id: UUID) {
        mutateItem(id) { $0.isFavorite.toggle() }
    }

    func renameItem(_ id: UUID, to name: String) {
        mutateItem(id) {
            $0.displayName = name
            $0.usesCustomName = !name.isEmpty
        }
    }

    func setNotes(_ notes: String, for id: UUID) {
        mutateItem(id) { $0.notes = notes }
    }

    func setProgramArguments(_ arguments: [String], for id: UUID) {
        mutateItem(id) { $0.settings.programArguments = arguments }
    }

    func setGraphicsBackend(_ backend: AuthoredPESessionBackend, for id: UUID) {
        mutateItem(id) { $0.settings.graphicsBackend = backend.rawValue }
    }

    func select(_ id: UUID?) {
        selectedItemID = id
    }

    func resolvedURL(for id: UUID) -> URL? {
        items.first { $0.id == id }?.executable.resolve()?.url
    }

    func prepareRun(_ id: UUID, in programRun: ProgramRunModel) -> URL? {
        guard let item = items.first(where: { $0.id == id }), let url = item.executable.resolve()?.url else { return nil }
        programRun.arguments = item.settings.programArguments.map { value in
            var argument = ProgramArgument()
            argument.value = value
            return argument
        }
        if let backend = AuthoredPESessionBackend(rawValue: item.settings.graphicsBackend) {
            programRun.graphicsBackend = backend
        }
        return url
    }

    func inspect(_ id: UUID, using inspection: InspectionModel) {
        guard let url = resolvedURL(for: id) else {
            scanError = "The selected executable cannot be found."
            return
        }
        inspection.inspect(url)
    }

    func scanNow() {
        guard scanTask == nil else {
            scanQueued = true
            return
        }
        scanQueued = false
        scanError = nil
        scanning = true
        scanProgress = LibraryScanProgress(discoveredFiles: 0, scannedFiles: 0, currentName: nil)
        let scanItems = items
        let scanFolders = folders
        let limits = scanLimits
        let expectedStructureRevision = structureRevision
        let progress: LibraryScanner.ProgressHandler = { [weak self] update in
            guard let self else { return }
            await self.scanProgress(update)
        }
        scanTask = Task {
            do {
                let outcome = try await Task.detached(priority: .userInitiated) {
                    try await LibraryScanner.scan(items: scanItems, folders: scanFolders, limits: limits, progress: progress)
                }.value
                if structureRevision == expectedStructureRevision {
                    applyScan(outcome)
                }
            } catch is CancellationError {
                scanError = nil
            } catch {
                scanError = "The library scan failed: \(error.localizedDescription)"
            }
            scanning = false
            scanTask = nil
            scanProgress = LibraryScanProgress(discoveredFiles: 0, scannedFiles: 0, currentName: nil)
            if scanQueued { scanNow() }
        }
    }

    func cancelScan() {
        scanTask?.cancel()
        scanQueued = false
    }

    func waitForScanToFinish() async {
        while scanning || scanTask != nil {
            try? await Task.sleep(for: .milliseconds(5))
        }
    }

    func waitForSaveToFinish() async {
        while saveTask != nil {
            try? await Task.sleep(for: .milliseconds(5))
        }
    }

    func recordLaunch(for url: URL, result: ProgramRunResult) {
        guard let index = items.firstIndex(where: { $0.executable.matches(url) }) else { return }
        var item = items[index]
        let contentHash = item.sha256
        let level = compatibilityLevel(from: result.sessionCompatibility) ?? .notTested
        item.lastLaunch = LibraryLaunchRecord(
            date: Date(),
            summary: result.summary,
            sha256: contentHash,
            workerExitStatus: result.exitStatus,
            guestExitStatus: result.guestExitStatus,
            compatibilityLevel: level,
            stageStates: result.sessionCompatibility?.stages.map {
                LibraryStageObservation(category: $0.category, state: $0.state)
            } ?? []
        )
        if level > item.compatibilityLevel {
            item.compatibilityLevel = level
            appendEvidence(LibraryCompatibilityEvidence(
                level: level,
                date: Date(),
                source: "runtime-observed session",
                detail: boundedLibraryText(sessionEvidenceDetail(result.sessionCompatibility)),
                sha256: contentHash
            ), to: &item)
        }
        item.updatedAt = Date()
        items[index] = item
        persist()
    }

    func importArtworkFinished(_ result: Result<URL, Error>) {
        switch result {
        case .success(let url):
            guard let artworkTargetID else { return }
            setArtwork(url, for: artworkTargetID)
        case .failure(let error):
            if let cocoa = error as? CocoaError, cocoa.code == .userCancelled { return }
            scanError = "The artwork could not be opened: \(error.localizedDescription)"
        }
    }

    func setArtwork(_ url: URL, for id: UUID) {
        Task {
            do {
                let png = try await Task.detached(priority: .userInitiated) {
                    let scoped = url.startAccessingSecurityScopedResource()
                    defer { if scoped { url.stopAccessingSecurityScopedResource() } }
                    let attributes = try FileManager.default.attributesOfItem(atPath: url.path)
                    let size = (attributes[.size] as? NSNumber)?.intValue ?? 0
                    guard size <= LibraryArtworkThumbnail.maximumSourceBytes else { throw LibraryArtworkError.cannotEncode }
                    let source = try Data(contentsOf: url)
                    return try LibraryArtworkThumbnail.pngData(from: source)
                }.value
                let reference = try await store.saveArtworkPNG(png, itemID: id, sourceName: url.lastPathComponent)
                let previous = items.first { $0.id == id }?.artwork
                mutateItem(id) { $0.artwork = reference }
                if let previous, previous.fileName != reference.fileName {
                    try? await store.removeArtwork(fileName: previous.fileName)
                }
                scanError = nil
            } catch {
                scanError = "The artwork could not be prepared: \(error.localizedDescription)"
            }
        }
    }

    func clearArtwork(for id: UUID) {
        guard let artwork = items.first(where: { $0.id == id })?.artwork else { return }
        mutateItem(id) { $0.artwork = nil }
        Task { try? await store.removeArtwork(fileName: artwork.fileName) }
    }

    func artworkData(for id: UUID) async -> Data? {
        guard let reference = items.first(where: { $0.id == id })?.artwork else { return nil }
        return try? await store.loadArtwork(reference)
    }

    private func scanProgress(_ update: LibraryScanProgress) {
        scanProgress = update
    }

    private func mutateItem(_ id: UUID, _ mutate: (inout LibraryItem) -> Void) {
        guard let index = items.firstIndex(where: { $0.id == id }) else { return }
        var item = items[index]
        mutate(&item)
        item.updatedAt = Date()
        items[index] = item
        persist()
    }

    private func applyScan(_ outcome: LibraryScanOutcome) {
        var updated = items
        var keyToIndex: [String: Int] = [:]
        for (index, item) in updated.enumerated() {
            keyToIndex[referenceKey(item.executable)] = index
        }

        for file in outcome.files {
            let index = file.itemID.flatMap { id in updated.firstIndex(where: { $0.id == id }) }
                ?? keyToIndex[file.resolvedKey]
            if let index {
                var item = updated[index]
                item.executable = file.reference
                if !item.usesCustomName { item.displayName = file.defaultDisplayName }
                item.lastSeenAt = file.scannedAt
                item.sizeBytes = file.sizeBytes
                item.sha256 = file.sha256
                item.availability = file.availability
                item.staticInspection = file.staticInspection
                item.scanError = file.scanError
                item.compatibilityLevel = compatibilityLevel(
                    fromEvidence: item.compatibilityEvidence, contentHash: file.sha256)
                if file.parsingVerified {
                    promote(&item, to: .parsingVerified, source: "static scan", detail: parsingDetail(file), sha256: file.sha256)
                }
                item.updatedAt = Date()
                updated[index] = item
            } else if updated.count < scanLimits.maximumItems {
                var item = LibraryItem(
                    displayName: file.defaultDisplayName,
                    executable: file.reference,
                    addedAt: file.scannedAt
                )
                item.lastSeenAt = file.scannedAt
                item.sizeBytes = file.sizeBytes
                item.sha256 = file.sha256
                item.availability = file.availability
                item.staticInspection = file.staticInspection
                item.scanError = file.scanError
                item.compatibilityLevel = compatibilityLevel(
                    fromEvidence: item.compatibilityEvidence, contentHash: file.sha256)
                if file.parsingVerified {
                    promote(&item, to: .parsingVerified, source: "static scan", detail: parsingDetail(file), sha256: file.sha256)
                }
                updated.append(item)
                keyToIndex[file.resolvedKey] = updated.count - 1
            }
        }

        for result in outcome.folders {
            guard let index = folders.firstIndex(where: { $0.id == result.folderID }) else { continue }
            folders[index].lastScanAt = result.scannedAt
            folders[index].lastScanFileCount = result.fileCount
            folders[index].lastScanError = result.error
            folders[index].lastScanTruncated = result.truncated
        }
        items = updated
        persist()
    }

    private func parsingDetail(_ file: LibraryScannedFile) -> String {
        guard let inspection = file.staticInspection else { return "The static compatibility report was accepted." }
        return boundedLibraryText(inspection.summary)
    }

    private func compatibilityLevel(
        fromEvidence evidence: [LibraryCompatibilityEvidence],
        contentHash: String?
    ) -> LibraryCompatibilityLevel {
        evidence.reduce(LibraryCompatibilityLevel.notTested) { highest, entry in
            guard entry.sha256 == contentHash, contentHash != nil else { return highest }
            return entry.level > highest ? entry.level : highest
        }
    }

    private func appendEvidence(_ entry: LibraryCompatibilityEvidence, to item: inout LibraryItem) {
        item.compatibilityEvidence.append(entry)
        if item.compatibilityEvidence.count > libraryEvidenceLimit {
            item.compatibilityEvidence.removeFirst(item.compatibilityEvidence.count - libraryEvidenceLimit)
        }
    }

    private func promote(
        _ item: inout LibraryItem,
        to level: LibraryCompatibilityLevel,
        source: String,
        detail: String,
        sha256: String?
    ) {
        guard level > item.compatibilityLevel else { return }
        item.compatibilityLevel = level
        appendEvidence(LibraryCompatibilityEvidence(
            level: level,
            date: Date(),
            source: source,
            detail: boundedLibraryText(detail),
            sha256: sha256
        ), to: &item)
    }

    private func compatibilityLevel(from report: SessionCompatibilityReport?) -> LibraryCompatibilityLevel? {
        guard let report else { return nil }
        func completed(_ category: String) -> Bool {
            report.stages.contains { $0.category == category && $0.state == "observed_completed" }
        }
        guard completed("image_admission") else { return nil }
        guard completed("image_mapping"), completed("relocation") else { return .parsingVerified }
        guard completed("import_binding") else { return .loadingVerified }
        guard completed("cpu_execution") else { return .importBindingVerified }
        guard completed("graphics_submission") else { return .guestExecutionVerified }
        guard completed("frame_presentation") else { return .graphicsSubmissionVerified }
        return .framePresentationVerified
    }

    private func sessionEvidenceDetail(_ report: SessionCompatibilityReport?) -> String {
        guard let report else { return "The run produced no validated session compatibility report." }
        let completed = report.stages.filter { $0.state == "observed_completed" }.map(\.category)
        return "Outcome: \(report.outcome.kind); completed stages: \(completed.joined(separator: ", "))"
    }

    private func referenceKey(_ reference: LibraryFileReference) -> String {
        reference.resolve()?.key ?? LibraryFileReference.key(for: URL(fileURLWithPath: reference.fallbackPath))
    }

    private func rebuildDerivedState() {
        let hashes = Dictionary(grouping: items.compactMap { item -> (String, UUID)? in
            guard let sha256 = item.sha256 else { return nil }
            return (sha256, item.id)
        }, by: \.0)
        var counts: [UUID: Int] = [:]
        for group in hashes.values where group.count > 1 {
            for entry in group { counts[entry.1] = group.count }
        }
        duplicateCounts = counts

        let filtered = items.filter { item in
            switch filter {
            case .all: true
            case .favorites: item.isFavorite
            case .recent: item.lastLaunch != nil
            case .duplicates: counts[item.id] != nil
            }
        }.filter { item in
            let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !query.isEmpty else { return true }
            return item.displayName.localizedCaseInsensitiveContains(query)
                || item.executable.fallbackPath.localizedCaseInsensitiveContains(query)
                || (item.sha256?.localizedCaseInsensitiveContains(query) ?? false)
        }
        visibleItems = filtered.sorted { lhs, rhs in
            switch sortOrder {
            case .title:
                let order = lhs.displayName.localizedCaseInsensitiveCompare(rhs.displayName)
                return order != .orderedSame
                    ? order == .orderedAscending
                    : lhs.id.uuidString < rhs.id.uuidString
            case .recentlyLaunched:
                return (lhs.lastLaunch?.date ?? .distantPast) != (rhs.lastLaunch?.date ?? .distantPast)
                    ? (lhs.lastLaunch?.date ?? .distantPast) > (rhs.lastLaunch?.date ?? .distantPast)
                    : lhs.displayName.localizedCaseInsensitiveCompare(rhs.displayName) == .orderedAscending
            case .dateAdded:
                return lhs.addedAt != rhs.addedAt
                    ? lhs.addedAt > rhs.addedAt
                    : lhs.displayName.localizedCaseInsensitiveCompare(rhs.displayName) == .orderedAscending
            case .size:
                return (lhs.sizeBytes ?? 0) != (rhs.sizeBytes ?? 0)
                    ? (lhs.sizeBytes ?? 0) > (rhs.sizeBytes ?? 0)
                    : lhs.displayName.localizedCaseInsensitiveCompare(rhs.displayName) == .orderedAscending
            }
        }
    }

    private func makeSnapshot() -> LibrarySnapshot {
        LibrarySnapshot(items: items, folders: folders, viewMode: viewMode, sortOrder: sortOrder)
    }

    private func persist() {
        guard !persistenceLocked else { return }
        saveRevision &+= 1
        guard saveTask == nil else { return }
        saveTask = Task {
            while true {
                let revision = saveRevision
                let snapshot = makeSnapshot()
                do {
                    try await store.save(snapshot, revision: revision)
                    persistenceError = nil
                } catch {
                    persistenceError = "The library could not be saved: \(error.localizedDescription)"
                }
                if revision == saveRevision { break }
            }
            saveTask = nil
        }
    }
}

enum LibraryArtworkError: Error {
    case notAnImage
    case cannotEncode
}

enum LibraryArtworkThumbnail {
    static let maximumPixelSize = 192
    static let maximumSourceBytes = 32 * 1024 * 1024

    static func pngData(from source: Data) throws -> Data {
        guard source.count <= maximumSourceBytes,
              let imageSource = CGImageSourceCreateWithData(source as CFData, [
                kCGImageSourceShouldCache: false,
              ] as CFDictionary) else { throw LibraryArtworkError.notAnImage }
        let thumbnailOptions = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceShouldCacheImmediately: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: maximumPixelSize,
        ] as CFDictionary
        guard let image = CGImageSourceCreateThumbnailAtIndex(imageSource, 0, thumbnailOptions) else {
            throw LibraryArtworkError.notAnImage
        }
        let output = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(
            output as CFMutableData, UTType.png.identifier as CFString, 1, nil
        ) else { throw LibraryArtworkError.cannotEncode }
        CGImageDestinationAddImage(destination, image, nil)
        guard CGImageDestinationFinalize(destination) else { throw LibraryArtworkError.cannotEncode }
        let png = output as Data
        guard png.count <= LibraryStore.artworkByteLimit else { throw LibraryArtworkError.cannotEncode }
        return png
    }
}
