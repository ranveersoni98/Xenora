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

    @StateObject private var model = LiveGuestSessionModel()
    @State private var executable: URL?
    @State private var backend: AuthoredPESessionBackend = .metal
    @State private var importing = false
    @State private var rendererError: String?
    @State private var graphics = GraphicsSettingsStore.shared
    @State private var presentationReport: GuestPresentationReport?
    @State private var sessionGeneration = 0
    private let capabilities = GraphicsCapabilities.systemDefault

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
        .onDisappear { model.cancel() }
        .fileImporter(isPresented: $importing, allowedContentTypes: [.item]) { result in
            if case .success(let url) = result { executable = url }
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
                Button("Full Screen") { NSApp.keyWindow?.toggleFullScreen(nil) }
                    .keyboardShortcut("f", modifiers: [.command, .shift])
            }
            Text(statusLine)
                .font(.callout)
                .foregroundStyle(statusColor)
                .lineLimit(2)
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
                scaling: graphics.settings.presentationUpscaling,
                sessionGeneration: sessionGeneration,
                onButton: { bit, pressed in model.setButton(bit, pressed: pressed) },
                onPointer: { x, y in model.movePointer(toX: x, y: y) },
                onRendererError: { message in
                    // The surface reports a Metal setup failure while it is
                    // being created, which is still inside a view update.
                    DispatchQueue.main.async { rendererError = message }
                },
                onReport: { report in
                    if presentationReport != report { presentationReport = report }
                }
            )
            overlay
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

    private func start() {
        guard let executable, executable.isFileURL else { return }
        rendererError = nil
        sessionGeneration += 1
        model.start(AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(url: executable),
            companions: [],
            backend: backend
        ))
    }
}
