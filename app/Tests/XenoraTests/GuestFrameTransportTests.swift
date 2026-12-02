// SPDX-License-Identifier: GPL-3.0-or-later
//
// Frame transport into the Guest Presentation renderer: timing history,
// frame validation, and native Metal checks that a frame already encoded keeps
// its own pixels when newer frames arrive before its command buffer runs.
// Run the Metal suite with MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=1.

import Foundation
import Metal
import Testing
@testable import Xenora

private func guestFrame(
    _ size: PixelSize, color: [UInt8], sequence: UInt64 = 1, time: UInt64 = 0, bytes: Int? = nil
) -> LiveGuestFrame {
    var rgba = MetalTestSupport.uniform(color, width: size.width, height: size.height)
    if let bytes { rgba = Array(rgba.prefix(bytes)) + [UInt8](repeating: 0, count: max(0, bytes - rgba.count)) }
    return LiveGuestFrame(
        sequence: sequence, width: size.width, height: size.height, presentedNanoseconds: time,
        rgba: Data(rgba), sha256: [UInt8](repeating: UInt8(truncatingIfNeeded: sequence), count: 32))
}

struct FrameTimingHistoryTests {
    @Test func emptyHistoryHasNoSummary() {
        #expect(FrameTimingHistory(capacity: 4).summary == nil)
    }

    @Test func nearestRankPercentiles() throws {
        var history = FrameTimingHistory(capacity: 16)
        for value in 1...10 { history.append(Double(value)) }
        let summary = try #require(history.summary)
        // Nearest rank: the 50th percentile of 10 samples is the 5th smallest,
        // the 95th is the 10th.
        #expect(summary == FrameTimingSummary(
            count: 10, medianMilliseconds: 5, p95Milliseconds: 10, maximumMilliseconds: 10))
    }

    @Test func onlyTheNewestSamplesAreKept() throws {
        var history = FrameTimingHistory(capacity: 4)
        for value in 1...6 { history.append(Double(value)) }
        let summary = try #require(history.summary)
        // 3, 4, 5, 6 remain: median is the 2nd smallest, p95 the 4th.
        #expect(summary == FrameTimingSummary(
            count: 4, medianMilliseconds: 4, p95Milliseconds: 6, maximumMilliseconds: 6))
    }

    @Test func negativeAndNonFiniteSamplesAreIgnored() {
        var history = FrameTimingHistory(capacity: 4)
        let invalid: [Double] = [-1, .nan, .infinity, -.infinity]
        for value in invalid { history.append(value) }
        #expect(history.count == 0)
        history.append(0)
        #expect(history.count == 1)
    }
}

struct GuestFrameValidationTests {
    @Test(arguments: [PixelSize(width: 0, height: 4), PixelSize(width: 4, height: -1),
                      PixelSize(width: 16_385, height: 1)])
    func impossibleSizesAreRejected(size: PixelSize) {
        let frame = LiveGuestFrame(
            sequence: 1, width: size.width, height: size.height, presentedNanoseconds: 0,
            rgba: Data(), sha256: [])
        #expect(throws: GuestFrameError.invalidDimensions(width: size.width, height: size.height)) {
            try frame.validateForUpload()
        }
    }

    @Test(arguments: [63, 65, 0])
    func byteCountMustMatchTheSize(bytes: Int) {
        let frame = guestFrame(PixelSize(width: 4, height: 4), color: [1, 2, 3, 4], bytes: bytes)
        #expect(throws: GuestFrameError.byteCountMismatch(expected: 64, actual: bytes)) {
            try frame.validateForUpload()
        }
    }

    @Test func restartedSessionsGiveDistinctIdentities() {
        let first = guestFrame(PixelSize(width: 1, height: 1), color: [0, 0, 0, 255], sequence: 1, time: 100)
        let restarted = guestFrame(PixelSize(width: 1, height: 1), color: [0, 0, 0, 255], sequence: 1, time: 200)
        #expect(first.identity != restarted.identity)
        #expect(first.identity == first.identity)
    }
}

@MainActor
@Suite(.enabled(if: MTLCreateSystemDefaultDevice() != nil, "needs a Metal device"))
struct GuestFrameTransportTests {
    let device: MTLDevice
    let queue: MTLCommandQueue
    let renderer: GuestSurfaceRenderer

    let red: [UInt8] = [255, 0, 0, 255]
    let green: [UInt8] = [0, 255, 0, 255]
    let blue: [UInt8] = [0, 0, 255, 255]
    let white: [UInt8] = [255, 255, 255, 255]

    init() throws {
        device = try #require(MTLCreateSystemDefaultDevice())
        queue = try #require(device.makeCommandQueue())
        renderer = try GuestSurfaceRenderer(device: device)
        renderer.scaling = .off
    }

