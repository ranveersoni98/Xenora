// SPDX-License-Identifier: GPL-3.0-or-later
//
// Dedicated live guest display window.
//
// The window presents the genuine frames an authored PE guest renders, never a
// host-generated substitute. It offers pause/resume/stop, forwards keyboard,
// mouse and controller input, shows frame statistics measured from the guest's
// monotonic presentation time, and reports launcher diagnostics verbatim.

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
                onButton: { bit, pressed in model.setButton(bit, pressed: pressed) },
                onPointer: { x, y in model.movePointer(toX: x, y: y) },
                onRendererError: { message in
                    // The surface reports a Metal setup failure while it is
                    // being created, which is still inside a view update.
                    DispatchQueue.main.async { rendererError = message }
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
            Spacer()
            Text(model.resourcePolicy.summary)
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
        .padding(10)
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
        model.start(AuthoredPESessionConfiguration(
            executable: AuthoredPESessionImage(url: executable),
            companions: [],
            backend: backend
        ))
    }
}
