// SPDX-License-Identifier: GPL-3.0-or-later

import AVFoundation
import CoreVideo
import Foundation
import Testing
@testable import Xenora

@MainActor
struct VideoMediaAudioTests {
    private func temporaryURL(_ ext: String) -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("xenora-media-audio-\(UUID().uuidString).\(ext)")
    }

    private func appendInteger<T: FixedWidthInteger>(_ value: T, to data: inout Data) {
        var value = value.littleEndian
        withUnsafeBytes(of: &value) { data.append(contentsOf: $0) }
    }

    private func appendBigEndian<T: FixedWidthInteger>(_ value: T, to data: inout Data) {
        var value = value.bigEndian
        withUnsafeBytes(of: &value) { data.append(contentsOf: $0) }
    }

    // Original signed 16-bit samples exercise the entire PCM range and vary by
    // frame and channel. Integer-to-float conversion uses a power of two, so
    // these expected values are exactly representable in Float32.
    private func signedSample(frame: Int, channel: Int) -> Int16 {
        Int16(truncatingIfNeeded: frame * 173 + channel * 12_347 + 32_768)
    }

    private func expectedSample(frame: Int, channel: Int) -> Float {
        Float(signedSample(frame: frame, channel: channel)) / 32_768
    }

    private func writeWAV(_ url: URL, rate: Int, channels: Int, frames: Int) throws {
        let payloadBytes = frames * channels * 2
        var data = Data("RIFF".utf8)
        appendInteger(UInt32(36 + payloadBytes), to: &data)
        data.append(contentsOf: "WAVEfmt ".utf8)
        appendInteger(UInt32(16), to: &data)
        appendInteger(UInt16(1), to: &data) // WAVE_FORMAT_PCM
        appendInteger(UInt16(channels), to: &data)
        appendInteger(UInt32(rate), to: &data)
        appendInteger(UInt32(rate * channels * 2), to: &data)
        appendInteger(UInt16(channels * 2), to: &data)
        appendInteger(UInt16(16), to: &data)
        data.append(contentsOf: "data".utf8)
        appendInteger(UInt32(payloadBytes), to: &data)
        for frame in 0..<frames {
            for channel in 0..<channels {
                appendInteger(signedSample(frame: frame, channel: channel), to: &data)
            }
        }
        try data.write(to: url)
    }

    // CAFFile.h defines the version-1 header, 32-byte audio description and
    // four-byte edit count. Float + little-endian flags are 1 and 2.
    private func writeCAF(_ url: URL, rate: Int, channels: Int, frames: Int) throws {
        var data = Data("caff".utf8)
        appendBigEndian(UInt16(1), to: &data)
        appendBigEndian(UInt16(0), to: &data)
        data.append(contentsOf: "desc".utf8)
        appendBigEndian(Int64(32), to: &data)
        appendBigEndian(Double(rate).bitPattern, to: &data)
        data.append(contentsOf: "lpcm".utf8)
        appendBigEndian(UInt32(3), to: &data)
        appendBigEndian(UInt32(channels * 4), to: &data)
        appendBigEndian(UInt32(1), to: &data)
        appendBigEndian(UInt32(channels), to: &data)
        appendBigEndian(UInt32(32), to: &data)
        data.append(contentsOf: "data".utf8)
        appendBigEndian(Int64(frames * channels * 4 + 4), to: &data)
        appendBigEndian(UInt32(0), to: &data)
        for frame in 0..<frames {
            for channel in 0..<channels {
                appendInteger(expectedSample(frame: frame, channel: channel).bitPattern, to: &data)
            }
        }
        try data.write(to: url)
    }

    private func checkDecode(_ url: URL, rate: Int, channels: Int, frames: Int, start: Int) async throws {
        let decoder = try await VideoMediaAudioDecoder.load(url: url, startFrame: Int64(start))
        defer { Task { await decoder.close() } }
        #expect(decoder.format.sampleRate == rate)
        #expect(decoder.format.channels == channels)
        #expect(decoder.totalFrames == Int64(frames))
        var cursor = start
        var chunkCount = 0
        while let chunk = try await decoder.nextChunk() {
            try #require(chunkCount < frames)
            try #require(chunk.startFrame == Int64(cursor))
            try #require(chunk.frameCount > 0 && chunk.frameCount <= 8192)
            try #require(chunk.frameCount <= frames - cursor)
            try #require(chunk.interleaved.count == chunk.frameCount * channels)
            let expected = (cursor..<(cursor + chunk.frameCount)).flatMap { frame in
                (0..<channels).map { channel in expectedSample(frame: frame, channel: channel) }
            }
            #expect(chunk.interleaved == expected)
            cursor += chunk.frameCount
            chunkCount += 1
        }
        #expect(cursor == frames)
        if frames - start > 8192 { #expect(chunkCount > 1) }
        #expect(try await decoder.nextChunk() == nil)
        await decoder.close()
        await #expect(throws: VideoMediaAudioDecodeError.closed) { try await decoder.nextChunk() }
    }

    @Test func wavMonoExactSamplesAndSeekTrim() async throws {
        let url = temporaryURL("wav")
        defer { try? FileManager.default.removeItem(at: url) }
        try writeWAV(url, rate: 44_100, channels: 1, frames: 20_003)
        try await checkDecode(url, rate: 44_100, channels: 1, frames: 20_003, start: 0)
        try await checkDecode(url, rate: 44_100, channels: 1, frames: 20_003, start: 8195)
        try await checkDecode(url, rate: 44_100, channels: 1, frames: 20_003, start: 20_003)
    }

    @Test func cafStereoExactInterleavingAndSeekTrim() async throws {
        let url = temporaryURL("caf")
        defer { try? FileManager.default.removeItem(at: url) }
        try writeCAF(url, rate: 48_000, channels: 2, frames: 17_009)
        try await checkDecode(url, rate: 48_000, channels: 2, frames: 17_009, start: 0)
        try await checkDecode(url, rate: 48_000, channels: 2, frames: 17_009, start: 333)
    }

    @Test func invalidLocalAndNonlocalAudioAreRejected() async throws {
        let url = temporaryURL("wav")
        defer { try? FileManager.default.removeItem(at: url) }
        try Data("not audio".utf8).write(to: url)
        await #expect(throws: (any Error).self) { try await VideoMediaAudioDecoder.load(url: url, startFrame: 0) }
        let remote = try #require(URL(string: "https://example.invalid/audio.wav"))
        await #expect(throws: VideoMediaAudioDecodeError.nonLocalAsset) {
            try await VideoMediaAudioDecoder.load(url: remote, startFrame: 0)
        }
        try writeWAV(url, rate: 48_000, channels: 1, frames: 240)
        for start in [Int64(-1), 241] {
            await #expect(throws: VideoMediaAudioDecodeError.invalidTime) {
                try await VideoMediaAudioDecoder.load(url: url, startFrame: start)
            }
        }
    }

    // Remux the original WAV samples without compression into a separately
    // authored H.264 movie. The WAV source and expected values remain independent
    // of VideoMediaAudioDecoder and its choice of AVAssetReader output settings.
    private func writeMovie(_ url: URL, audioURL: URL? = nil) async throws {
        let writer = try AVAssetWriter(outputURL: url, fileType: .mov)
        let input = AVAssetWriterInput(mediaType: .video, outputSettings: [
            AVVideoCodecKey: AVVideoCodecType.h264, AVVideoWidthKey: 32, AVVideoHeightKey: 32,
        ])
        let adaptor = AVAssetWriterInputPixelBufferAdaptor(assetWriterInput: input, sourcePixelBufferAttributes: nil)
        try #require(writer.canAdd(input))
        writer.add(input)

        var audioSource: (reader: AVAssetReader, output: AVAssetReaderTrackOutput, input: AVAssetWriterInput)?
        if let audioURL {
            let asset = AVURLAsset(url: audioURL)
            let tracks = try await asset.loadTracks(withMediaType: .audio)
            let track = try #require(tracks.first)
            let descriptions = try await track.load(.formatDescriptions)
            let description = try #require(descriptions.first)
            let reader = try AVAssetReader(asset: asset)
            let output = AVAssetReaderTrackOutput(track: track, outputSettings: nil)
            try #require(reader.canAdd(output))
            reader.add(output)
            let audioInput = AVAssetWriterInput(mediaType: .audio, outputSettings: nil, sourceFormatHint: description)
            try #require(writer.canAdd(audioInput))
            writer.add(audioInput)
            audioSource = (reader, output, audioInput)
            try #require(reader.startReading())
        }

        try #require(writer.startWriting())
        writer.startSession(atSourceTime: .zero)
        var frame = 0
        let frameCount = 6
        var audioFinished = audioSource == nil
        for _ in 0..<1000 {
            if frame == frameCount && audioFinished { break }
            if frame < frameCount && input.isReadyForMoreMediaData {
                var buffer: CVPixelBuffer?
                try #require(CVPixelBufferCreate(kCFAllocatorDefault, 32, 32, kCVPixelFormatType_32BGRA, nil, &buffer) == kCVReturnSuccess)
                let pixelBuffer = try #require(buffer)
                try #require(CVPixelBufferLockBaseAddress(pixelBuffer, []) == kCVReturnSuccess)
                if let base = CVPixelBufferGetBaseAddress(pixelBuffer) {
                    memset(base, Int32(frame * 17), CVPixelBufferGetBytesPerRow(pixelBuffer) * 32)
                }
                CVPixelBufferUnlockBaseAddress(pixelBuffer, [])
                try #require(adaptor.append(pixelBuffer, withPresentationTime: CMTime(value: Int64(frame), timescale: 30)))
                frame += 1
                if frame == frameCount { input.markAsFinished() }
            }
            if let audioSource, !audioFinished && audioSource.input.isReadyForMoreMediaData {
                if let sample = audioSource.output.copyNextSampleBuffer() {
                    try #require(audioSource.input.append(sample))
                } else {
                    try #require(audioSource.reader.status == .completed)
                    audioSource.input.markAsFinished()
                    audioFinished = true
                }
            }
            try await Task.sleep(for: .milliseconds(1))
        }
        try #require(frame == frameCount && audioFinished)
        writer.endSession(atSourceTime: CMTime(value: Int64(frameCount), timescale: 30))
        await writer.finishWriting()
        try #require(writer.status == .completed)
    }

    @Test func videoWithoutAudioIsRejectedAsMissingTrack() async throws {
        let url = temporaryURL("mov")
        defer { try? FileManager.default.removeItem(at: url) }
        try await writeMovie(url)
        await #expect(throws: VideoMediaAudioDecodeError.missingAudioTrack) {
            try await VideoMediaAudioDecoder.load(url: url, startFrame: 0)
        }
    }

    @Test func movieWithVideoAndPCMDecodesExactAudioAndSeek() async throws {
        let url = temporaryURL("mov")
        let wav = temporaryURL("wav")
        defer {
            try? FileManager.default.removeItem(at: url)
            try? FileManager.default.removeItem(at: wav)
        }
        // Six video frames at 30 fps cover 9,600 frames at 48 kHz.
        try writeWAV(wav, rate: 48_000, channels: 2, frames: 9_600)
        try await writeMovie(url, audioURL: wav)
        let asset = AVURLAsset(url: url)
        #expect(try await asset.loadTracks(withMediaType: .video).count == 1)
        #expect(try await asset.loadTracks(withMediaType: .audio).count == 1)
        try await checkDecode(url, rate: 48_000, channels: 2, frames: 9_600, start: 0)
        try await checkDecode(url, rate: 48_000, channels: 2, frames: 9_600, start: 3201)
    }

}

