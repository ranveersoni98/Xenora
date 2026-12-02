// SPDX-License-Identifier: GPL-3.0-or-later
//
// Moving decoded guest frames into Metal textures without racing the GPU.
//
// Guest frames arrive as CPU bytes. `MTLTexture.replace` writes a shared
// texture immediately, and Metal does not order that CPU write against GPU
// work already submitted, so overwriting a texture an earlier command buffer
// still samples can change what that command buffer draws. The upload ring
// therefore writes a frame only into a texture that every command buffer
// sampling it has finished with. When no such texture exists, the frame waits
// and the window keeps drawing the previous one.
//
// The ring holds at most `slotCount` textures, each sized to the frame last
// written into it. A frame that arrives while another is still waiting
// replaces it, so the window always shows the newest frame and never queues.

import Foundation
import Metal

enum GuestFrameError: Error, Equatable, LocalizedError {
    case invalidDimensions(width: Int, height: Int)
    case byteCountMismatch(expected: Int, actual: Int)

    var errorDescription: String? {
        switch self {
        case let .invalidDimensions(width, height):
            "A guest frame of \(width)×\(height) pixels was rejected: each side must be 1 to \(PresentationScalingPlan.maxOutputDimension) pixels."
        case let .byteCountMismatch(expected, actual):
            "A guest frame carried \(actual) bytes where its size requires \(expected); it was rejected."
        }
    }
}

extension LiveGuestFrame {
    /// Distinguishes frames across sessions, which restart their sequence
    /// numbers.
    struct Identity: Equatable, Sendable {
        let sequence: UInt64
        let presentedNanoseconds: UInt64
        let sha256: [UInt8]
    }

    var identity: Identity {
        Identity(sequence: sequence, presentedNanoseconds: presentedNanoseconds, sha256: sha256)
    }

    /// Checks the frame describes a tightly packed RGBA8 image before any
    /// byte is copied. The stream decoder checks the same, but the renderer
    /// does not rely on its caller for memory safety.
    func validateForUpload() throws(GuestFrameError) {
        let limit = PresentationScalingPlan.maxOutputDimension
        guard (1...limit).contains(width), (1...limit).contains(height) else {
            throw .invalidDimensions(width: width, height: height)
        }
        guard rgba.count == byteCount else {
            throw .byteCountMismatch(expected: byteCount, actual: rgba.count)
        }
    }
}

/// A bounded set of shared RGBA8 textures that guest frames are uploaded into.
/// Not thread-safe: use one ring from one isolation domain.
final class GuestFrameUploadRing {
    static let defaultSlotCount = 3

    private struct Slot {
        var texture: MTLTexture?
        var size = PixelSize(width: 0, height: 0)
        /// Command buffers that sample this slot and may not have finished.
        var uses: [MTLCommandBuffer] = []
    }

    private let device: MTLDevice
    private var slots: [Slot]
    private(set) var currentIndex: Int?
    /// Textures allocated over the ring's lifetime.
    private(set) var textureAllocations = 0

    init(device: MTLDevice, slotCount: Int = GuestFrameUploadRing.defaultSlotCount) {
        precondition(slotCount >= 2, "the ring needs a slot to write while another is shown")
        self.device = device
        self.slots = Array(repeating: Slot(), count: slotCount)
    }

    var slotCount: Int { slots.count }

    /// The texture holding the newest uploaded frame.
    var currentTexture: MTLTexture? { currentIndex.flatMap { slots[$0].texture } }
    var currentSize: PixelSize? { currentIndex.map { slots[$0].size } }

    /// Bytes Metal allocated for the ring's textures.
    var allocatedBytes: Int { slots.reduce(0) { $0 + ($1.texture?.allocatedSize ?? 0) } }

