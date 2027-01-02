// SPDX-License-Identifier: GPL-3.0-or-later
//
// Diagnostics and bundled-tool surfaces. Every action runs the real bundled
// helper (xenora-cli / xenora-pe-session / xenora-session) with a typed
// argument array from ToolCommands; output is streamed, bounded, and local.
// Nothing is uploaded: reports leave the app only through an explicit save.

import AppKit
import SwiftUI
import UniformTypeIdentifiers

@MainActor
@Observable
final class BundledToolModel {
    var environmentOverrides: [String: String] = [:]
    private(set) var running = false
    private(set) var stdoutData = Data()
    private(set) var stderrData = Data()
    private(set) var status: Int32? = nil
    private(set) var truncated = false
    private(set) var timedOut = false
    private(set) var launchError: String? = nil
    private(set) var lastCommand = ""
    private(set) var doctorReport: DoctorReport? = nil

    var stdoutText: String { String(decoding: stdoutData, as: UTF8.self) }
    var stderrText: String { String(decoding: stderrData, as: UTF8.self) }

    private var runner: ToolProcessRunner?
    private var task: Task<Void, Never>?
    private var workTask: Task<ToolRunResult, Never>?

    func cancel() {
        runner?.cancel()
        workTask?.cancel()
        task?.cancel()
    }

    func appendChunk(isStderr: Bool, data: Data) {
        let limit = ToolProcessRunner.defaultLimit
        if isStderr {
            let room = limit - stderrData.count
            if room > 0 { stderrData.append(data.prefix(room)) }
            if data.count > room { truncated = true }
        } else {
            let room = limit - stdoutData.count
            if room > 0 { stdoutData.append(data.prefix(room)) }
            if data.count > room { truncated = true }
        }
    }

    func run(binary: URL?, arguments: [String], timeout: TimeInterval? = 300, parseDoctorJSON: Bool = false) {
        guard !running else { return }
        guard let binary else {
            launchError = "The bundled helper was not found next to the app."
            status = nil
            return
        }
        launchError = nil
        status = nil
        timedOut = false
        truncated = false
        doctorReport = nil
        stdoutData = Data()
        stderrData = Data()
        lastCommand = LaunchConfiguration.shellPreview(executable: binary.lastPathComponent, arguments: arguments)
        running = true
        let env = ProcessInfo.processInfo.environment.merging(environmentOverrides) { _, new in new }
        let toolRunner = ToolProcessRunner()
        runner = toolRunner
        // The blocking helper run lives on a detached task; keep its handle so
        // cancel() can reach it instead of only cancelling the UI-side waiter.
        let work = Task.detached(priority: .userInitiated) { [weak self] in
            toolRunner.run(executable: binary, arguments: arguments, environment: env,
                           timeout: timeout, onChunk: { isStderr, data in
                Task { @MainActor in self?.appendChunk(isStderr: isStderr, data: data) }
            })
        }
        workTask = work
        task = Task { [weak self] in
            let result = await work.value
            guard let self else { return }
            self.stdoutData = result.stdoutData
            self.stderrData = result.stderrData
            self.status = result.status
            self.truncated = result.truncated
            self.timedOut = result.timedOut
            self.launchError = result.launchError
            if parseDoctorJSON {
                self.doctorReport = DoctorReport.parse(result.stdoutText)
            }
            self.running = false
            self.runner = nil
            self.workTask = nil
            self.task = nil
        }
    }

    func runCLI(_ arguments: [String], timeout: TimeInterval? = 300, parseDoctorJSON: Bool = false) {
        run(binary: BundledTools.cli(), arguments: arguments, timeout: timeout, parseDoctorJSON: parseDoctorJSON)
    }
}

/// Interactive `xenora-session --interactive` child: stdin word lines in,
/// frame lines out. Owned by the Tools window while a session is live.
final class InteractiveToolProcess: @unchecked Sendable {
    private var process: Process?
    private var stdin: FileHandle?
    private let lock = NSLock()

