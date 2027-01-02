// SPDX-License-Identifier: GPL-3.0-or-later
//
// Dedicated live guest display window.
//
// The window presents the genuine frames an authored PE guest renders, never a
// host-generated substitute. It offers pause/resume/stop, forwards keyboard,
// mouse and controller input, shows frame statistics measured from the guest's
// monotonic presentation time, and reports launcher diagnostics verbatim.
// Optional MetalFX spatial upscaling enlarges frames for display only; the
// window always says which scaling path ran and why.

import AppKit
import SwiftUI
import UniformTypeIdentifiers

struct LiveGuestDisplayView: View {
    static let windowID = "guest-presentation"

    @ViewState private var model = LiveGuestSessionModel()
    @ViewState private var executable: URL?
    @ViewState private var sessionCompanions: [AuthoredPESessionImage] = []
    @ViewState private var backend: AuthoredPESessionBackend = .metal
    @ViewState private var importing = false
    @ViewState private var phoenixFirstFrameStarted = false
    @ViewState private var rendererError: String?
    @Bindable var graphics: GraphicsSettingsStore
    @ViewState private var presentationReport: GuestPresentationReport?
    @ViewState private var telemetry = PerformanceTelemetryModel()
    @ViewState private var aspectMode = GuestAspectMode.preserve
    @ViewState private var showPerformanceOverlay = false
    @ViewState private var screenshotMessage: String?
    /// `nil` without a Metal device.
    let capabilities: GraphicsCapabilities?

    private var statusColor: Color {
        switch model.phase {
        case .failed: .red
        case .finished: .secondary
        case .paused: .orange
        default: .secondary
        }
    }

    var body: some View {
        VStack(spacing: 0) {
            controls
            Divider()
            presentation
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            Divider()
            statistics
        }
        .frame(minWidth: 680, minHeight: 520)
        .onAppear {
            guard !phoenixFirstFrameStarted,
                  let index = CommandLine.arguments.firstIndex(of: "--authored-first-frame"),
                  index + 1 < CommandLine.arguments.count else { return }
            phoenixFirstFrameStarted = true
            let url = URL(fileURLWithPath: CommandLine.arguments[index + 1])
            let arguments = CommandLine.arguments
            let companions = arguments.indices.compactMap { position -> AuthoredPESessionImage? in
                guard arguments[position] == "--authored-companion",
                      position + 1 < arguments.count else { return nil }
                return AuthoredPESessionImage(url: URL(fileURLWithPath: arguments[position + 1]))
            }
            executable = url
            sessionCompanions = companions
            backend = .metal
            model.start(AuthoredPESessionConfiguration(
                executable: AuthoredPESessionImage(url: url),
                companions: companions,
                backend: .metal
            ))
        }
        .onDisappear { model.cancel() }
        .fileImporter(isPresented: $importing, allowedContentTypes: [.item]) { result in
            if case .success(let url) = result {
                if executable != url { sessionCompanions = [] }
                executable = url
            }
        }
    }

