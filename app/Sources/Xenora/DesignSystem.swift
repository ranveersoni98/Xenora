// SPDX-License-Identifier: GPL-3.0-or-later
//
// Small shared presentation pieces: the Liquid Glass helper (glass only on
// chrome, never on content), the selected-executable header and status pills.
// Colors are semantic so the app follows the system appearance; the default
// dark appearance needs no special case.

import SwiftUI

// Select the SwiftUI property wrapper explicitly. The macOS 27.3 Command
// Line Tools SDK also declares a State macro but omits its compiler plugin.
typealias ViewState<Value> = SwiftUI.State<Value>

extension View {
    /// Liquid Glass on macOS 26 and later, a material fallback before it.
    /// Only navigation and controls should use this, never content itself.
    @ViewBuilder
    func xenoraGlass(cornerRadius: CGFloat = 12) -> some View {
        if #available(macOS 26.0, *) {
            glassEffect(.regular, in: .rect(cornerRadius: cornerRadius))
        } else {
            background(.regularMaterial, in: RoundedRectangle(cornerRadius: cornerRadius, style: .continuous))
        }
    }
}

/// A compact capsule label for a state ("Ready", "Failed", ...).
struct StatusPill: View {
    let title: String
    var systemImage: String?
    var tint: Color = .secondary

    var body: some View {
        HStack(spacing: 4) {
            if let systemImage {
                Image(systemName: systemImage)
            }
            Text(title)
        }
        .font(.caption.weight(.medium))
        .foregroundStyle(tint)
        .padding(.horizontal, 9)
        .padding(.vertical, 4)
        .background(tint.opacity(0.12), in: Capsule())
        .accessibilityElement(children: .combine)
    }
}

/// The header above the main detail form: what is selected and what state it is in.
struct DetailHeader: View {
    let inspection: InspectionModel
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private var status: (title: String, symbol: String, tint: Color) {
        if inspection.busy { return ("Inspecting", "hourglass", .secondary) }
        if inspection.failed { return ("Inspection failed", "exclamationmark.triangle.fill", .red) }
        if inspection.url != nil { return ("Ready", "checkmark.circle.fill", .green) }
        return ("No selection", "tray", .secondary)
    }

    var body: some View {
        HStack(spacing: 12) {
            Image(systemName: inspection.url == nil ? "app.dashed" : "app.fill")
                .font(.system(size: 24))
                .foregroundStyle(.tint)
                .frame(width: 42, height: 42)
                .background(.quaternary, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 3) {
                Text(inspection.fileName ?? "No executable selected")
                    .font(.title3.weight(.semibold))
                    .lineLimit(1)
                Text(inspection.url?.path ?? "Open an executable or choose one from the library.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            Spacer(minLength: 8)
            let status = status
            StatusPill(title: status.title, systemImage: status.symbol, tint: status.tint)
                .contentTransition(.opacity)
        }
        .padding(12)
        .xenoraGlass(cornerRadius: 14)
        .padding(.horizontal, 16)
        .padding(.top, 12)
        .animation(reduceMotion ? nil : .snappy(duration: 0.25), value: inspection.url)
        .animation(reduceMotion ? nil : .snappy(duration: 0.25), value: inspection.busy)
        .accessibilityElement(children: .contain)
    }
}