    func start(binary: URL, arguments: [String], environment: [String: String],
               onChunk: @escaping @Sendable (Bool, Data) -> Void) -> String? {
        let p = Process()
        p.executableURL = binary
        p.arguments = arguments
        p.environment = environment
        let inPipe = Pipe(), outPipe = Pipe(), errPipe = Pipe()
        p.standardInput = inPipe
        p.standardOutput = outPipe
        p.standardError = errPipe
        for (handle, isStderr) in [(outPipe.fileHandleForReading, false), (errPipe.fileHandleForReading, true)] {
            handle.readabilityHandler = { h in
                let chunk = h.availableData
                if chunk.isEmpty { h.readabilityHandler = nil; return }
                onChunk(isStderr, chunk)
            }
        }
        do {
            try p.run()
        } catch {
            return error.localizedDescription
        }
        lock.lock(); process = p; stdin = inPipe.fileHandleForWriting; lock.unlock()
        return nil
    }

    func writeLine(_ line: String) {
        lock.lock(); let handle = stdin; lock.unlock()
        guard let data = (line + "\n").data(using: .utf8) else { return }
        try? handle?.write(contentsOf: data)
    }

    func stop() {
        lock.lock(); let handle = stdin; stdin = nil; lock.unlock()
        try? handle?.close()
        lock.lock(); let p = process; process = nil; lock.unlock()
        if let p, p.isRunning { p.terminate() }
    }

    var isRunning: Bool {
        lock.lock(); defer { lock.unlock() }; return process?.isRunning ?? false
    }
}

struct XenoraToolsWindow: View {
    static let windowID = "xenora-tools"
    @Bindable var tools: BundledToolModel

    var body: some View {
        ScrollView {
            Form {
                DoctorSection(tools: tools)
                ProfilesToolSection(tools: tools)
                SavesToolSection(tools: tools)
                PresentationProbeSection(tools: tools)
                DeveloperToolsSection(tools: tools)
                EmbeddedSessionSection(tools: tools)
                outputSection
            }
            .formStyle(.grouped)
        }
        .frame(minWidth: 640, minHeight: 520)
    }

    private var outputSection: some View {
        Section("Output") {
            if tools.running {
                HStack {
                    ProgressView().controlSize(.small)
                    Text("Running…").foregroundStyle(.secondary)
                    Spacer()
                    Button("Stop", role: .destructive) { tools.cancel() }
                }
            }
            if !tools.lastCommand.isEmpty {
                LabeledContent("Command", value: tools.lastCommand)
                    .font(.system(.caption, design: .monospaced))
                    .accessibilityIdentifier("tools-last-command")
            }
            if let launchError = tools.launchError {
                Text("Could not start: \(launchError)").foregroundStyle(.red)
            }
            if let status = tools.status {
                Text(tools.timedOut ? "Timed out (cancelled after timeout)." : "Exit status \(status).")
                    .foregroundStyle(status == 0 ? Color.primary : Color.red)
            }
            if let report = tools.doctorReport {
                DoctorReportView(report: report)
            }
            outputBlock("Standard output", tools.stdoutText)
            outputBlock("Standard error", tools.stderrText)
            if tools.truncated {
                Text("Output was truncated at the capture limit.").font(.caption).foregroundStyle(.secondary)
            }
        }
    }

    @ViewBuilder private func outputBlock(_ title: String, _ text: String) -> some View {
        if !text.isEmpty {
            Text(title).font(.caption).foregroundStyle(.secondary)
            Text(text)
                .font(.system(.caption, design: .monospaced))
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
    }
}

struct DoctorReportView: View {
    let report: DoctorReport

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Doctor summary: \(report.summary.pass) pass, \(report.summary.warn) warn, \(report.summary.fail) fail, \(report.summary.skip) skip, \(report.summary.unknown) unknown")
                .accessibilityIdentifier("doctor-summary")
            ForEach(Array(report.checks.enumerated()), id: \.offset) { _, check in
                HStack(alignment: .top, spacing: 8) {
                    Text(check.status)
                        .font(.caption.bold())
                        .foregroundStyle(color(for: check.status))
                        .frame(width: 64, alignment: .leading)
                    VStack(alignment: .leading, spacing: 1) {
                        Text("\(check.section) · \(check.name)").font(.caption)
                        if !check.detail.isEmpty {
                            Text(check.detail).font(.caption).foregroundStyle(.secondary)
                        }
                    }
                }
                .accessibilityLabel("\(check.status): \(check.section) \(check.name)")
            }
            DisclosureGroup("Facts") {
                VStack(alignment: .leading, spacing: 2) {
                    ForEach(report.facts.keys.sorted(), id: \.self) { key in
                        LabeledContent(key, value: report.facts[key]?.display ?? "")
                            .font(.caption)
                    }
                }
            }
        }
    }

    private func color(for status: String) -> Color {
        switch status {
        case "PASS": return .green
        case "FAIL": return .red
        case "WARN": return .orange
        default: return .secondary
        }
    }
}

