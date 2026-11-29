// SPDX-License-Identifier: GPL-3.0-or-later

import Foundation
import SwiftUI

struct GuestEnvironmentEntry: Equatable, Identifiable, Sendable {
    let id = UUID()
    var name: String = ""
    var value: String = ""

    static func validationError(_ entries: [Self]) -> String? {
        for entry in entries {
            if entry.name.isEmpty {
                return "Enter a name for each guest environment variable."
            }
            if entry.name.utf8.contains(UInt8(ascii: "=")) {
                return "Guest environment names cannot contain an equals sign."
            }
            if entry.name.utf8.contains(0) || entry.value.utf8.contains(0) {
                return "Guest environment names and values cannot contain a NUL character."
            }
        }
        return nil
    }

    static func commandArguments(_ entries: [Self]) throws -> [String] {
        if let error = validationError(entries) {
            throw EnvironmentArgumentError(message: error)
        }
        return entries.flatMap { ["--env", "\($0.name)=\($0.value)"] }
    }
}

private struct EnvironmentArgumentError: LocalizedError {
    let message: String
    var errorDescription: String? { message }
}

struct GuestEnvironmentEditor: View {
    @Binding var entries: [GuestEnvironmentEntry]

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            DisclosureGroup("Guest environment") {
                VStack(alignment: .leading, spacing: 8) {
                    ForEach($entries) { $entry in
                        HStack {
                            TextField("Name", text: $entry.name)
                                .accessibilityLabel("Guest environment variable name")
                            TextField("Value", text: $entry.value)
                                .accessibilityLabel("Guest environment variable value")
                            Button("Remove") {
                                let id = entry.id
                                entries.removeAll { $0.id == id }
                            }
                            .accessibilityLabel("Remove guest environment variable")
                        }
                        .textFieldStyle(.roundedBorder)
                    }
                    Button("Add variable") { entries.append(GuestEnvironmentEntry()) }
                }
                .padding(.top, 4)
            }
            if let error = GuestEnvironmentEntry.validationError(entries) {
                Text(error).font(.callout).foregroundStyle(.red)
            }
        }
    }
}
