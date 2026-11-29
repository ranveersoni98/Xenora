// SPDX-License-Identifier: GPL-3.0-or-later

import Foundation
import ImageIO
import UniformTypeIdentifiers

struct AuthoredPEFrameExport {
    let frame: AuthoredPESessionFrame

    func write(to destination: URL) throws {
        guard let image = frame.image else {
            throw AuthoredPESessionError("The captured frame could not be prepared for export.")
        }
        let data = NSMutableData()
        guard let encoder = CGImageDestinationCreateWithData(
            data as CFMutableData, UTType.png.identifier as CFString, 1, nil
        ) else {
            throw AuthoredPESessionError("Could not create a PNG encoder for the captured frame.")
        }
        CGImageDestinationAddImage(encoder, image, nil)
        guard CGImageDestinationFinalize(encoder) else {
            throw AuthoredPESessionError("Could not encode the captured frame as PNG.")
        }

        let scoped = destination.startAccessingSecurityScopedResource()
        defer { if scoped { destination.stopAccessingSecurityScopedResource() } }
        try data.write(to: destination, options: .atomic)
    }
}