private struct DoctorSection: View {
    @Bindable var tools: BundledToolModel
    @ViewState private var format = "json"
    @ViewState private var verbose = false
    @ViewState private var selfTest = false
    @ViewState private var pe: URL?
    @ViewState private var mgc: URL?
    @ViewState private var content: URL?
    @ViewState private var saveDir: URL?

    var body: some View {
        Section("Diagnostics — Doctor") {
            Picker("Report format", selection: $format) {
                Text("JSON (parsed)").tag("json")
                Text("Text").tag("text")
                Text("Markdown").tag("markdown")
            }
            Toggle("Verbose (development tool checks)", isOn: $verbose)
            Toggle("Run built-in self-tests", isOn: $selfTest)
            pathRow("Executable to check (--pe)", url: pe, onPick: { pe = $0 }) { pe = nil }
            pathRow("Microsoft game config (--microsoft-game-config)", url: mgc, onPick: { mgc = $0 }) { mgc = nil }
                .disabled(pe == nil)
            pathRow("Content directory (--content)", url: content, directory: true, onPick: { content = $0 }) { content = nil }
            pathRow("Save directory (--save-dir)", url: saveDir, directory: true, onPick: { saveDir = $0 }) { saveDir = nil }
            HStack {
                Button("Run Doctor") { run(output: nil) }
                    .disabled(tools.running || (mgc != nil && pe == nil))
                    .keyboardShortcut("r", modifiers: [.command, .shift])
                Button("Write report to file…") { chooseSavePanel { run(output: $0) } }
                    .disabled(tools.running)
                Button("Copy report") {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(tools.stdoutText, forType: .string)
                }
                .disabled(tools.stdoutText.isEmpty)
            }
            Text("Doctor never prints paths or usernames. Review a report before sharing it anywhere.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private func run(output: URL?) {
        tools.runCLI(ToolCommands.doctor(
            json: format == "json", markdown: format == "markdown", verbose: verbose,
            selfTest: selfTest, pe: pe, microsoftGameConfig: mgc, content: content,
            saveDir: saveDir, output: output), parseDoctorJSON: format == "json" && output == nil)
    }

    @ViewBuilder private func pathRow(_ title: String, url: URL?, directory: Bool = false,
                                      onPick: @escaping (URL) -> Void,
                                      onClear: @escaping () -> Void) -> some View {
        HStack {
            Text(title).frame(width: 280, alignment: .leading)
            Text(url?.path ?? "Not set").lineLimit(1).truncationMode(.middle)
                .foregroundStyle(.secondary)
            Spacer()
            Button("Choose…") {
                directory ? chooseDirectory(onPick) : chooseFile(onPick)
            }
            if url != nil {
                Button("Clear") { onClear() }
            }
        }
    }
}

private struct ProfilesToolSection: View {
    @Bindable var tools: BundledToolModel
    @ViewState private var action = "list"
    @ViewState private var rootText = ""
    @ViewState private var key = ""
    @ViewState private var displayName = ""
    @ViewState private var locale = ""
    @ViewState private var region = ""

    var body: some View {
        Section("Guest profiles") {
            Picker("Action", selection: $action) {
                Text("List").tag("list")
                Text("Inspect").tag("inspect")
                Text("Create").tag("create")
            }
            .pickerStyle(.segmented)
            HStack {
                TextField("Root (blank = $XENORA_PROFILE_ROOT)", text: $rootText)
                Button("Choose…") { chooseDirectory { rootText = $0.path } }
            }
            if action != "list" {
                TextField("Profile key", text: $key)
            }
            if action == "create" {
                TextField("Display name", text: $displayName)
                TextField("Locale (optional)", text: $locale)
                TextField("Region (optional)", text: $region)
            }
            Button("Run") { run() }.disabled(tools.running)
            Text("Root must be absolute when set. The environment fallback is reported by Doctor, never printed here.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private func run() {
        let root = rootText.isEmpty ? nil : URL(fileURLWithPath: rootText)
        switch action {
        case "inspect":
            tools.runCLI(ToolCommands.profilesInspect(key: key, root: root))
        case "create":
            tools.runCLI(ToolCommands.profilesCreate(
                key: key, displayName: displayName,
                locale: locale.isEmpty ? nil : locale,
                region: region.isEmpty ? nil : region, root: root))
        default:
            tools.runCLI(ToolCommands.profilesList(root: root))
        }
    }
}

private struct SavesToolSection: View {
    @Bindable var tools: BundledToolModel
    @ViewState private var action = "list"
    @ViewState private var rootText = ""
    @ViewState private var session = ""
    @ViewState private var container = ""
    @ViewState private var fileText = ""
    @ViewState private var previous = false
    @ViewState private var confirmingRestore = false

    var body: some View {
        Section("Saves") {
            Picker("Action", selection: $action) {
                Text("List").tag("list")
                Text("Inspect").tag("inspect")
                Text("Backup").tag("backup")
                Text("Restore").tag("restore")
            }
            .pickerStyle(.segmented)
            HStack {
                TextField("Root (blank = $XENORA_SAVE_ROOT)", text: $rootText)
                Button("Choose…") { chooseDirectory { rootText = $0.path } }
            }
            TextField("Session key (optional)", text: $session)
            if action != "list" {
                TextField("Container name", text: $container)
            }
            if action == "backup" || action == "restore" {
                HStack {
                    TextField("Host file", text: $fileText)
                    Button(action == "backup" ? "Choose destination…" : "Choose file…") {
                        if action == "backup" {
                            chooseSavePanel { fileText = $0.path }
                        } else {
                            chooseFile { fileText = $0.path }
                        }
                    }
                }
                if action == "backup" {
                    Toggle("Back up the previous snapshot instead", isOn: $previous)
                }
            }
            Button(action == "restore" ? "Restore…" : "Run") {
                if action == "restore" { confirmingRestore = true } else { run() }
            }
            .disabled(tools.running)
            .alert("Restore container?", isPresented: $confirmingRestore) {
                Button("Cancel", role: .cancel) {}
                Button("Restore", role: .destructive) { run() }
            } message: {
                Text("Restoring replaces the current contents of container “\(container)” with the chosen file. This cannot be undone from the app.")
            }
        }
    }

    private func run() {
        let root = rootText.isEmpty ? nil : URL(fileURLWithPath: rootText)
        let sess = session.isEmpty ? nil : session
        let file = fileText.isEmpty ? nil : URL(fileURLWithPath: fileText)
        switch action {
        case "inspect":
            tools.runCLI(ToolCommands.savesInspect(container: container, root: root, session: sess))
        case "backup":
            guard let file else { return }
            tools.runCLI(ToolCommands.savesBackup(container: container, file: file, previous: previous, root: root, session: sess))
        case "restore":
            guard let file else { return }
            tools.runCLI(ToolCommands.savesRestore(container: container, file: file, root: root, session: sess))
        default:
            tools.runCLI(ToolCommands.savesList(root: root, session: sess))
        }
    }
}

private struct PresentationProbeSection: View {
    @Bindable var tools: BundledToolModel
    @ViewState private var presentMode = "headless"
    @ViewState private var resolution = ""
    @ViewState private var widthText = ""
    @ViewState private var heightText = ""
    @ViewState private var fullscreen = false
    @ViewState private var framesText = "120"
    @ViewState private var probePE: URL?
    @ViewState private var probeReportDir: URL?

    var body: some View {
        Section("Presentation & PE probe") {
            Picker("Present mode", selection: $presentMode) {
                Text("Headless").tag("headless")
                Text("Window").tag("window")
            }
            Picker("Resolution preset", selection: $resolution) {
                Text("Default (720p) / Custom").tag("")
                Text("720p").tag("720p")
                Text("1080p").tag("1080p")
                Text("1440p").tag("1440p")
            }
            HStack {
                TextField("Width", text: $widthText)
                TextField("Height", text: $heightText)
                Toggle("Fullscreen", isOn: $fullscreen)
            }
            TextField("Frames", text: $framesText).frame(width: 160)
            Button("Run presentation") {
                tools.runCLI(ToolCommands.present(
                    mode: presentMode, resolution: resolution.isEmpty ? nil : resolution,
                    width: Int(widthText), height: Int(heightText), fullscreen: fullscreen,
                    frames: Int(framesText) ?? 120),
                    timeout: presentMode == "window" ? nil : 300)
            }
            .disabled(tools.running)
            Divider()
            HStack {
                Text("PE to probe: \(probePE?.lastPathComponent ?? "none")")
                Button("Choose…") { chooseFile { probePE = $0 } }
            }
            HStack {
                Text("Report dir: \(probeReportDir?.path ?? "diagnostics/probe")").lineLimit(1)
                Button("Choose…") { chooseDirectory { probeReportDir = $0 } }
                if let probeReportDir {
                    Button("Reveal") { NSWorkspace.shared.open(probeReportDir) }
                }
            }
            Button("Run probe") {
                guard let probePE else { return }
                tools.runCLI(ToolCommands.probe(pe: probePE, reportDir: probeReportDir))
            }
            .disabled(tools.running || probePE == nil)
        }
    }
}

private struct DeveloperToolsSection: View {
    @Bindable var tools: BundledToolModel
    @ViewState private var shaderJSON = false
    @ViewState private var shaderFile: URL?
    @ViewState private var importsReportDir: URL?
    @ViewState private var importsCheck = false
    @ViewState private var importsOutDir: URL?
    @ViewState private var genSource = "csv"
    @ViewState private var genPE: URL?
    @ViewState private var genCSV: URL?
    @ViewState private var genCheck = false

    var body: some View {
        Section("Developer tools") {
            HStack {
                Button("Info") { tools.runCLI(ToolCommands.info()) }
                Button("Demo (Metal fixtures)") { tools.runCLI(ToolCommands.demo(), timeout: 300) }
                Button("Imports verify") { tools.runCLI(ToolCommands.importsVerify()) }
            }
            .disabled(tools.running)
            Divider()
            Toggle("Shader coverage as JSON", isOn: $shaderJSON)
            HStack {
                Button("Shaders coverage") { tools.runCLI(ToolCommands.shadersCoverage(json: shaderJSON)) }
                Text(shaderFile?.lastPathComponent ?? "No shader file")
                Button("Choose .bin…") { chooseFile { shaderFile = $0 } }
                Button("Inspect shader") {
                    guard let shaderFile else { return }
                    tools.runCLI(ToolCommands.shadersInspect(shaderFile))
                }
                .disabled(shaderFile == nil)
            }
            .disabled(tools.running)
            Divider()
            HStack {
                Text("Imports report dir: \(importsReportDir?.path ?? "diagnostics/probe")").lineLimit(1)
                Button("Choose…") { chooseDirectory { importsReportDir = $0 } }
            }
            HStack {
                Toggle("Check only", isOn: $importsCheck)
                Button("Imports sync") {
                    tools.runCLI(ToolCommands.importsSync(reportDir: importsReportDir, check: importsCheck))
                }
            }
            Picker("Generate source", selection: $genSource) {
                Text("CSV").tag("csv")
                Text("PE").tag("pe")
            }
            .pickerStyle(.segmented)
            HStack {
                Text(genSource == "csv" ? (genCSV?.lastPathComponent ?? "No CSV") : (genPE?.lastPathComponent ?? "No PE"))
                Button("Choose…") {
                    if genSource == "csv" { chooseFile { genCSV = $0 } } else { chooseFile { genPE = $0 } }
                }
            }
            HStack {
                Text("Output dir: \(importsOutDir?.path ?? "crates/loader/src/generated")").lineLimit(1)
                Button("Choose…") { chooseDirectory { importsOutDir = $0 } }
            }
            HStack {
                Toggle("Check only (CSV)", isOn: $genCheck).disabled(genSource != "csv")
                Button("Imports generate") {
                    tools.runCLI(ToolCommands.importsGenerate(
                        pe: genSource == "pe" ? genPE : nil,
                        csv: genSource == "csv" ? genCSV : nil,
                        outDir: importsOutDir, check: genSource == "csv" && genCheck))
                }
                .disabled(genSource == "csv" ? genCSV == nil : genPE == nil)
            }
            HStack {
                Button("Metadata sync") {
                    tools.runCLI(ToolCommands.importsMetadataSync(outDir: importsOutDir ?? URL(fileURLWithPath: "artifacts/metadata")))
                }
            }
            .disabled(tools.running)
            Text("Import generation writes Rust sources into the chosen output directory. Check mode writes nothing.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }
}

private struct EmbeddedSessionSection: View {
    @Bindable var tools: BundledToolModel
    @ViewState private var workload = "persistent"
    @ViewState private var backend = "metal"
    @ViewState private var stepsText = ""
    @ViewState private var frameDir: URL?
    @ViewState private var directions: [String] = []
    @ViewState private var replayFile: URL?
    @ViewState private var interactiveProcess: InteractiveToolProcess?
    @ViewState private var interactiveText = ""

    var body: some View {
        Section("Embedded session fixture (xenora-session)") {
            Picker("Workload", selection: $workload) {
                Text("Persistent").tag("persistent")
                Text("Reopen").tag("reopen")
                Text("Threaded").tag("threaded")
            }
            Picker("Backend", selection: $backend) {
                Text("Metal").tag("metal")
                Text("Reference").tag("reference")
            }
            TextField("Steps (blank = 1000000)", text: $stepsText)
            HStack {
                Text("Frame dir: \(frameDir?.path ?? "none")").lineLimit(1)
                Button("Choose…") { chooseDirectory { frameDir = $0 } }
                Button("Clear") { frameDir = nil }
            }
            HStack {
                Text("Directions: \(directions.isEmpty ? "left right left (default)" : directions.joined(separator: " "))")
                Button("Add left") { if directions.count < 32 { directions.append("left") } }
                Button("Add right") { if directions.count < 32 { directions.append("right") } }
                Button("Clear") { directions = [] }
            }
            HStack {
                Text("Replay file: \(replayFile?.lastPathComponent ?? "none")")
                Button("Choose…") { chooseFile { replayFile = $0 } }
                Button("Clear") { replayFile = nil }
            }
            HStack {
                Button("Run session") {
                    guard let binary = BundledTools.session() else {
                        tools.run(binary: nil, arguments: [])
                        return
                    }
                    var args = ToolCommands.sessionRun(workload: workload, backend: backend,
                                                       steps: stepsText.isEmpty ? nil : Int(stepsText),
                                                       frameDir: frameDir, directions: directions)
                    if let replayFile { args = ["--replay", replayFile.path] + args }
                    tools.run(binary: binary, arguments: args, timeout: 300)
                }
                .disabled(tools.running || interactiveProcess != nil)
                if interactiveProcess == nil {
                    Button("Start interactive") { startInteractive() }
                } else {
                    Button("Send left") { interactiveProcess?.writeLine("left") }
                    Button("Send right") { interactiveProcess?.writeLine("right") }
                    Button("Stop interactive", role: .destructive) {
                        interactiveProcess?.stop()
                        interactiveProcess = nil
                    }
                }
            }
            if !interactiveText.isEmpty {
                Text(interactiveText)
                    .font(.system(.caption, design: .monospaced))
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            Text("Runs the embedded authored fixture, not a user executable. The frame directory must not already exist.")
                .font(.caption).foregroundStyle(.secondary)
        }
        .onDisappear {
            interactiveProcess?.stop()
            interactiveProcess = nil
        }
    }

    private func startInteractive() {
        guard let binary = BundledTools.session() else {
            interactiveText = "xenora-session was not found next to the app."
            return
        }
        let process = InteractiveToolProcess()
        let env = ProcessInfo.processInfo.environment.merging(tools.environmentOverrides) { _, new in new }
        let error = process.start(
            binary: binary,
            arguments: ToolCommands.sessionInteractive(workload: workload, backend: backend),
            environment: env,
            onChunk: { _, data in
                let text = String(decoding: data, as: UTF8.self)
                Task { @MainActor in interactiveText += text }
            })
        if let error {
            interactiveText = "Could not start: \(error)"
        } else {
            interactiveProcess = process
        }
    }
}

// MARK: - Panel helpers (shared with other views in this file)

@MainActor
private func chooseFile(_ onPick: @escaping (URL) -> Void) {
    let panel = NSOpenPanel()
    panel.canChooseFiles = true
    panel.canChooseDirectories = false
    panel.begin { response in
        guard response == .OK, let url = panel.url else { return }
        onPick(url)
    }
}

@MainActor
private func chooseDirectory(_ onPick: @escaping (URL) -> Void) {
    let panel = NSOpenPanel()
    panel.canChooseFiles = false
    panel.canChooseDirectories = true
    panel.begin { response in
        guard response == .OK, let url = panel.url else { return }
        onPick(url)
    }
}

@MainActor
private func chooseSavePanel(_ onPick: @escaping (URL) -> Void) {
    let panel = NSSavePanel()
    panel.title = "Choose Save Location"
    panel.begin { response in
        guard response == .OK, let url = panel.url else { return }
        onPick(url)
    }
}