extension VideoMediaAudioTests {
    private func silentChunk(start: Int64, frames: Int, channels: Int = 2) -> VideoMediaAudioChunk {
        VideoMediaAudioChunk(startFrame: start, frameCount: frames,
                             interleaved: [Float](repeating: 0, count: frames * channels))
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_NATIVE_MEDIA_AUDIO_TESTS"] == "1"))
    func nativeOutputSampleClockQueuePauseDrainAndReset() async throws {
        // These are silent, original buffers scheduled on a real AVAudioEngine.
        // The opt-in test observes the native player's sample clock and playback
        // callbacks, with no speaker waveform or physical latency measurement.
        let rate = 48_000
        let origin: Int64 = 1234
        let output = try VideoMediaAudioOutput(format: VideoMediaAudioFormat(sampleRate: rate, channels: 2), startFrame: origin)
        defer { output.close() }
        #expect(try output.snapshot().sampleFrame == origin)
        #expect(output.availableFrames == rate)
        #expect(output.availableChunks == 64)
        try output.enqueue(silentChunk(start: origin, frames: 24_000))
        try output.enqueue(silentChunk(start: origin + 24_000, frames: 24_000))
        #expect(try output.snapshot().queuedFrames == rate)
        #expect(try output.snapshot().queuedChunks == 2)
        #expect(output.availableFrames == 0)
        #expect(throws: (any Error).self) {
            try output.enqueue(silentChunk(start: origin + Int64(rate), frames: 1))
        }
        #expect(try output.snapshot().queuedFrames == rate)
        try output.play()
        var previous = origin
        for _ in 0..<200 {
            let current = try output.snapshot().sampleFrame
            #expect(current >= previous && current <= origin + Int64(rate))
            previous = current
            if current > origin { break }
            try await Task.sleep(for: .milliseconds(5))
        }
        try #require(previous > origin && previous < origin + Int64(rate))
        #expect(try output.snapshot().outputDeviceID != nil)
        try output.pause()
        let paused = try output.snapshot()
        #expect(!paused.isPlaying)
        #expect(paused.sampleFrame >= previous)
        try await Task.sleep(for: .milliseconds(100))
        #expect(try output.snapshot().sampleFrame == paused.sampleFrame)
        try output.finishInput()
        try output.play()
        previous = paused.sampleFrame
        for _ in 0..<400 {
            let current = try output.snapshot()
            #expect(current.sampleFrame >= previous && current.sampleFrame <= origin + Int64(rate))
            previous = current.sampleFrame
            if current.isDrained { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        let drained = try output.snapshot()
        #expect(drained.sampleFrame == origin + Int64(rate))
        #expect(drained.isDrained)
        #expect(drained.queuedFrames == 0 && drained.queuedChunks == 0)
        #expect(throws: (any Error).self) {
            try output.enqueue(silentChunk(start: drained.sampleFrame, frames: 1))
        }

        try output.reset(to: 0)
        for frame in 0..<64 {
            try output.enqueue(silentChunk(start: Int64(frame), frames: 1))
        }
        #expect(output.availableChunks == 0)
        #expect(throws: (any Error).self) { try output.enqueue(silentChunk(start: 64, frames: 1)) }
        #expect(try output.snapshot().queuedChunks == 64)
        try output.reset(to: 800)
        #expect(try output.snapshot().sampleFrame == 800)
        #expect(output.availableChunks == 64)
        #expect(output.availableFrames == rate)
        #expect(throws: (any Error).self) { try output.enqueue(silentChunk(start: 801, frames: 1)) }
        #expect(throws: (any Error).self) {
            try output.enqueue(VideoMediaAudioChunk(startFrame: 800, frameCount: 1, interleaved: [.nan, 0]))
        }
        #expect(throws: (any Error).self) {
            try output.enqueue(VideoMediaAudioChunk(startFrame: 800, frameCount: 1, interleaved: [0]))
        }
        #expect(try output.snapshot().queuedChunks == 0)