    /// Writes `frame` into a slot that no unfinished command buffer samples and
    /// makes it current. Returns `false`, writing nothing, when every slot
    /// other than the current one is still in use.
    func upload(_ frame: LiveGuestFrame) throws(GuestFrameError) -> Bool {
        try frame.validateForUpload()
        guard let index = slots.indices.first(where: { $0 != currentIndex && isIdle($0) }) else {
            return false
        }
        let size = PixelSize(width: frame.width, height: frame.height)
        if slots[index].texture == nil || slots[index].size != size {
            let descriptor = MTLTextureDescriptor.texture2DDescriptor(
                pixelFormat: .rgba8Unorm, width: size.width, height: size.height, mipmapped: false)
            descriptor.usage = [.shaderRead]
            // Apple Silicon has unified memory, so the CPU writes the texture's
            // backing store directly. Keep a managed path for a device without
            // unified memory rather than read stale texels there.
            descriptor.storageMode = device.hasUnifiedMemory ? .shared : .managed
            guard let texture = device.makeTexture(descriptor: descriptor) else { return false }
            texture.label = "Xenora guest frame \(index)"
            slots[index].texture = texture
            slots[index].size = size
            textureAllocations += 1
        }
        guard let texture = slots[index].texture else { return false }
        frame.rgba.withUnsafeBytes { bytes in
            guard let base = bytes.baseAddress else { return }
            texture.replace(
                region: MTLRegionMake2D(0, 0, size.width, size.height),
                mipmapLevel: 0,
                withBytes: base,
                bytesPerRow: size.width * 4)
        }
        currentIndex = index
        return true
    }

    /// Records that `commandBuffer` samples the current slot. The slot is not
    /// written again until that buffer completes or fails, so the buffer must
    /// be committed.
    func markCurrentUsed(by commandBuffer: MTLCommandBuffer) {
        guard let currentIndex else { return }
        prune(currentIndex)
        slots[currentIndex].uses.append(commandBuffer)
    }

    /// Whether any slot other than the current one can be written now.
    var hasWritableSlot: Bool {
        slots.indices.contains { $0 != currentIndex && isIdle($0) }
    }

    private func isIdle(_ index: Int) -> Bool {
        prune(index)
        return slots[index].uses.isEmpty
    }

    private func prune(_ index: Int) {
        slots[index].uses.removeAll { $0.status == .completed || $0.status == .error }
    }
}

/// Frame counts and display timing for one Guest Presentation session.
struct GuestFrameTransportStatistics: Equatable, Sendable {
    /// Distinct frames handed to the renderer.
    var received = 0
    /// Frames uploaded and drawn at least once.
    var shown = 0
    /// Frames replaced by a newer one before they could be uploaded.
    var superseded = 0
    /// Frames refused because their size or byte count was malformed.
    var rejected = 0
    var lastRejection: String?
    /// Draws that found every other upload texture still in use and kept
    /// showing the previous frame.
    var waitsForFreeTexture = 0
    /// Drawables the system reported as never shown (`presentedTime` of zero).
    var presentationsNotDisplayed = 0
    /// From the renderer receiving a frame to the system reporting it on screen.
    var displayLatency: FrameTimingSummary?
    /// Bytes allocated for upload textures.
    var uploadTextureBytes = 0
}

struct FrameTimingSummary: Equatable, Sendable {
    var count: Int
    var medianMilliseconds: Double
    var p95Milliseconds: Double
    var maximumMilliseconds: Double
}

/// The most recent `capacity` timing samples, in milliseconds.
struct FrameTimingHistory: Equatable, Sendable {
    let capacity: Int
    private var samples: [Double] = []
    private var next = 0

    init(capacity: Int) {
        precondition(capacity > 0)
        self.capacity = capacity
        samples.reserveCapacity(capacity)
    }

    var count: Int { samples.count }

    /// Adds a sample, dropping the oldest once full. Negative and non-finite
    /// values are ignored: they come from clock disagreement, not from time.
    mutating func append(_ milliseconds: Double) {
        guard milliseconds.isFinite, milliseconds >= 0 else { return }
        if samples.count < capacity {
            samples.append(milliseconds)
        } else {
            samples[next] = milliseconds
        }
        next = (next + 1) % capacity
    }

    /// Nearest-rank percentiles over the retained samples.
    var summary: FrameTimingSummary? {
        guard !samples.isEmpty else { return nil }
        let sorted = samples.sorted()
        func rank(_ fraction: Double) -> Double {
            sorted[max(0, Int((fraction * Double(sorted.count)).rounded(.up)) - 1)]
        }
        return FrameTimingSummary(
            count: sorted.count,
            medianMilliseconds: rank(0.5),
            p95Milliseconds: rank(0.95),
            maximumMilliseconds: sorted[sorted.count - 1])
    }
}
