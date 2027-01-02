// SPDX-License-Identifier: GPL-3.0-or-later

import AppKit
import SwiftUI

struct LibrarySidebarView: View {
    @Bindable var model: LibraryModel

    var body: some View {
        VStack(spacing: 0) {
            controls
            content
            LibraryScanStatusView(model: model)
        }
        .searchable(text: $model.searchText, prompt: "Search library")
        .dropDestination(for: URL.self) { urls, _ in
            let executables = urls.filter { $0.isFileURL && $0.pathExtension.caseInsensitiveCompare("exe") == .orderedSame }
            guard !executables.isEmpty else { return false }
            model.addExecutables(executables)
            return true
        }
    }

    private var controls: some View {
        VStack(spacing: 8) {
            HStack {
                Picker("View", selection: $model.viewMode) {
                    ForEach(LibraryViewMode.allCases, id: \.self) { Text($0.title).tag($0) }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                Picker("Sort", selection: $model.sortOrder) {
                    ForEach(LibrarySortOrder.allCases, id: \.self) { Text($0.title).tag($0) }
                }
                .labelsHidden()
                .frame(maxWidth: 150)
            }
            Picker("Filter", selection: $model.filter) {
                ForEach(LibraryFilter.allCases, id: \.self) { Text($0.title).tag($0) }
            }
            .pickerStyle(.segmented)
            .labelsHidden()
        }
        .padding(10)
    }

    @ViewBuilder private var content: some View {
        if model.loading {
            ProgressView("Loading library…")
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if model.visibleItems.isEmpty {
            ContentUnavailableView(
                model.items.isEmpty ? "No Applications" : "No Results",
                systemImage: "square.grid.2x2",
                description: Text(model.items.isEmpty
                    ? "Add executables or scan a folder of authorized local software or authored fixtures."
                    : "Change the search or filter.")
            )
        } else if model.viewMode == .list {
            List(selection: $model.selectedItemID) {
                ForEach(model.visibleItems) { item in
                    LibraryListRow(item: item, duplicateCount: model.duplicateCounts[item.id] ?? 0)
                        .tag(item.id)
                        .contextMenu { LibraryItemContextMenu(model: model, item: item) }
                }
            }
            .listStyle(.sidebar)
        } else {
            ScrollView {
                LazyVGrid(columns: [GridItem(.adaptive(minimum: 112, maximum: 150), spacing: 10)], spacing: 10) {
                    ForEach(model.visibleItems) { item in
                        LibraryGridCard(
                            model: model,
                            item: item,
                            selected: model.selectedItemID == item.id,
                            duplicateCount: model.duplicateCounts[item.id] ?? 0
                        )
                        .contextMenu { LibraryItemContextMenu(model: model, item: item) }
                    }
                }
                .padding(10)
            }
        }
    }
}

private struct LibraryListRow: View {
    let item: LibraryItem
    let duplicateCount: Int

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: item.isFavorite ? "star.fill" : "app")
                .foregroundStyle(item.isFavorite ? .yellow : .secondary)
                .frame(width: 18)
            VStack(alignment: .leading, spacing: 2) {
                Text(item.displayName).lineLimit(1)
                Text(rowSubtitle)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            Spacer()
            if duplicateCount > 1 {
                Image(systemName: "doc.on.doc")
                    .foregroundStyle(.orange)
                    .accessibilityLabel("Duplicate content")
            }
        }
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
        .accessibilityLabel("\(item.displayName), \(rowSubtitle)")
    }

    private var rowSubtitle: String {
        var parts = [item.compatibilityLevel.title, item.availability.title]
        if let launch = item.lastLaunch { parts.append("last run \(launch.summary)") }
        return parts.joined(separator: " · ")
    }
}

private struct LibraryGridCard: View {
    let model: LibraryModel
    let item: LibraryItem
    let selected: Bool
    let duplicateCount: Int

    var body: some View {
        Button {
            model.select(item.id)
        } label: {
            VStack(spacing: 7) {
                LibraryArtworkView(model: model, item: item)
                    .frame(width: 64, height: 64)
                Text(item.displayName)
                    .font(.callout)
                    .lineLimit(2)
                    .multilineTextAlignment(.center)
                Text(item.compatibilityLevel.title)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                HStack(spacing: 4) {
                    if item.isFavorite { Image(systemName: "star.fill").foregroundStyle(.yellow) }
                    if duplicateCount > 1 { Image(systemName: "doc.on.doc").foregroundStyle(.orange) }
                    if item.availability != .available { Image(systemName: "exclamationmark.triangle").foregroundStyle(.orange) }
                }
                .font(.caption2)
                .frame(height: 12)
            }
            .frame(maxWidth: .infinity, minHeight: 130)
            .padding(8)
            .background(selected ? Color.accentColor.opacity(0.18) : Color.clear, in: RoundedRectangle(cornerRadius: 10))
            .contentShape(RoundedRectangle(cornerRadius: 10))
        }
        .buttonStyle(.plain)
        .accessibilityLabel("\(item.displayName), \(item.compatibilityLevel.title)")
    }
}