        // Reset while a new generation has native work scheduled. A later
        // completion from the stopped player must leave the replacement queue
        // and timeline untouched.
        try output.enqueue(silentChunk(start: 800, frames: 24_000))
        try output.play()
        try await Task.sleep(for: .milliseconds(30))
        let replacementOrigin: Int64 = 100_003
        try output.reset(to: replacementOrigin)
        try output.enqueue(silentChunk(start: replacementOrigin, frames: 480))
        try await Task.sleep(for: .milliseconds(100))
        let reset = try output.snapshot()
        #expect(reset.sampleFrame == replacementOrigin)
        #expect(!reset.isPlaying && !reset.isDrained)
        #expect(reset.queuedFrames == 480 && reset.queuedChunks == 1)
        try output.finishInput()
        try output.play()
        for _ in 0..<200 {
            if try output.snapshot().isDrained { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        #expect(try output.snapshot().isDrained)
        #expect(try output.snapshot().sampleFrame == replacementOrigin + 480)
        output.close()
        output.close()
        #expect(throws: (any Error).self) { try output.snapshot() }
        #expect(throws: (any Error).self) { try output.play() }
        #expect(throws: (any Error).self) { try output.reset(to: 0) }
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["XENORA_NATIVE_MEDIA_AUDIO_TESTS"] == "1"))
    func nativeOutputStopsClockOnUnderrunAndRebasesRefill() async throws {
        let output = try VideoMediaAudioOutput(format: VideoMediaAudioFormat(sampleRate: 48_000, channels: 2), startFrame: 2048)
        defer { output.close() }
        try output.enqueue(silentChunk(start: 2048, frames: 4800))
        try output.play()
        for _ in 0..<300 {
            if try output.snapshot().underruns == 1 { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        let starved = try output.snapshot()
        #expect(starved.underruns == 1)
        #expect(starved.sampleFrame == 6848)
        #expect(!starved.isPlaying && !starved.isDrained)
        #expect(starved.queuedFrames == 0 && starved.queuedChunks == 0)
        try await Task.sleep(for: .milliseconds(100))
        #expect(try output.snapshot().sampleFrame == 6848)
        try output.enqueue(silentChunk(start: 6848, frames: 4800))
        try output.finishInput()
        for _ in 0..<300 {
            if try output.snapshot().isDrained { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        let drained = try output.snapshot()
        #expect(drained.sampleFrame == 11648)
        #expect(drained.isDrained && drained.underruns == 1)
    }

}
