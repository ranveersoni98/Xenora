// SPDX-License-Identifier: GPL-3.0-or-later
//
// Live guest presentation.
//
// `xenora-pe-session --present` streams the frames an authored PE guest renders
// to a live host over the bounded binary framing in
// `crates/cli/src/bin/xenora-pe-session/present.rs`. This file is the host side:
// it decodes that stream, keeps at most one decoded frame in flight, forwards
// input to the guest, and exposes the state a display window draws.
//
// The current authored-session ABI is request/response: the guest asks the host
// for one 32-bit input, renders exactly one frame, and returns to its input
// boundary. Frames therefore arrive in response to input, never on a free timer.
// The limits are the session contract's, not this file's: at most 256 by 256
// pixels and at most 64 inputs per session.

import CoreGraphics
import CryptoKit
import CXenora
import Darwin
import Foundation
import ImageIO
import Metal
import UniformTypeIdentifiers

// MARK: - Wire format

/// One frame the guest produced, exactly as transported.
struct LiveGuestFrame: Equatable, Sendable {
    let sequence: UInt64
    let width: Int
    let height: Int
    /// Monotonic supervisor time in nanoseconds when the worker delivered the frame.
    let presentedNanoseconds: UInt64
    let rgba: Data
    let sha256: [UInt8]

    var byteCount: Int { width * height * 4 }

    var digestHex: String {
        sha256.map { String(format: "%02x", $0) }.joined()
    }
}


extension LiveGuestFrame {
    /// Encodes the exact guest RGBA bytes as PNG. No host pixels, scaling or
    /// compositing are added; screenshots therefore represent the frame the
    /// guest presented, not the window contents.
    func pngData() throws -> Data {
        guard width > 0, height > 0, rgba.count == width * height * 4 else {
            throw LiveGuestCaptureError.invalidFrame
        }
        guard let provider = CGDataProvider(data: rgba as CFData),
              let image = CGImage(
                width: width, height: height,
                bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: width * 4,
                space: CGColorSpaceCreateDeviceRGB(),
                bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue),
                provider: provider, decode: nil, shouldInterpolate: false,
                intent: .defaultIntent
              ) else {
            throw LiveGuestCaptureError.invalidFrame
        }
        let output = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(
            output, UTType.png.identifier as CFString, 1, nil
        ) else {
            throw LiveGuestCaptureError.encoderUnavailable
        }
        CGImageDestinationAddImage(destination, image, nil)
        guard CGImageDestinationFinalize(destination) else {
            throw LiveGuestCaptureError.encodingFailed
        }
        return output as Data
    }
}

enum LiveGuestCaptureError: LocalizedError {
    case invalidFrame
    case encoderUnavailable
    case encodingFailed

    var errorDescription: String? {
        switch self {
        case .invalidFrame: "The guest frame cannot be encoded as an image."
        case .encoderUnavailable: "The PNG encoder is unavailable."
        case .encodingFailed: "The PNG encoder could not finish the image."
        }
    }
}

enum LiveGuestMessage: Equatable, Sendable {
    case ready
    case frame(LiveGuestFrame)
    case done(frames: UInt64)
}

enum LiveGuestProtocolError: LocalizedError, Equatable {
    case invalidMagic
    case oversizedMessage(Int)
    case invalidFrameHeader
    case frameByteCountMismatch
    case unexpectedSequence(expected: UInt64, received: UInt64)
    case frameDigestMismatch(sequence: UInt64)
    case unknownTag(UInt8)
    case messageAfterDone
    case doneWithoutReady
    case doneFrameCountMismatch(expected: UInt64, received: UInt64)

    var errorDescription: String? {
        switch self {
        case .invalidMagic:
            "The session did not start with the XPF1 presentation stream."
        case .oversizedMessage(let bytes):
            "The session sent a \(bytes)-byte message larger than the bounded frame."
        case .invalidFrameHeader:
            "The session sent a frame shorter than its header."
        case .frameByteCountMismatch:
            "The session frame byte count does not match its dimensions."
        case let .unexpectedSequence(expected, received):
            "The session frame sequence jumped: expected \(expected), received \(received)."
        case .frameDigestMismatch(let sequence):
            "The session frame \(sequence) SHA-256 does not match its pixels."
        case .unknownTag(let tag):
            "The session sent an unknown presentation tag \(tag)."
        case .messageAfterDone:
            "The session sent a message after its completion record."
        case .doneWithoutReady:
            "The session completed before it was ready."
        case let .doneFrameCountMismatch(expected, received):
            "The session completed with \(received) frames but \(expected) were presented."
        }
    }
}

