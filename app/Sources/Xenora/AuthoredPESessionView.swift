// SPDX-License-Identifier: GPL-3.0-or-later

import AppKit
import SwiftUI
import UniformTypeIdentifiers

@MainActor
struct AuthoredPESessionView: View {
    private struct Companion: Identifiable {
        let id = UUID()
        let url: URL
    }

    private enum PickerTarget {
        case executable, companions, replay, standardInput
    }

    private static let maxCompanions = 255
    let inspectionURL: URL?
    let inspectedExecutable: URL?
    let model: AuthoredPESessionModel
    @ViewState private var selectedExecutable: URL?
    @ViewState private var companions: [Companion] = []
    @ViewState private var environment: [GuestEnvironmentEntry] = []
    @ViewState private var replayInputFile: URL?
    @ViewState private var programArguments: [ProgramArgument] = []
    @ViewState private var standardInputFile: URL?
    @ViewState private var guestFilePath = ""
    @ViewState private var guestFileDestination: URL?
    @ViewState private var exportSelection: UUID?
    @ViewState private var backend: AuthoredPESessionBackend = .reference
    @ViewState private var pickerTarget: PickerTarget = .executable
    @ViewState private var pickerExecutable: URL?
    @ViewState private var picking = false
    @ViewState private var selectionError: String?
    @ViewState private var exportingResult = false
    @ViewState private var resultExportError: String?
    @ViewState private var input = ""
    @ViewState private var advSHA256 = ""
    @ViewState private var advDigests: [String] = []
    @ViewState private var advStartupFiles: [StartupFileEntry] = []
    @ViewState private var advGdkSynthetic = false
    @ViewState private var advPhaseText = ""
    @ViewState private var advStepsText = ""
    @ViewState private var advFrameProfile = false
    @ViewState private var advDeterministic = true
    @ViewState private var advRecordReplay: URL?

    private var executable: URL? { selectedExecutable ?? inspectedExecutable }

    private var active: Bool {
        switch model.phase {
        case .starting, .ready, .rendering, .replaying, .stopping: true
        case .idle, .finished, .failed, .cancelled: false
        }
    }

    private var ready: Bool {
        if case .ready = model.phase { return true }
        return false
    }

    private var acceptingInput: Bool {
        ready && model.frames < AuthoredPESessionTranscript.maxFrames
    }

    private var guestFileExportError: String? {
        guard !guestFilePath.isEmpty || guestFileDestination != nil else { return nil }
        return ProgramGuestFileExport.validationError(guestPath: guestFilePath, destination: guestFileDestination)
    }

    private var advPhaseSeconds: Int? {
        advPhaseText.isEmpty ? nil : Int(advPhaseText)
    }

    private var advMaxSteps: Int? {
        advStepsText.isEmpty ? nil : Int(advStepsText)
    }

    private var advParseError: String? {
        if !advPhaseText.isEmpty, advPhaseSeconds == nil { return "Phase seconds must be a whole number." }
        if !advStepsText.isEmpty, advMaxSteps == nil { return "Max steps must be a whole number." }
        return nil
    }

