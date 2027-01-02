// SPDX-License-Identifier: GPL-3.0-or-later

import AppKit
import SwiftUI

enum DisplayRefresh {
    static func variable(minimumInterval: Double, maximumInterval: Double) -> Bool? {
        guard minimumInterval.isFinite, maximumInterval.isFinite,
              minimumInterval > 0, maximumInterval >= minimumInterval else { return nil }
        return maximumInterval > minimumInterval * 1.05
    }
}

extension NSScreen {
    var refreshSummary: String {
        let range = DisplayRefresh.variable(minimumInterval: minimumRefreshInterval,
                                            maximumInterval: maximumRefreshInterval)
        switch range {
        case true?: return "Variable refresh range reported (>5%)"
        case false?: return "Refresh range ≤5%"
        case nil: return "Refresh range unknown"
        }
    }
}

struct DisplayMemoryView: View {
    let configuration: LaunchConfiguration
    @State private var screens = NSScreen.screens

    var body: some View {
        VStack(alignment: .leading) {
            if configuration.fullscreen {
                Text("Fullscreen estimates by screen. The runner chooses its display; presets size the initial window.")
                ForEach(screens, id: \.self) { screen in
                    let size = screen.convertRectToBacking(screen.frame).size
                    if let w = Int(exactly: size.width), let h = Int(exactly: size.height),
                       let bytes = configuration.fullscreenPoolBytes(pixelWidth: w, pixelHeight: h) {
                        Text("\(screen.localizedName) · \(w) × \(h) · \(screen.refreshSummary)")
                        estimate(bytes)
                    } else {
                        Text("Backing size unavailable for \(screen.localizedName)")
                    }
                }
            } else if let bytes = configuration.windowPoolBytes {
                estimate(bytes)
            }
            Text("Three 32-bit frames only. Installed memory includes memory in use. Guest resources, scaling and other allocations are excluded.")
        }
        .font(.caption).foregroundStyle(.secondary)
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didChangeScreenParametersNotification)) { _ in
            screens = NSScreen.screens
        }
    }

    private func estimate(_ bytes: Int) -> some View {
        let installed = ProcessInfo.processInfo.physicalMemory
        let proportion = Double(bytes) / Double(max(1, installed))
        return Text("Estimated window memory: \(Double(bytes) / 1_048_576, specifier: "%.1f") MiB · \(proportion, format: .percent.precision(.fractionLength(2))) of \(Double(installed) / 1_073_741_824, specifier: "%.1f") GiB installed")
    }
}

/// Use AppKit's native fullscreen Space so the window retains keyboard focus
/// and macOS handles display removal and fullscreen exit.
struct GuestDisplayMenu: View {
    @State private var screens = NSScreen.screens
    @State private var anchor = NSView()
    @State private var fullscreen = false

    var body: some View {
        Menu("Display") {
            Button("Toggle Full Screen") { anchor.window?.toggleFullScreen(nil) }
                .keyboardShortcut("f", modifiers: [.command, .shift])
            ForEach(screens, id: \.self) { screen in
                Button("Full Screen on \(screen.localizedName) · \(screen.refreshSummary)") {
                    guard let window = anchor.window, NSScreen.screens.contains(screen),
                          !window.styleMask.contains(.fullScreen) else { return }
                    let area = screen.visibleFrame
                    var frame = window.frame
                    frame.size.width = min(frame.width, area.width)
                    frame.size.height = min(frame.height, area.height)
                    frame.origin = CGPoint(x: area.midX - frame.width / 2, y: area.midY - frame.height / 2)
                    window.setFrame(frame, display: true)
                    window.toggleFullScreen(nil)
                }
                .disabled(fullscreen)
            }
        }
        .fixedSize()
        .background(WindowAnchor(view: anchor))
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didEnterFullScreenNotification)) { event in
            if let window = event.object as? NSWindow, window === anchor.window { fullscreen = true }
        }
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didExitFullScreenNotification)) { event in
            if let window = event.object as? NSWindow, window === anchor.window { fullscreen = false }
        }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didChangeScreenParametersNotification)) { _ in
            screens = NSScreen.screens
        }
    }

    private struct WindowAnchor: NSViewRepresentable {
        let view: NSView
        func makeNSView(context: Context) -> NSView { view }
        func updateNSView(_ nsView: NSView, context: Context) {}
    }
}