/// Incremental, bounded decoder for the `XPF1` presentation stream.
///
/// One instance owns one supervisor's stdout. It verifies the magic, the frame
/// dimensions, the sequence, and every frame's SHA-256 before a caller may draw
/// it. Partial input is retained, and each payload length is checked before decoding.
struct LiveGuestStreamDecoder {
    static let magic: [UInt8] = Array("XPF1".utf8)
    static let maxDimension = 256
    static let frameHeader = 8 + 4 + 4 + 8 + 32
    static let maxMessageBytes = frameHeader + maxDimension * maxDimension * 4

    private var buffer = Data()
    private var offset = 0
    private var sawMagic = false
    private var sawReady = false
    private var expectedSequence: UInt64 = 1
    private var done = false

    /// True once the guest has produced at least one complete frame.
    var hasReceivedFrame: Bool { expectedSequence > 1 }
    /// The sequence the next frame must carry.
    var nextSequence: UInt64 { expectedSequence }

    mutating func append(_ data: Data) throws -> [LiveGuestMessage] {
        buffer.append(data)
        var messages: [LiveGuestMessage] = []
        while true {
            guard let message = try decodeNext() else { break }
            messages.append(message)
        }
        compact()
        return messages
    }

    private mutating func decodeNext() throws -> LiveGuestMessage? {
        let available = buffer.count - offset
        if !sawMagic {
            guard available >= Self.magic.count else { return nil }
            let magic = buffer[offset..<offset + Self.magic.count]
            guard Array(magic) == Self.magic else { throw LiveGuestProtocolError.invalidMagic }
            offset += Self.magic.count
            sawMagic = true
            return try decodeNext()
        }
        guard available >= 5 else { return nil }
        let tag = buffer[offset]
        let length = Int(readUInt32LE(buffer, offset + 1))
        guard length <= Self.maxMessageBytes else {
            throw LiveGuestProtocolError.oversizedMessage(length)
        }
        guard available >= 5 + length else { return nil }
        let payloadStart = offset + 5
        offset = payloadStart + length

        switch tag {
        case UInt8(ascii: "R"):
            guard length == 0 else { throw LiveGuestProtocolError.invalidFrameHeader }
            guard !done else { throw LiveGuestProtocolError.messageAfterDone }
            sawReady = true
            return .ready
        case UInt8(ascii: "D"):
            guard length == 8 else { throw LiveGuestProtocolError.invalidFrameHeader }
            guard sawReady else { throw LiveGuestProtocolError.doneWithoutReady }
            guard !done else { throw LiveGuestProtocolError.messageAfterDone }
            let frames = readUInt64LE(buffer, payloadStart)
            let expected = expectedSequence - 1
            guard frames == expected else {
                throw LiveGuestProtocolError.doneFrameCountMismatch(
                    expected: expected, received: frames)
            }
            done = true
            return .done(frames: frames)
        case UInt8(ascii: "F"):
            guard !done else { throw LiveGuestProtocolError.messageAfterDone }
            guard sawReady else { throw LiveGuestProtocolError.doneWithoutReady }
            let frame = try decodeFrame(start: payloadStart, length: length)
            expectedSequence += 1
            return .frame(frame)
        default:
            throw LiveGuestProtocolError.unknownTag(tag)
        }
    }