private struct LibraryArtworkView: View {
    let model: LibraryModel
    let item: LibraryItem
    @ViewState private var data: Data?

    var body: some View {
        Group {
            if let data, let image = NSImage(data: data) {
                Image(nsImage: image)
                    .resizable()
                    .aspectRatio(contentMode: .fit)
            } else {
                Image(systemName: "app.dashed")
                    .resizable()
                    .scaledToFit()
                    .padding(12)
                    .foregroundStyle(.secondary)
            }
        }
        .background(.quaternary.opacity(0.35), in: RoundedRectangle(cornerRadius: 12))
        .accessibilityHidden(true)
        .task(id: item.artwork) {
            data = await model.artworkData(for: item.id)
        }
    }
}

private struct LibraryItemContextMenu: View {
    let model: LibraryModel
    let item: LibraryItem

    var body: some View {
        Button(item.isFavorite ? "Remove from Favorites" : "Add to Favorites") {
            model.toggleFavorite(item.id)
        }
        Button("Reveal in Finder") {
            if let url = model.resolvedURL(for: item.id) {
                NSWorkspace.shared.activateFileViewerSelecting([url])
            }
        }
        .disabled(model.resolvedURL(for: item.id) == nil)
        Divider()
        Button("Remove from Library", role: .destructive) {
            model.removeItem(item.id)
        }
    }
}

private struct LibraryScanStatusView: View {
    let model: LibraryModel

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            if model.scanning {
                HStack {
                    ProgressView().controlSize(.small)
                    Text("Scanning \(model.scanProgress.scannedFiles) of \(model.scanProgress.discoveredFiles)\(model.scanProgress.currentName.map { ": \($0)" } ?? "")")
                        .font(.caption)
                        .lineLimit(1)
                    Spacer()
                    Button("Cancel") { model.cancelScan() }.controlSize(.small)
                }
            }
            if let error = model.scanError {
                Text(error).font(.caption).foregroundStyle(.red).lineLimit(2)
            }
            if let error = model.persistenceError {
                Text(error).font(.caption).foregroundStyle(.red).lineLimit(2)
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.bar)
    }
}

struct LibraryDetailSection: View {
    let app: AppModel

    var body: some View {
        Section("Application details") {
            if let item = app.library.selectedItem {
                LibraryDetailFields(app: app, item: item)
            } else {
                Text("Select an application in the library, or add executables and scan folders from the sidebar.")
                    .foregroundStyle(.secondary)
            }
        }
    }
}

private struct LibraryDetailFields: View {
    let app: AppModel
    let item: LibraryItem

    private var model: LibraryModel { app.library }

