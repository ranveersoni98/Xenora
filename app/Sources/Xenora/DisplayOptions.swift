// SPDX-License-Identifier: GPL-3.0-or-later

import AppKit
import SwiftUI

enum DisplayRefresh {
    static func variable(minimumInterval: Double, maximumInterval: Double) -> Bool? {
        guard minimumInterval.isFinite, maximumInterval.isFinite,
              minimumInterval > 0, maximumInterval >= minimumInterval else { return nil }
        return maximumInterval > minimumInterval * 1.05
    }

    static func summary(minimum: Double, maximum: Double) -> String {
        guard let varies = variable(minimumInterval: minimum, maximumInterval: maximum),
              (1 / minimum).isFinite else { return "Refresh range unknown" }
        let hz = String(format: "%.1f–%.1f Hz", 1 / maximum, 1 / minimum)
        return hz + (varies ? " · possible VRR (>5%)" : " · range ≤5%")
    }
}

extension NSScreen {
    var refreshSummary: String {
        DisplayRefresh.summary(minimum: minimumRefreshInterval, maximum: maximumRefreshInterval)
    }
}

enum DrawableMemory {
    static func freeBytes() -> UInt64? {
        let host = mach_host_self()
        defer { mach_port_deallocate(mach_task_self_, host) }
        var info = vm_statistics64()
        var count = mach_msg_type_number_t(MemoryLayout.size(ofValue: info) / MemoryLayout<integer_t>.stride)
        let result = withUnsafeMutablePointer(to: &info) {
            $0.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                host_statistics64(host, HOST_VM_INFO64, $0, &count)
            }
        }
        guard result == KERN_SUCCESS else { return nil }
        return UInt64(info.free_count) * UInt64(getpagesize())
    }

    static func fit(bytes: Int, free: UInt64?) -> String {
        guard let free, bytes >= 0 else { return "Free memory unknown" }
        let comparison = UInt64(bytes) <= free ? "Fits within" : "Exceeds"
        return comparison + String(format: " %.1f MiB currently free", Double(free) / 1_048_576)
    }
}

struct DisplayMemoryView: View {
    let configuration: LaunchConfiguration
    @ViewState private var screens = NSScreen.screens
    @ViewState private var free = DrawableMemory.freeBytes()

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
            Text("Three 32-bit frames only. Free pages include speculative pages. macOS may reclaim additional memory. Guest resources and scaling are excluded; launch fit is unknown.")
            if configuration.fullscreen { Text("Reported intervals only. Active variable refresh (VRR) is unknown.") }
        }
        .font(.caption).foregroundStyle(.secondary)
        .task {
            while !Task.isCancelled {
                free = DrawableMemory.freeBytes()
                do { try await Task.sleep(for: .seconds(2)) } catch { return }
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didChangeScreenParametersNotification)) { _ in
            screens = NSScreen.screens
        }
    }

    private func estimate(_ bytes: Int) -> some View {
        let installed = ProcessInfo.processInfo.physicalMemory
        let proportion = Double(bytes) / Double(max(1, installed))
        return Text("Estimated window memory: \(Double(bytes) / 1_048_576, specifier: "%.1f") MiB · \(proportion, format: .percent.precision(.fractionLength(2))) of \(Double(installed) / 1_073_741_824, specifier: "%.1f") GiB installed · \(DrawableMemory.fit(bytes: bytes, free: free))")
    }
}

@MainActor
private struct BorderlessSession {
    weak var window: NSWindow?
    let style: NSWindow.StyleMask
    let frame: NSRect
    let shadow: Bool
    let behavior: NSWindow.CollectionBehavior

    init(_ window: NSWindow) {
        self.window = window
        style = window.styleMask
        frame = window.frame
        shadow = window.hasShadow
        behavior = window.collectionBehavior
        window.collectionBehavior.subtract([.fullScreenPrimary, .fullScreenAuxiliary])
        window.collectionBehavior.insert(.fullScreenNone)
        // A resizable untitled window can become key for keyboard input.
        window.styleMask = [.borderless, .resizable]
        window.hasShadow = false
    }

    func restore() {
        guard let window else { return }
        window.styleMask = style
        window.collectionBehavior = behavior
        window.hasShadow = shadow
        let screen = NSScreen.screens.max {
            Self.area($0.visibleFrame.intersection(frame)) < Self.area($1.visibleFrame.intersection(frame))
        }
        window.setFrame(window.constrainFrameRect(frame, to: screen), display: true)
    }

    private static func area(_ rect: NSRect) -> CGFloat {
        rect.isNull ? 0 : rect.width * rect.height
    }
}

struct GuestDisplayMenu: View {
    @ViewState private var screens = NSScreen.screens
    @ViewState private var anchor = NSView()
    @ViewState private var fullscreen = false
    @ViewState private var borderless: BorderlessSession?

    private func restore() {
        borderless?.restore()
        borderless = nil
    }

    var body: some View {
        Menu("Display") {
            Button(borderless == nil ? "Toggle Full Screen" : "Return to Window") {
                if borderless != nil { restore() }
                else { anchor.window?.toggleFullScreen(nil) }
            }
                .keyboardShortcut("f", modifiers: [.command, .shift])
            Text("Reported refresh ranges · active VRR unknown")
            ForEach(screens, id: \.self) { screen in
                Button("Borderless on \(screen.localizedName) · \(screen.refreshSummary)") {
                    guard let window = anchor.window, NSScreen.screens.contains(screen),
                          !window.styleMask.contains(.fullScreen) else { return }
                    if borderless == nil { borderless = BorderlessSession(window) }
                    window.setFrame(screen.frame, display: true)
                    window.makeKeyAndOrderFront(nil)
                }
                .disabled(fullscreen)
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
                .disabled(fullscreen || borderless != nil)
            }
        }
        .fixedSize()
        .background(WindowAnchor(view: anchor))
        .onDisappear { restore() }
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.willCloseNotification)) { event in
            if let window = event.object as? NSWindow, window === borderless?.window { restore() }
        }
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didEnterFullScreenNotification)) { event in
            if let window = event.object as? NSWindow, window === anchor.window { fullscreen = true }
        }
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didExitFullScreenNotification)) { event in
            if let window = event.object as? NSWindow, window === anchor.window { fullscreen = false }
        }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didChangeScreenParametersNotification)) { _ in
            restore()
            screens = NSScreen.screens
        }
    }

    private struct WindowAnchor: NSViewRepresentable {
        let view: NSView
        func makeNSView(context: Context) -> NSView { view }
        func updateNSView(_ nsView: NSView, context: Context) {}
    }
}