    private var controls: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Button(executable?.lastPathComponent ?? "Choose Executable…") {
                    importing = true
                }
                Picker("Backend", selection: $backend) {
                    Text("Metal").tag(AuthoredPESessionBackend.metal)
                    Text("Reference").tag(AuthoredPESessionBackend.reference)
                }
                .pickerStyle(.segmented)
                .frame(maxWidth: 190)
                Picker("Aspect", selection: $aspectMode) {
                    ForEach(GuestAspectMode.allCases) { mode in
                        Text(mode.title).tag(mode)
                    }
                }
                .pickerStyle(.menu)
                .frame(maxWidth: 170)
                Picker("Upscaling", selection: $graphics.settings.presentationUpscaling) {
                    ForEach(UpscalingMode.allCases) { mode in
                        Text(upscalingTitle(mode)).tag(mode)
                    }
                }
                .pickerStyle(.menu)
                .frame(maxWidth: 260)
                .help("Enlarges the guest's frames for display only. The guest still renders at the resolution it chose.")
                Spacer()
                if model.isActive {
                    Button("Pause") { model.pause() }
                        .disabled(!model.canPause)
                    Button("Resume") { model.resume() }
                        .disabled(!model.canResume)
                    Button("Stop") { model.stop() }
                        .disabled(!model.canStop)
                } else {
                    Button("Start") { start() }
                        .disabled(executable == nil)
                        .keyboardShortcut(.defaultAction)
                }
                Button("Restart") { restart() }
                    .disabled(executable == nil || model.phase == .starting || model.phase == .stopping)
                    .help("End the current session, wait for its process to be reaped, then start a new one in this same window.")
                Button("Screenshot") { captureScreenshot() }
                    .disabled(model.frame == nil)
                    .help("Save the exact unscaled guest frame as a PNG in Pictures/Xenora.")
                Button("Export Metrics…") { exportTelemetry() }
                    .disabled(telemetry.samples.isEmpty)
                Toggle("Performance", isOn: $showPerformanceOverlay)
                    .toggleStyle(.checkbox)
            }
            HStack {
                GuestDisplayMenu()
                Text(statusLine)
                    .font(.callout)
                    .foregroundStyle(statusColor)
                    .lineLimit(2)
            }
            if let screenshotMessage {
                Text(screenshotMessage)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }
            if !model.diagnostics.isEmpty {
                DisclosureGroup("Launcher diagnostics") {
                    ScrollView {
                        Text(model.diagnostics)
                            .font(.system(.caption, design: .monospaced))
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .frame(maxHeight: 120)
                }
            }
        }
        .padding(12)
    }

    private var presentation: some View {
        ZStack {
            Color.black
            MetalGuestSurface(
                frame: model.frame,
                scaling: graphics.settings.effectiveUpscalingMode,
                aspectMode: aspectMode,
                sessionGeneration: model.sessionGeneration,
                onButton: { bit, pressed in model.setButton(bit, pressed: pressed) },
                onPointer: { x, y in model.movePointer(toX: x, y: y) },
                onRendererError: { message in
                    // The surface reports a Metal setup failure while it is
                    // being created, which is still inside a view update.
                    DispatchQueue.main.async { rendererError = message }
                },
                onReport: { report in
                    if presentationReport != report { presentationReport = report }
                    telemetry.record(PerformanceSessionInput(
                        sessionGeneration: model.sessionGeneration,
                        guestFrames: model.stats.frames,
                        guestFramesPerSecond: model.stats.framesPerSecond,
                        lastGuestFrameMilliseconds: model.stats.lastFrameMilliseconds,
                        averageGuestFrameMilliseconds: model.stats.averageFrameMilliseconds,
                        presentedFrames: UInt64(report.transport.shown),
                        displayLatencyMedianMilliseconds: report.transport.displayLatency?.medianMilliseconds,
                        gpuFrameMilliseconds: report.gpuMilliseconds,
                        graphicsAllocationBytes: report.transport.uploadTextureBytes + report.metalFXOutputBytes,
                        inputWidth: report.plan?.input.width ?? model.frame?.width,
                        inputHeight: report.plan?.input.height ?? model.frame?.height,
                        outputWidth: report.plan?.output.width,
                        outputHeight: report.plan?.output.height,
                        scalingSummary: report.plan?.summary
                    ))
                }
            )
            overlay
            performanceOverlay
        }
        .accessibilityLabel("Live guest presentation")
    }

    @ViewBuilder
    private var overlay: some View {
        if let rendererError {
            message("Metal presentation unavailable", rendererError)
        } else if let frame = model.frame {
            VStack {
                Spacer()
                Text("Frame \(frame.sequence) · \(frame.width)×\(frame.height) · \(frame.digestHex.prefix(12))…")
                    .font(.caption.monospaced())
                    .foregroundStyle(.white.opacity(0.7))
                    .padding(6)
                    .background(.black.opacity(0.4), in: .rect(cornerRadius: 6))
                    .padding(8)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        } else if model.phase == .starting {
            ProgressView("Starting the guest…")
                .progressViewStyle(.circular)
                .foregroundStyle(.white)
        } else if model.isWaitingForFirstFrame {
            VStack(spacing: 8) {
                ProgressView()
                Text("Waiting for the guest's first frame")
                    .foregroundStyle(.white)
                Text("The guest renders one frame per input. Focus the window and press an arrow key, or connect a controller.")
                    .font(.caption)
                    .foregroundStyle(.white.opacity(0.7))
                    .multilineTextAlignment(.center)
                    .frame(maxWidth: 420)
            }
        } else if model.phase == .idle {
            Text("Choose an authored PE executable that implements the Xenora session protocol, then press Start.")
                .foregroundStyle(.white.opacity(0.8))
                .multilineTextAlignment(.center)
                .frame(maxWidth: 460)
        } else if model.phase == .failed {
            message("Session failed", model.statusText)
        }
    }


    @ViewBuilder
    private var performanceOverlay: some View {
        if showPerformanceOverlay, model.frame != nil {
            VStack {
                HStack {
                    Spacer()
                    VStack(alignment: .leading, spacing: 3) {
                        Text("\(model.stats.frames) frames")
                        if model.stats.framesPerSecond > 0 {
                            Text(String(format: "%.1f guest frames/s", model.stats.framesPerSecond))
                        }
                        if let presented = telemetry.latest?.presentedFramesPerSecond {
                            Text(String(format: "%.1f presented frames/s", presented))
                        }
                        if let latency = presentationReport?.transport.displayLatency {
                            Text(String(format: "display %.1f ms median", latency.medianMilliseconds))
                        }
                        if let scaling = presentationReport?.plan?.summary {
                            Text(scaling)
                        }
                        if let gpu = telemetry.latest?.gpuFrameMilliseconds {
                            Text(String(format: "GPU %.2f ms", gpu))
                        }
                        if let memory = telemetry.latest?.processMemoryBytes {
                            Text("memory \(ByteCountFormatter.string(fromByteCount: Int64(memory), countStyle: .memory))")
                        }
                        if let cpu = telemetry.latest?.processCPUPercent {
                            Text(String(format: "process CPU %.1f%%", cpu))
                        }
                        if let thermal = telemetry.latest?.thermalState {
                            Text("thermal \(thermal)")
                        }
                        Text("unavailable: generated FPS, guest CPU time, instructions, shader cache")
                            .foregroundStyle(.white.opacity(0.75))
                    }
                    .font(.caption.monospaced())
                    .foregroundStyle(.white)
                    .padding(8)
                    .background(.black.opacity(0.55), in: .rect(cornerRadius: 7))
                    .padding(10)
                }
                Spacer()
            }
            .allowsHitTesting(false)
        }
    }

    private func message(_ title: String, _ detail: String) -> some View {
        VStack(spacing: 8) {
            Text(title).font(.headline).foregroundStyle(.white)
            Text(detail)
                .font(.callout)
                .foregroundStyle(.white.opacity(0.8))
                .multilineTextAlignment(.center)
                .frame(maxWidth: 480)
        }
        .padding(24)
        .background(.black.opacity(0.6), in: .rect(cornerRadius: 12))
    }

    private var statistics: some View {
        VStack(alignment: .leading, spacing: 6) {
            frameStatistics

            DisclosureGroup("Session information") {
                Grid(alignment: .leading, horizontalSpacing: 14, verticalSpacing: 4) {
                    GridRow { Text("Executable").foregroundStyle(.secondary); Text(executable?.path ?? "None selected") }
                    GridRow { Text("Backend").foregroundStyle(.secondary); Text(backend == .metal ? "Metal" : "Reference") }
                    GridRow { Text("Session").foregroundStyle(.secondary); Text("#\(model.sessionGeneration) · \(phaseTitle)") }
                    GridRow { Text("Inputs").foregroundStyle(.secondary); Text("\(model.inputsSent) of \(LiveGuestSessionModel.maxFrames)") }
                    if let frame = model.frame {
                        GridRow { Text("Frame hash").foregroundStyle(.secondary); Text(String(frame.digestHex.prefix(24)) + "…").monospaced() }
                    }
                    if let controller = model.controller {
                        GridRow { Text("Controller").foregroundStyle(.secondary); Text("\(controller.name) · D-pad/left stick and A/B only") }
                    }
                }
                .font(.caption)
                .textSelection(.enabled)
                .padding(.top, 3)
            }
            if let note = scalingNote {
                Text(note)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(3)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .padding(10)
    }

    private var frameStatistics: some View {
        HStack(spacing: 20) {
            stat("Frames", "\(model.stats.frames)")
            stat("Guest cadence", model.stats.framesPerSecond > 0
                ? String(format: "%.1f /s", model.stats.framesPerSecond) : "—")
            stat("Last frame", model.stats.lastFrameMilliseconds > 0
                ? String(format: "%.1f ms", model.stats.lastFrameMilliseconds) : "—")
            stat("Average", model.stats.averageFrameMilliseconds > 0
                ? String(format: "%.1f ms", model.stats.averageFrameMilliseconds) : "—")
            stat("Transferred", model.stats.totalBytes > 0
                ? ByteCountFormatter.string(
                    fromByteCount: Int64(model.stats.totalBytes), countStyle: .memory) : "—")
            stat("Shown", presentationReport.map { "\($0.transport.shown)" } ?? "—")
            stat("Display latency", presentationReport?.transport.displayLatency
                .map { String(format: "%.1f ms (p95 %.1f)", $0.medianMilliseconds, $0.p95Milliseconds) } ?? "—")
            stat("Scaling", presentationReport?.plan?.summary ?? "—")
            stat("Present GPU", presentationReport?.gpuMilliseconds
                .map { String(format: "%.2f ms", $0) } ?? "—")
            Spacer()
            Text(model.resourcePolicy.summary)
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
    }

    /// Why the scaling path differs from the request, frames that were not
    /// shown, and any settings problem.
    private var scalingNote: String? {
        var notes = [graphics.loadResult.message, presentationReport?.plan?.note].compactMap { $0 }
        if let transport = presentationReport?.transport {
            if transport.superseded > 0 {
                notes.append("\(transport.superseded) frame(s) were replaced by a newer frame before they could be drawn.")
            }
            if transport.rejected > 0 {
                notes.append("\(transport.rejected) frame(s) were rejected. \(transport.lastRejection ?? "")")
            }
            if transport.presentationsNotDisplayed > 0 {
                notes.append("macOS reported \(transport.presentationsNotDisplayed) presentation(s) as never shown.")
            }
        }
        return notes.isEmpty ? nil : notes.joined(separator: " ")
    }

    private func upscalingTitle(_ mode: UpscalingMode) -> String {
        switch mode {
        case .off:
            return mode.title
        case .automatic, .metalFXSpatial:
            guard let capabilities else { return "\(mode.title) (no Metal device)" }
            return capabilities.spatialScaling.isAvailable ? mode.title : "\(mode.title) (unavailable)"
        case .metalFXTemporal:
            // The presentation stream carries color only.
            return "\(mode.title) (needs depth and motion; uses Spatial)"
        }
    }

    private func stat(_ label: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label).font(.caption2).foregroundStyle(.secondary)
            Text(value).font(.system(.callout, design: .monospaced))
        }
    }

    private var statusLine: String {
        if let controller = model.controller {
            return "\(model.statusText) · Controller: \(controller.name)"
        }
        return model.statusText.isEmpty ? "Idle." : model.statusText
    }

    private var phaseTitle: String {
        switch model.phase {
        case .idle: "idle"
        case .starting: "starting"
        case .ready: "ready"
        case .presenting: "presenting"
        case .paused: "paused"
        case .stopping: "stopping"
        case .finished: "finished"
        case .failed: "failed"
        }
    }

    private func configuration() -> AuthoredPESessionConfiguration? {
        guard let executable, executable.isFileURL else { return nil }
        return AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(url: executable),
            companions: sessionCompanions,
            backend: backend
        )
    }

    private func start() {
        guard let configuration = configuration() else { return }
        rendererError = nil
        screenshotMessage = nil
        model.start(configuration)
    }

    private func restart() {
        guard let configuration = configuration() else { return }
        rendererError = nil
        screenshotMessage = nil
        model.restart(configuration)
    }

    private func exportTelemetry() {
        do {
            let panel = NSSavePanel()
            panel.allowedContentTypes = [.json, .commaSeparatedText]
            panel.nameFieldStringValue = "xenora-performance-\(Int(Date().timeIntervalSince1970)).json"
            guard panel.runModal() == .OK, let destination = panel.url else { return }
            if destination.pathExtension.lowercased() == "csv" {
                try telemetry.csv().write(to: destination, atomically: true, encoding: .utf8)
            } else {
                try telemetry.jsonData().write(to: destination, options: .atomic)
            }
            screenshotMessage = "Performance metrics exported: \(destination.path)"
        } catch {
            screenshotMessage = "Performance metric export failed: \(error.localizedDescription)"
        }
    }

    private func captureScreenshot() {
        guard let frame = model.frame else { return }
        do {
            let data = try frame.pngData()
            let pictures = FileManager.default.urls(for: .picturesDirectory, in: .userDomainMask).first
                ?? FileManager.default.homeDirectoryForCurrentUser
            let directory = pictures.appendingPathComponent("Xenora", isDirectory: true)
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            let timestamp = Int(Date().timeIntervalSince1970 * 1000)
            let name = "xenora-session-\(model.sessionGeneration)-frame-\(frame.sequence)-\(timestamp).png"
            let destination = directory.appendingPathComponent(name)
            try data.write(to: destination, options: .atomic)
            screenshotMessage = "Screenshot saved: \(destination.path)"
            NSWorkspace.shared.activateFileViewerSelecting([destination])
        } catch {
            screenshotMessage = "Screenshot failed: \(error.localizedDescription)"
        }
    }
}
