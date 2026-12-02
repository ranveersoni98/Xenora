// SPDX-License-Identifier: GPL-3.0-or-later

import AVFoundation
import CoreVideo
import Foundation
import Metal
import Testing
@testable import Xenora

@MainActor
struct VideoMediaPlaybackTests {
    private let bgra = VideoMediaSelection(format: .bgra, matrix: nil)
    private let nv12 = VideoMediaSelection(format: .nv12VideoRange, matrix: .bt709)

    private final class WeakFrameOwner {
        weak var value: ImportedVideoTextures?
        init(_ value: ImportedVideoTextures?) { self.value = value }
    }

    private func temporaryURL() -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("xenora-media-\(UUID().uuidString).mov")
    }

    /// Six original frames, starting at zero and separated by half a second.
    /// No frame reordering is permitted by the fixture encoder.
    private func writeFixture(_ url: URL) async throws {
        let writer = try AVAssetWriter(outputURL: url, fileType: .mov)
        let input = AVAssetWriterInput(mediaType: .video, outputSettings: [
            AVVideoCodecKey: AVVideoCodecType.h264,
            AVVideoWidthKey: 128,
            AVVideoHeightKey: 96,
            AVVideoCompressionPropertiesKey: [AVVideoAllowFrameReorderingKey: false]
        ])
        input.expectsMediaDataInRealTime = false
        let adaptor = AVAssetWriterInputPixelBufferAdaptor(
            assetWriterInput: input,
            sourcePixelBufferAttributes: [kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA]
        )
        try #require(writer.canAdd(input))
        writer.add(input)
        try #require(writer.startWriting())
        writer.startSession(atSourceTime: .zero)
        for index in 0..<6 {
            try await waitUntil { input.isReadyForMoreMediaData }
            var buffer: CVPixelBuffer?
            let status = CVPixelBufferCreate(kCFAllocatorDefault, 128, 96, kCVPixelFormatType_32BGRA, nil, &buffer)
            try #require(status == kCVReturnSuccess)
            let frame = try #require(buffer)
            CVPixelBufferLockBaseAddress(frame, [])
            let base = CVPixelBufferGetBaseAddress(frame)!
            let stride = CVPixelBufferGetBytesPerRow(frame)
            for row in 0..<96 {
                let pixels = base.advanced(by: row * stride).assumingMemoryBound(to: UInt8.self)
                for column in 0..<128 {
                    pixels[column * 4] = UInt8(index * 20)
                    pixels[column * 4 + 1] = UInt8(row)
                    pixels[column * 4 + 2] = UInt8(column)
                    pixels[column * 4 + 3] = 255
                }
            }
            CVPixelBufferUnlockBaseAddress(frame, [])
            try #require(adaptor.append(frame, withPresentationTime: CMTime(value: Int64(index), timescale: 2)))
        }
        writer.endSession(atSourceTime: CMTime(value: 3, timescale: 1))
        input.markAsFinished()
        await writer.finishWriting()
        try #require(writer.status == .completed)
    }

    private func waitUntil(_ condition: () -> Bool) async throws {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: .seconds(10))
        while !condition(), clock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        try #require(condition())
    }

    @Test func generatedMovieCanPauseSeekResumeReachEndAndClose() async throws {
        let url = temporaryURL()
        defer { try? FileManager.default.removeItem(at: url) }
        try await writeFixture(url)
        let model = VideoMediaPlaybackModel()
        defer { model.close() }

        model.open(url, selection: bgra)
        try await waitUntil { model.phase == .paused || model.phase == .failed }
        try #require(model.phase == .paused, "\(model.error ?? "")")
        #expect(model.position == 0)
        #expect(model.duration >= 2.5)
        #expect(model.submittedFrames == 1)
        #expect(model.hardwareDecodeConfirmed)
        #expect(model.currentFrame?.format == .bgra)
        #expect(model.currentFrame?.textures.first?.width == 128)

        model.play()
        #expect(model.phase == .playing)
        model.pause()
        #expect(model.phase == .paused)
        let preview = try #require(model.currentFrame)
        try await Task.sleep(for: .milliseconds(650))
        #expect(model.currentFrame === preview)
        #expect(model.submittedFrames == 1)
        #expect(model.position == 0)

        // The first frame at or after 1.25 seconds is at 1.5 seconds.
        model.seek(to: 1.25)
        try await waitUntil { model.phase == .paused || model.phase == .failed }
        try #require(model.phase == .paused, "\(model.error ?? "")")
        #expect(model.position == 1.5)
        #expect(model.submittedFrames == 1)
        #expect(model.currentFrame !== preview)

        model.play()
        try await waitUntil { model.phase == .ended || model.phase == .failed }
        try #require(model.phase == .ended, "\(model.error ?? "")")
        #expect(model.submittedFrames + model.droppedFrames == 3)
        #expect(model.currentFrame != nil)
        model.restart()
        try await waitUntil { model.phase == .paused || model.phase == .failed }
        try #require(model.phase == .paused, "\(model.error ?? "")")
        #expect(model.position == 0)
        model.close()
        #expect(model.phase == .empty)
        #expect(model.currentFrame == nil)
        #expect(model.url == nil)
        #expect(!model.hardwareDecodeConfirmed)
    }

    @Test func replacementAndCloseRejectStaleWorkerAndRendererCallbacks() async throws {
        let url = temporaryURL()
        defer { try? FileManager.default.removeItem(at: url) }
        try await writeFixture(url)
        let model = VideoMediaPlaybackModel()
        defer { model.close() }

        model.open(url, selection: bgra)
        try await waitUntil { model.phase == .paused || model.phase == .failed }
        try #require(model.phase == .paused, "\(model.error ?? "")")
        let oldGeneration = model.generation
        model.play()
        model.open(url, selection: nv12)
        try await waitUntil { model.phase == .paused || model.phase == .failed }
        try #require(model.phase == .paused, "\(model.error ?? "")")
        #expect(model.generation != oldGeneration)
        #expect(model.currentFrame?.format == .nv12VideoRange)
        #expect(model.currentFrame?.textures.count == 2)
        model.rendererFailed("stale command", generation: oldGeneration)
        #expect(model.phase == .paused)
        #expect(model.error == nil)
        let activeGeneration = model.generation
        model.rendererFailed("active command", generation: activeGeneration)
        #expect(model.phase == .failed)
        #expect(model.currentFrame == nil)
        #expect(model.error == "active command")

        model.open(url, selection: bgra)
        model.close()
        model.open(url, selection: nv12)
        try await waitUntil { model.phase == .paused || model.phase == .failed }
        try #require(model.phase == .paused, "\(model.error ?? "")")
        #expect(model.selection == nv12)
        #expect(model.currentFrame?.format == .nv12VideoRange)
        let releasedOwner = WeakFrameOwner(model.currentFrame)
        let closedGeneration = model.generation
        model.play()
        model.close()
        model.rendererFailed("released command", generation: closedGeneration)
        try await Task.sleep(for: .milliseconds(100))
        #expect(model.phase == .empty)
        #expect(model.currentFrame == nil)
        #expect(releasedOwner.value == nil)
        #expect(model.error == nil)
    }

    @Test func invalidAssetAndMissingMatrixFailExplicitly() async throws {
        let url = temporaryURL()
        defer { try? FileManager.default.removeItem(at: url) }
        try Data("not a movie".utf8).write(to: url)
        let model = VideoMediaPlaybackModel()
        defer { model.close() }
        model.open(url, selection: bgra)
        try await waitUntil { model.phase == .failed }
        #expect(model.currentFrame == nil)
        #expect(model.error != nil)
        model.open(url, selection: .init(format: .nv12VideoRange, matrix: nil))
        try await waitUntil { model.phase == .failed }
        #expect(model.error == VideoMediaError.missingMatrix.localizedDescription)
        #expect(model.currentFrame == nil)
    }
}