    private func decodeFrame(start: Int, length: Int) throws -> LiveGuestFrame {
        guard length >= Self.frameHeader else {
            throw LiveGuestProtocolError.invalidFrameHeader
        }
        let sequence = readUInt64LE(buffer, start)
        guard sequence == expectedSequence else {
            throw LiveGuestProtocolError.unexpectedSequence(
                expected: expectedSequence, received: sequence)
        }
        let width = Int(readUInt32LE(buffer, start + 8))
        let height = Int(readUInt32LE(buffer, start + 12))
        guard (1...Self.maxDimension).contains(width),
              (1...Self.maxDimension).contains(height) else {
            throw LiveGuestProtocolError.invalidFrameHeader
        }
        let presented = readUInt64LE(buffer, start + 16)
        let pixelsStart = start + Self.frameHeader
        let digest = [UInt8](buffer[start + 24..<pixelsStart])
        let expectedBytes = width * height * 4
        guard length == Self.frameHeader + expectedBytes else {
            throw LiveGuestProtocolError.frameByteCountMismatch
        }
        // Keep only the frame's pixels in owned storage so they outlive buffer compaction.
        let pixels = buffer.subdata(in: pixelsStart..<start + length)
        let computed = [UInt8](SHA256.hash(data: pixels))
        guard computed == digest else {
            throw LiveGuestProtocolError.frameDigestMismatch(sequence: sequence)
        }
        return LiveGuestFrame(
            sequence: sequence,
            width: width,
            height: height,
            presentedNanoseconds: presented,
            rgba: pixels,
            sha256: digest
        )
    }

    private mutating func compact() {
        if offset > 1 << 20 || offset == buffer.count {
            buffer.removeSubrange(0..<offset)
            offset = 0
        }
    }

    private func readUInt32LE(_ data: Data, _ index: Int) -> UInt32 {
        var value: UInt32 = 0
        for byte in 0..<4 {
            value |= UInt32(data[index + byte]) << (8 * byte)
        }
        return value
    }

    private func readUInt64LE(_ data: Data, _ index: Int) -> UInt64 {
        var value: UInt64 = 0
        for byte in 0..<8 {
            value |= UInt64(data[index + byte]) << (8 * byte)
        }
        return value
    }
}

// MARK: - Input

/// The 32-bit word the authored-session ABI forwards to the guest.
///
/// Bits 0–5 match `XENORA_INPUT_*` in the native interface header so a guest can
/// interpret them the same way a controller report is interpreted. Bits 6 and 7
/// carry the primary and secondary mouse buttons. The guest ABI has no field for
/// pointer motion, so pointer position is tracked for the host HUD but is not
/// forwarded.
struct LiveGuestInputState: Equatable, Sendable {
    static let right: UInt32 = 1 << 0
    static let left: UInt32 = 1 << 1
    static let up: UInt32 = 1 << 2
    static let down: UInt32 = 1 << 3
    static let actionA: UInt32 = 1 << 4
    static let actionB: UInt32 = 1 << 5
    static let primaryMouse: UInt32 = 1 << 6
    static let secondaryMouse: UInt32 = 1 << 7

    var buttons: UInt32 = 0
    /// Normalized pointer position, for the host HUD only.
    var pointerX: Double = 0.5
    var pointerY: Double = 0.5

    var word: UInt32 { buttons }

    mutating func set(_ bit: UInt32, pressed: Bool) {
        if pressed { buttons |= bit } else { buttons &= ~bit }
    }

    static func fromController(_ snapshot: ControllerSnapshot) -> LiveGuestInputState {
        var state = LiveGuestInputState()
        let buttons = snapshot.buttons
        state.set(right, pressed: buttons & UInt32(XENORA_INPUT_RIGHT) != 0)
        state.set(left, pressed: buttons & UInt32(XENORA_INPUT_LEFT) != 0)
        state.set(up, pressed: buttons & UInt32(XENORA_INPUT_UP) != 0)
        state.set(down, pressed: buttons & UInt32(XENORA_INPUT_DOWN) != 0)
        // Use half travel after dead-zone correction. The D-pad wins per axis.
        if state.buttons & (left | right) == 0 {
            state.set(left, pressed: snapshot.x <= -16384)
            state.set(right, pressed: snapshot.x >= 16384)
        }
        if state.buttons & (up | down) == 0 {
            state.set(down, pressed: snapshot.y <= -16384)
            state.set(up, pressed: snapshot.y >= 16384)
        }
        state.set(actionA, pressed: buttons & UInt32(XENORA_INPUT_ACTION_A) != 0)
        state.set(actionB, pressed: buttons & UInt32(XENORA_INPUT_ACTION_B) != 0)
        return state
    }
}

// MARK: - Statistics