    var body: some View {
        HStack(alignment: .top, spacing: 16) {
            LibraryArtworkView(model: model, item: item)
                .frame(width: 72, height: 72)
            VStack(alignment: .leading, spacing: 6) {
                TextField("Application name", text: Binding(
                    get: { item.displayName },
                    set: { model.renameItem(item.id, to: $0) }
                ))
                .textFieldStyle(.roundedBorder)
                HStack {
                    Label(item.compatibilityLevel.title, systemImage: compatibilitySymbol)
                        .foregroundStyle(compatibilityColor)
                    Label(item.availability.title, systemImage: item.availability == .available ? "checkmark.circle" : "exclamationmark.triangle")
                        .foregroundStyle(item.availability == .available ? Color.secondary : Color.orange)
                }
                .font(.callout)
            }
        }

        Text(item.compatibilityLevel.explanation)
            .font(.caption)
            .foregroundStyle(.secondary)

        if let duplicateCount = model.duplicateCounts[item.id], duplicateCount > 1 {
            Label("Duplicate content: \(duplicateCount) library entries have the same SHA-256.", systemImage: "doc.on.doc")
                .foregroundStyle(.orange)
        }

        Group {
            if let size = item.sizeBytes {
                LabeledContent("Size", value: Int64(size).formatted(.byteCount(style: .file)))
            }
            if let sha = item.sha256 {
                LabeledContent("SHA-256", value: sha).font(.caption).textSelection(.enabled)
            }
            if let seen = item.lastSeenAt {
                LabeledContent("Last scanned", value: seen.formatted(date: .abbreviated, time: .shortened))
            }
            LabeledContent("Added", value: item.addedAt.formatted(date: .abbreviated, time: .shortened))
            if let path = model.resolvedURL(for: item.id)?.path {
                LabeledContent("Location", value: path).textSelection(.enabled)
            }
        }

        if let launch = item.lastLaunch {
            LabeledContent("Last launch", value: launch.date.formatted(date: .abbreviated, time: .shortened))
            if launch.sha256 != item.sha256 {
                Text("This launch was recorded for different content, or content whose current identity cannot be verified.")
                    .font(.caption)
                    .foregroundStyle(.orange)
            }
            Text(launch.summary).foregroundStyle(.secondary)
            if !launch.stageStates.isEmpty {
                DisclosureGroup("Observed session stages") {
                    ForEach(launch.stageStates, id: \.category) { stage in
                        LabeledContent(stage.category.replacingOccurrences(of: "_", with: " "), value: stage.state)
                            .font(.caption)
                    }
                }
            }
        } else {
            Text("No launch has been recorded for this application.").foregroundStyle(.secondary)
        }

        if let inspection = item.staticInspection {
            DisclosureGroup("Static compatibility scan") {
                Text(inspection.summary)
                    .font(.system(.caption, design: .monospaced))
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        if let scanError = item.scanError {
            Text(scanError).foregroundStyle(.orange)
        }

        if !item.compatibilityEvidence.isEmpty {
            DisclosureGroup("Compatibility evidence") {
                ForEach(item.compatibilityEvidence.indices, id: \.self) { index in
                    let evidence = item.compatibilityEvidence[index]
                    VStack(alignment: .leading, spacing: 3) {
                        Text("\(evidence.level.title) — \(evidence.source)").bold()
                        Text(evidence.date.formatted(date: .abbreviated, time: .shortened))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        if let sha256 = evidence.sha256 {
                            Text("Content SHA-256: \(sha256.prefix(16))…")
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                        Text(evidence.detail).font(.caption)
                    }
                    .padding(.vertical, 3)
                }
            }
        }

        TextEditor(text: Binding(
            get: { item.notes },
            set: { model.setNotes($0, for: item.id) }
        ))
        .frame(minHeight: 44, maxHeight: 90)
        .overlay(alignment: .topLeading) {
            if item.notes.isEmpty {
                Text("Local notes").font(.caption).foregroundStyle(.secondary).padding(8)
            }
        }

        DisclosureGroup("Per-application settings") {
            Picker("Graphics backend", selection: Binding(
                get: { AuthoredPESessionBackend(rawValue: item.settings.graphicsBackend) ?? .reference },
                set: { model.setGraphicsBackend($0, for: item.id) }
            )) {
                Text("Reference").tag(AuthoredPESessionBackend.reference)
                Text("Metal").tag(AuthoredPESessionBackend.metal)
            }
            Text("Program arguments, one per line. Empty lines are preserved as empty arguments.")
                .font(.caption)
                .foregroundStyle(.secondary)
            TextEditor(text: Binding(
                get: { item.settings.programArguments.joined(separator: "\n") },
                set: {
                    model.setProgramArguments(
                        $0.split(separator: "\n", omittingEmptySubsequences: false).map(String.init),
                        for: item.id
                    )
                }
            ))
            .font(.system(.body, design: .monospaced))
            .frame(minHeight: 48, maxHeight: 110)
        }

        HStack {
            Button(item.isFavorite ? "Unfavorite" : "Favorite") { model.toggleFavorite(item.id) }
            Button("Inspect") { model.inspect(item.id, using: app.inspection) }
                .disabled(item.availability == .missing || item.availability == .unreadable || item.availability == .notRegular)
            Button("Run") { run(item) }
                .disabled(app.programRun.running || item.availability == .missing || item.availability == .unreadable || item.availability == .notRegular)
            Button("Rescan") { model.scanNow() }.disabled(model.scanning)
        }
        HStack {
            Button("Set Artwork…") { model.requestArtwork(for: item.id) }
            Button("Clear Artwork") { model.clearArtwork(for: item.id) }.disabled(item.artwork == nil)
            Button("Reveal in Finder") {
                if let url = model.resolvedURL(for: item.id) {
                    NSWorkspace.shared.activateFileViewerSelecting([url])
                }
            }
            .disabled(model.resolvedURL(for: item.id) == nil)
            Button("Remove", role: .destructive) { model.removeItem(item.id) }
        }
    }

    private var compatibilitySymbol: String {
        item.compatibilityLevel == .notTested ? "questionmark.circle" : "checkmark.seal"
    }

    private var compatibilityColor: Color {
        item.compatibilityLevel == .notTested ? .secondary : .green
    }

    private func run(_ item: LibraryItem) {
        guard let url = model.resolvedURL(for: item.id) else { return }
        app.inspection.inspect(url)
        _ = model.prepareRun(item.id, in: app.programRun)
        _ = app.programRun.run(url, trace: app.hud.enabled)
    }
}