    /// Encodes a presentation into a fresh 8×8 BGRA8 target without committing.
    private func encode() throws -> (command: MTLCommandBuffer, target: MTLTexture) {
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm, width: 8, height: 8, mipmapped: false)
        descriptor.usage = [.renderTarget]
        descriptor.storageMode = .shared
        let target = try #require(device.makeTexture(descriptor: descriptor))
        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = target
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        let command = try #require(queue.makeCommandBuffer())
        renderer.encodePresentation(
            into: pass, target: PixelSize(width: 8, height: 8), commandBuffer: command, liveResize: false)
        return (command, target)
    }

    private func finish(_ commands: [MTLCommandBuffer]) {
        for command in commands { command.commit() }
        for command in commands {
            command.waitUntilCompleted()
            #expect(command.status == .completed, "\(String(describing: command.error))")
        }
    }

    /// The center pixel of a BGRA8 target, returned in RGBA order.
    private func center(_ target: MTLTexture) throws -> [UInt8] {
        let bgra = MetalTestSupport.pixel(try MetalTestSupport.readBytes(target, queue: queue), width: 8, x: 4, y: 4)
        return [bgra[2], bgra[1], bgra[0], bgra[3]]
    }

    private let size = PixelSize(width: 8, height: 8)

    @Test func aFrameEncodedEarlierKeepsItsPixelsWhenANewerFrameArrives() throws {
        #expect(renderer.update(frame: guestFrame(size, color: red, sequence: 1)))
        let first = try encode()
        #expect(renderer.update(frame: guestFrame(size, color: blue, sequence: 2)))
        let second = try encode()
        // Neither command buffer has run yet; both run now.
        finish([first.command, second.command])
        #expect(try center(first.target) == red)
        #expect(try center(second.target) == blue)
        #expect(renderer.transport.shown == 2)
        #expect(renderer.transport.waitsForFreeTexture == 0)
    }

    @Test func aFrameWaitsWhileEveryOtherTextureIsInUse() throws {
        var pending: [MTLCommandBuffer] = []
        var targets: [MTLTexture] = []
        for (sequence, color) in [red, green, blue].enumerated() {
            renderer.update(frame: guestFrame(size, color: color, sequence: UInt64(sequence + 1)))
            let encoded = try encode()
            pending.append(encoded.command)
            targets.append(encoded.target)
        }
        // Three uncommitted buffers hold all three textures. A fourth frame
        // cannot be written anywhere, so the newest drawn frame is drawn again.
        renderer.update(frame: guestFrame(size, color: white, sequence: 4))
        let fourth = try encode()
        #expect(renderer.hasPendingFrame)
        #expect(renderer.transport.waitsForFreeTexture == 1)
        finish(pending + [fourth.command])
        #expect(try targets.map(center) == [red, green, blue])
        #expect(try center(fourth.target) == blue)

        // Once those buffers complete, the waiting frame is uploaded.
        let fifth = try encode()
        finish([fifth.command])
        #expect(!renderer.hasPendingFrame)
        #expect(try center(fifth.target) == white)
        #expect(renderer.transport.shown == 4)
        #expect(renderer.uploadTextureAllocations == 3)
    }

    @Test func theNewestFrameReplacesOneStillWaiting() throws {
        renderer.update(frame: guestFrame(size, color: red, sequence: 1))
        renderer.update(frame: guestFrame(size, color: green, sequence: 2))
        let encoded = try encode()
        finish([encoded.command])
        #expect(try center(encoded.target) == green)
        #expect(renderer.transport.received == 2)
        #expect(renderer.transport.superseded == 1)
        #expect(renderer.transport.shown == 1)
    }

    @Test func aFrameAlreadyAcceptedIsIgnored() {
        let frame = guestFrame(size, color: red, sequence: 7)
        #expect(renderer.update(frame: frame))
        #expect(!renderer.update(frame: frame))
        #expect(renderer.transport.received == 1)
        #expect(renderer.transport.superseded == 0)
    }

    @Test func aMalformedFrameIsRejectedAndThePreviousFrameStays() throws {
        renderer.update(frame: guestFrame(size, color: red, sequence: 1))
        let first = try encode()
        finish([first.command])

        let short = guestFrame(size, color: blue, sequence: 2, bytes: 100)
        #expect(!renderer.update(frame: short))
        #expect(renderer.transport.rejected == 1)
        #expect(renderer.transport.lastRejection?.contains("carried 100 bytes where its size requires 256") == true)

        let again = try encode()
        finish([again.command])
        #expect(try center(again.target) == red)
        #expect(renderer.transport.shown == 1)
    }

    @Test func texturesAreReusedAndReallocatedOnlyForANewSize() throws {
        var sequence: UInt64 = 0
        func show(_ frameSize: PixelSize, _ color: [UInt8]) throws -> MTLTexture {
            sequence += 1
            renderer.update(frame: guestFrame(frameSize, color: color, sequence: sequence))
            let encoded = try encode()
            finish([encoded.command])
            return encoded.target
        }
        for _ in 0..<10 { _ = try show(size, red) }
        let settled = renderer.uploadTextureAllocations
        #expect((1...GuestFrameUploadRing.defaultSlotCount).contains(settled))
        _ = try show(size, green)
        #expect(renderer.uploadTextureAllocations == settled)

        // A new size replaces only the texture the frame is written into.
        let larger = PixelSize(width: 16, height: 16)
        let target = try show(larger, blue)
        #expect(renderer.uploadTextureAllocations == settled + 1)
        #expect(try center(target) == blue)
        for _ in 0..<10 { _ = try show(larger, blue) }
        #expect(renderer.uploadTextureAllocations <= settled + GuestFrameUploadRing.defaultSlotCount)
        // No more than three textures stay allocated, none larger than 16×16.
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .rgba8Unorm, width: 16, height: 16, mipmapped: false)
        descriptor.usage = [.shaderRead]
        descriptor.storageMode = .shared
        let reference = try #require(device.makeTexture(descriptor: descriptor))
        #expect(renderer.transport.uploadTextureBytes > 0)
        #expect(renderer.transport.uploadTextureBytes
            <= GuestFrameUploadRing.defaultSlotCount * reference.allocatedSize)
    }

    @Test func resettingStatisticsClearsCountsButKeepsTheFrame() throws {
        renderer.update(frame: guestFrame(size, color: red, sequence: 1))
        renderer.update(frame: guestFrame(size, color: green, sequence: 2))
        finish([try encode().command])
        renderer.resetStatistics()
        #expect(renderer.transport.received == 0)
        #expect(renderer.transport.shown == 0)
        #expect(renderer.transport.superseded == 0)
        let encoded = try encode()
        finish([encoded.command])
        #expect(try center(encoded.target) == green)
    }
}
