// SPDX-License-Identifier: GPL-3.0-or-later

import Foundation

struct AuthoredPEReplayPlan: Equatable, Sendable {
    let inputs: [UInt32]

    func write(to destination: URL) throws {
        let data = Data(inputs.map { "\($0)\n" }.joined().utf8)
        let scoped = destination.startAccessingSecurityScopedResource()
        defer { if scoped { destination.stopAccessingSecurityScopedResource() } }
        try data.write(to: destination, options: .atomic)
    }
}