/// Frame statistics measured from the supervisor's monotonic presentation time.
///
/// `framesPerSecond` is the rate at which the guest produced frames over the last
/// second of guest time. It is a cadence measurement, not a display refresh rate,
/// because an authored session only renders when the host supplies input.
struct LiveGuestSessionStats: Equatable, Sendable {
    var frames: UInt64 = 0
    var framesPerSecond: Double = 0
    var lastFrameMilliseconds: Double = 0
    var averageFrameMilliseconds: Double = 0
    var bytesPerFrame: Int = 0
    var totalBytes: UInt64 = 0

    private var samples: [(time: UInt64, bytes: Int)] = []
    private var lastPresentedNanoseconds: UInt64?
    private var intervalTotal: Double = 0
    private var intervalCount: UInt64 = 0

    static func == (lhs: LiveGuestSessionStats, rhs: LiveGuestSessionStats) -> Bool {
        lhs.frames == rhs.frames
            && lhs.framesPerSecond == rhs.framesPerSecond
            && lhs.lastFrameMilliseconds == rhs.lastFrameMilliseconds
            && lhs.averageFrameMilliseconds == rhs.averageFrameMilliseconds
            && lhs.bytesPerFrame == rhs.bytesPerFrame
            && lhs.totalBytes == rhs.totalBytes
    }

    mutating func record(_ frame: LiveGuestFrame) {
        frames = frame.sequence
        bytesPerFrame = frame.byteCount
        totalBytes &+= UInt64(frame.byteCount)

        if let previous = lastPresentedNanoseconds, frame.presentedNanoseconds >= previous {
            let interval = Double(frame.presentedNanoseconds - previous) / 1_000_000
            lastFrameMilliseconds = interval
            intervalTotal += interval
            intervalCount += 1
            averageFrameMilliseconds = intervalTotal / Double(intervalCount)
        }
        lastPresentedNanoseconds = frame.presentedNanoseconds

        samples.append((frame.presentedNanoseconds, frame.byteCount))
        let cutoff = frame.presentedNanoseconds &- min(frame.presentedNanoseconds, 1_000_000_000)
        while let first = samples.first, first.time < cutoff, samples.count > 1 {
            samples.removeFirst()
        }
        if samples.count > 1, let first = samples.first, let last = samples.last,
           last.time > first.time {
            let seconds = Double(last.time - first.time) / 1_000_000_000
            framesPerSecond = Double(samples.count - 1) / seconds
        }
    }

    mutating func reset() {
        self = LiveGuestSessionStats()
    }
}

// MARK: - Resource policy

/// Decides how much decoded and textured data a live session may retain.
///
/// Every Apple Silicon host has unified memory, so the surface samples a shared
/// texture and the host never copies a frame into a discrete-memory staging
/// buffer. The policy keeps exactly one decoded frame and one texture and simply
/// reports the working-set budget the Metal device advertises. If the bounded
/// maximum frame would not fit, a session refuses to start instead of failing
/// mid-frame.
struct LiveGuestResourcePolicy: Equatable, Sendable {
    let physicalMemoryBytes: UInt64
    let recommendedWorkingSetBytes: UInt64?
    let maxRetainedFrames = 1
    let maxRetainedTextures = 1
    let textureStorageIsShared = true

    static func current() -> LiveGuestResourcePolicy {
        let device = MTLCreateSystemDefaultDevice()
        return LiveGuestResourcePolicy(
            physicalMemoryBytes: ProcessInfo.processInfo.physicalMemory,
            recommendedWorkingSetBytes: device.map { UInt64($0.recommendedMaxWorkingSetSize) }
        )
    }

    /// The largest frame the session contract permits.
    static let largestFrameBytes =
        LiveGuestStreamDecoder.maxDimension * LiveGuestStreamDecoder.maxDimension * 4

    var canRetainLargestFrame: Bool {
        guard let recommendedWorkingSetBytes else { return true }
        return UInt64(Self.largestFrameBytes) <= recommendedWorkingSetBytes
    }

    var summary: String {
        let physical = ByteCountFormatter.string(
            fromByteCount: Int64(physicalMemoryBytes), countStyle: .memory)
        let budget = recommendedWorkingSetBytes.map {
            ByteCountFormatter.string(fromByteCount: Int64($0), countStyle: .memory)
        } ?? "unreported"
        return "Unified memory \(physical), Metal working set \(budget); retains "
            + "\(maxRetainedFrames) frame and \(maxRetainedTextures) texture"
    }
}