    private var configuration: AuthoredPESessionConfiguration? {
        guard let executable, guestFileExportError == nil, advParseError == nil,
              GuestEnvironmentEntry.validationError(environment) == nil else { return nil }
        return AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(url: executable),
            companions: companions.map { AuthoredPESessionImage(url: $0.url) },
            backend: backend,
            deterministicClock: advDeterministic,
            environment: environment,
            guestFileExport: guestFileDestination.map {
                ProgramGuestFileExport(guestPath: guestFilePath, destination: $0)
            },
            replayInputFile: replayInputFile,
            programArguments: programArguments.map(\.value),
            standardInputFile: standardInputFile,
            sha256: advSHA256.isEmpty ? nil : advSHA256,
            packageDigests: advDigests,
            startupFiles: advStartupFiles,
            gdkRuntimeSynthetic: advGdkSynthetic,
            phaseSeconds: advPhaseSeconds,
            maxSteps: advMaxSteps,
            frameProfile: advFrameProfile,
            recordReplayFile: advRecordReplay
        )
    }

    private var inputValue: UInt32? {
        guard !input.isEmpty, input.utf8.allSatisfy({ (48...57).contains($0) }) else { return nil }
        return UInt32(input)
    }

    var body: some View {
        Section("Authored PE Session") {
            setup
                .disabled(active)
            if let selectionError {
                Text(selectionError).foregroundStyle(.red)
            }

            HStack {
                Button(replayInputFile == nil ? "Start session" : "Start replay") { start() }
                    .disabled(active || configuration == nil)
                Button("Finish session") { model.finish() }
                    .disabled(!ready)
                Button("Cancel session", role: .cancel) { model.cancel() }
                    .disabled(!model.canCancel)
            }

            HStack {
                TextField("Frame input", text: $input, prompt: Text("0–4,294,967,295"))
                    .onSubmit { send() }
                    .disabled(!acceptingInput)
                Button("Send input") { send() }
                    .disabled(!acceptingInput || inputValue == nil)
            }

            if let launch = model.launchConfiguration {
                let root = launch.executable
                LabeledContent("Run executable") {
                    Text(verbatim: root.url.path)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .help(root.url.path)
                        .textSelection(.enabled)
                }
                LabeledContent("Run graphics backend", value: launch.backend == .metal ? "Metal" : "Reference")
                if let replay = launch.replayInputFile {
                    LabeledContent("Run replay file") {
                        Text(verbatim: replay.path)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .help(replay.path)
                            .textSelection(.enabled)
                    }
                }
                if let standardInput = launch.standardInputFile {
                    LabeledContent("Run guest standard input") {
                        Text(verbatim: standardInput.path)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .help(standardInput.path)
                            .textSelection(.enabled)
                    }
                }
                if !launch.programArguments.isEmpty {
                    LabeledContent("Run guest arguments", value: String(launch.programArguments.count))
                }
                if !launch.companions.isEmpty {
                    DisclosureGroup("Run companion DLLs (\(launch.companions.count))") {
                        ForEach(launch.companions.indices, id: \.self) { index in
                            let companion = launch.companions[index]
                            VStack(alignment: .leading, spacing: 2) {
                                Text(verbatim: companion.url.path)
                                    .lineLimit(1)
                                    .truncationMode(.middle)
                                    .help(companion.url.path)
                            }
                            .textSelection(.enabled)
                        }
                    }
                }
                Text(model.statusText)
                    .font(.callout)
                    .textSelection(.enabled)
                if model.phase == .finished, let export = launch.guestFileExport {
                    LabeledContent("Exported guest file") {
                        Text(verbatim: export.destination.path)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .help(export.destination.path)
                            .textSelection(.enabled)
                    }
                }
            }
            if let plan = model.completedReplayPlan {
                Button("Save replay plan…") { saveReplayPlan(plan) }
                    .disabled(exportingResult)
            }
            if let frame = model.frame {
                if let image = frame.image {
                    Image(decorative: image, scale: 1)
                        .resizable()
                        .interpolation(.none)
                        .aspectRatio(contentMode: .fit)
                        .frame(maxWidth: .infinity, minHeight: 96, maxHeight: 240)
                        .accessibilityLabel("Verified guest frame \(frame.index), \(frame.width) by \(frame.height) pixels")
                }
                LabeledContent("Verified frame", value: "\(frame.index) · \(frame.width) × \(frame.height)")
                LabeledContent("Frame SHA-256") {
                    Text(frame.sha256)
                        .font(.caption.monospaced())
                        .textSelection(.enabled)
                }
                Button("Save frame as PNG…") { saveFrame(frame) }
                    .disabled(exportingResult)
            }
            if let resultExportError {
                Text(resultExportError).foregroundStyle(.red)
            }
        }
        .fileImporter(isPresented: $picking, allowedContentTypes: [.item],
                      allowsMultipleSelection: pickerTarget == .companions, onCompletion: picked)
        .onChange(of: inspectionURL) {
            guard selectedExecutable == nil else { return }
            if active { model.cancel() }
            resetSelection()
        }
    }

    private func saveFrame(_ frame: AuthoredPESessionFrame) {
        let export = AuthoredPEFrameExport(frame: frame)
        saveResult(title: "Save Verified Guest Frame", type: .png, filename: "xenora-frame-\(frame.index).png",
                   failure: "Could not save the guest frame", write: export.write)
    }

    private func saveReplayPlan(_ plan: AuthoredPEReplayPlan) {
        saveResult(title: "Save Replay Plan", type: .plainText, filename: "xenora-replay.txt",
                   failure: "Could not save the replay plan", write: plan.write)
    }

    private func saveResult(title: String, type: UTType, filename: String, failure: String,
                            write: @escaping (URL) throws -> Void) {
        guard !exportingResult else { return }
        let panel = NSSavePanel()
        panel.title = title
        panel.allowedContentTypes = [type]
        panel.nameFieldStringValue = filename
        exportingResult = true
        panel.begin { response in
            defer { exportingResult = false }
            guard response == .OK, let destination = panel.url else { return }
            do {
                try write(destination)
                resultExportError = nil
            } catch {
                resultExportError = "\(failure): \(error.localizedDescription)"
            }
        }
    }

    private var setup: some View {
        Group {
            LabeledContent("Root executable") {
                HStack {
                    Text(executable?.lastPathComponent ?? "None selected")
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Button("Choose executable…") { choose(.executable) }
                }
            }
            ForEach(companions) { companion in
                HStack {
                    Text(companion.url.lastPathComponent)
                    Spacer()
                    Button("Remove") { companions.removeAll { $0.id == companion.id } }
                        .accessibilityLabel("Remove \(companion.url.lastPathComponent)")
                }
            }
            Button("Add companion DLLs…") { choose(.companions) }
                .disabled(executable == nil || companions.count >= Self.maxCompanions)
            Picker("Graphics backend", selection: $backend) {
                Text("Reference").tag(AuthoredPESessionBackend.reference)
                Text("Metal").tag(AuthoredPESessionBackend.metal)
            }
            LabeledContent("Replay input file") {
                HStack {
                    Text(replayInputFile?.lastPathComponent ?? "Manual input")
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Button("Choose replay file…") { choose(.replay) }
                    if replayInputFile != nil {
                        Button("Clear replay") { replayInputFile = nil }
                    }
                }
            }
            .disabled(executable == nil)
            startupInputEditor
                .disabled(executable == nil)
            GuestEnvironmentEditor(entries: $environment)
                .disabled(executable == nil)
            guestFileExportEditor
                .disabled(executable == nil)
            advancedEditor
                .disabled(executable == nil)
        }
    }

    private var advancedEditor: some View {
        DisclosureGroup("Advanced session options") {
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    TextField("SHA-256 pin (64 hex, optional)", text: $advSHA256)
                        .font(.system(.body, design: .monospaced))
                    Button("Use executable hash") {
                        guard let executable,
                              let hash = try? LaunchConfiguration.sha256Hex(ofFileAt: executable) else { return }
                        advSHA256 = hash
                    }
                    .disabled(executable == nil)
                }
                ForEach(companions.indices, id: \.self) { index in
                    HStack {
                        Text(companions[index].url.lastPathComponent).lineLimit(1)
                        Spacer()
                        TextField("companion SHA-256 (optional)", text: digestBinding(index))
                            .font(.system(.caption, design: .monospaced))
                            .frame(width: 280)
                    }
                }
                Toggle("Synthetic gaming runtime (--gdk-runtime synthetic)", isOn: $advGdkSynthetic)
                Toggle("Deterministic clock", isOn: $advDeterministic)
                Toggle("Frame profile", isOn: $advFrameProfile)
                TextField("Phase seconds (1...60, blank = 15)", text: $advPhaseText)
                TextField("Max steps (1...10000000, blank = 2000000)", text: $advStepsText)
                LabeledContent("Record replay to") {
                    HStack {
                        Text(advRecordReplay?.lastPathComponent ?? "Not recording").lineLimit(1)
                        Button("Choose…") { chooseRecordReplay() }
                        if advRecordReplay != nil {
                            Button("Clear") { advRecordReplay = nil }
                        }
                    }
                }
                .disabled(replayInputFile != nil)
                ForEach($advStartupFiles) { $file in
                    HStack {
                        TextField("guest path", text: $file.guestPath).frame(width: 170)
                        TextField("host path", text: $file.hostPath)
                        Button("Remove") { advStartupFiles.removeAll { $0.id == file.id } }
                            .accessibilityLabel("Remove startup file")
                    }
                }
                Button("Add startup file") { advStartupFiles.append(StartupFileEntry()) }
                if let advParseError {
                    Text(advParseError).font(.callout).foregroundStyle(.red)
                }
            }
        }
    }

    private func digestBinding(_ index: Int) -> Binding<String> {
        Binding(get: { index < advDigests.count ? advDigests[index] : "" },
                set: { value in
                    if advDigests.count <= index {
                        advDigests.append(contentsOf: repeatElement("", count: index - advDigests.count + 1))
                    }
                    advDigests[index] = value
                })
    }

    private func chooseRecordReplay() {
        let panel = NSSavePanel()
        panel.title = "Choose Replay Recording Path"
        panel.begin { response in
            guard response == .OK, let url = panel.url else { return }
            advRecordReplay = url
        }
    }

    private var startupInputEditor: some View {
        DisclosureGroup("Guest startup inputs") {
            ForEach($programArguments) { $argument in
                let id = argument.id
                let position = programArguments.firstIndex(where: { $0.id == id }) ?? 0
                HStack {
                    TextField("Argument \(position + 1)", text: $argument.value)
                        .textFieldStyle(.roundedBorder)
                    Button("Remove") {
                        programArguments.removeAll { $0.id == id }
                    }
                    .accessibilityLabel("Remove argument \(position + 1)")
                }
            }
            Button("Add argument") { programArguments.append(ProgramArgument()) }
            if !programArguments.isEmpty {
                Text("A blank row passes an empty argument.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            LabeledContent("Guest standard input") {
                HStack {
                    Text(standardInputFile?.lastPathComponent ?? "No input file")
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Button("Choose input file…") { choose(.standardInput) }
                    if standardInputFile != nil {
                        Button("Clear input file") { standardInputFile = nil }
                    }
                }
            }
        }
    }

    private var guestFileExportEditor: some View {
        VStack(alignment: .leading, spacing: 8) {
            DisclosureGroup("Guest file export") {
                VStack(alignment: .leading, spacing: 8) {
                    TextField("Guest file to export", text: $guestFilePath, prompt: Text("C:\\output.bin"))
                        .textFieldStyle(.roundedBorder)
                    LabeledContent("Export destination", value: guestFileDestination?.lastPathComponent ?? "No destination")
                    HStack {
                        Button("Choose export destination…") { chooseGuestFileDestination() }
                        if !guestFilePath.isEmpty || guestFileDestination != nil {
                            Button("Clear export") { clearGuestFileExport() }
                        }
                    }
                }
            }
            if let error = guestFileExportError {
                Text(error).font(.callout).foregroundStyle(.red)
            }
        }
    }

    private func chooseGuestFileDestination() {
        let selection = UUID()
        exportSelection = selection
        let panel = NSSavePanel()
        panel.title = "Choose Guest File Export Destination"
        panel.message = "Choose a new filename for the exported file."
        panel.delegate = GuestFileExportSaveDelegate.shared
        panel.begin { response in
            guard exportSelection == selection else { return }
            exportSelection = nil
            guard !active, response == .OK, let destination = panel.url else { return }
            guestFileDestination = destination
        }
    }

    private func clearGuestFileExport() {
        exportSelection = nil
        guestFilePath = ""
        guestFileDestination = nil
    }

    private func choose(_ target: PickerTarget) {
        pickerTarget = target
        pickerExecutable = executable
        selectionError = nil
        picking = true
    }

    private func picked(_ result: Result<[URL], Error>) {
        let launchedPickerFor = pickerExecutable
        pickerExecutable = nil
        guard !active else { return }
        if pickerTarget != .executable {
            guard let launchedPickerFor, launchedPickerFor == executable else { return }
        }
        switch result {
        case .success(let urls):
            switch pickerTarget {
            case .executable:
                guard let url = urls.first else { return }
                let sameExecutable = url == executable
                selectedExecutable = url
                if !sameExecutable { resetSelection() }
            case .companions:
                addCompanions(urls)
            case .replay:
                if let url = urls.first { replayInputFile = url }
            case .standardInput:
                if let url = urls.first { standardInputFile = url }
            }
        case .failure(let error):
            if (error as? CocoaError)?.code != .userCancelled {
                selectionError = "Could not select the file: \(error.localizedDescription)"
            }
        }
    }

    private func addCompanions(_ urls: [URL]) {
        guard let executable else { return }
        guard urls.count <= Self.maxCompanions - companions.count else {
            selectionError = "A session accepts up to \(Self.maxCompanions) companion DLLs."
            return
        }
        let reserved = "xenora-session-v1.dll"
        guard !([executable] + urls).contains(where: { $0.lastPathComponent.lowercased() == reserved }) else {
            selectionError = "\(reserved) is reserved for the session protocol."
            return
        }
        var names = Set(([executable] + companions.map(\.url)).map { $0.lastPathComponent.lowercased() })
        for url in urls {
            let name = url.lastPathComponent
            guard names.insert(name.lowercased()).inserted else {
                selectionError = "The package already contains an image named \(name)."
                return
            }
        }
        companions.append(contentsOf: urls.map { Companion(url: $0) })
    }

    private func resetSelection() {
        pickerExecutable = nil
        companions = []
        environment = []
        replayInputFile = nil
        programArguments = []
        standardInputFile = nil
        clearGuestFileExport()
        selectionError = nil
        input = ""
    }

    private func start() {
        guard !active, let configuration else { return }
        exportSelection = nil
        input = ""
        model.start(configuration)
    }

    private func send() {
        guard acceptingInput, let inputValue else { return }
        model.send(inputValue)
        input = ""
    }
}
