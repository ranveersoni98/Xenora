// SPDX-License-Identifier: GPL-3.0-or-later

import AVFoundation
import CoreMedia
import Foundation

struct VideoMediaAudioFormat: Sendable, Equatable {
    let sampleRate: Int
    let channels: Int
}

struct VideoMediaAudioChunk: Sendable, Equatable {
    let startFrame: Int64
    let frameCount: Int
    let interleaved: [Float]
}

enum VideoMediaAudioDecodeError: Error, Equatable {
    case nonLocalAsset
    case protectedContent
    case missingAudioTrack
    case unsupportedFormat
    case invalidTime
    case invalidSampleLayout
    case discontinuousTimeline
    case invalidPCM
    case readerFailed
    case closed
}

/// Decodes one local track to native-rate, interleaved Float32 PCM. The
/// reader and sample buffers stay within this actor. A seek replays from
/// the beginning and discards precisely the requested number of frames.
actor VideoMediaAudioDecoder {
    nonisolated let format: VideoMediaAudioFormat
    nonisolated let totalFrames: Int64

    private static let maximumDuration = CMTime(value: 600, timescale: 1)
    private static let maximumChunkFrames = 8_192
    private let reader: AVAssetReader
    private let output: AVAssetReaderTrackOutput
    private let startFrame: Int64
    private let assetURL: URL
    private var accessingSecurityScope: Bool
    private var decodedFrames: Int64 = 0
    private var ended = false
    private var closed = false

    private init(reader: AVAssetReader, output: AVAssetReaderTrackOutput,
                 format: VideoMediaAudioFormat, totalFrames: Int64, startFrame: Int64,
                 assetURL: URL, accessingSecurityScope: Bool) {
        self.reader = reader
        self.output = output
        self.format = format
        self.totalFrames = totalFrames
        self.startFrame = startFrame
        self.assetURL = assetURL
        self.accessingSecurityScope = accessingSecurityScope
    }

    deinit {
        if accessingSecurityScope { assetURL.stopAccessingSecurityScopedResource() }
    }

    static func load(url: URL, startFrame: Int64 = 0) async throws -> VideoMediaAudioDecoder {
        guard url.isFileURL else { throw VideoMediaAudioDecodeError.nonLocalAsset }
        let accessed = url.startAccessingSecurityScopedResource()
        var transferred = false
        defer { if accessed && !transferred { url.stopAccessingSecurityScopedResource() } }
        let asset = AVURLAsset(url: url)
        let protectedContent = try await asset.load(.hasProtectedContent)
        guard !protectedContent else {
            throw VideoMediaAudioDecodeError.protectedContent
        }
        guard let track = try await asset.loadTracks(withMediaType: .audio).first else {
            throw VideoMediaAudioDecodeError.missingAudioTrack
        }
        let descriptions = try await track.load(.formatDescriptions)
        guard descriptions.count == 1, let description = descriptions.first,
              let stream = CMAudioFormatDescriptionGetStreamBasicDescription(description)?.pointee,
              stream.mSampleRate.isFinite, stream.mSampleRate >= 8_000, stream.mSampleRate <= 192_000,
              stream.mSampleRate.rounded(.towardZero) == stream.mSampleRate,
              stream.mChannelsPerFrame == 1 || stream.mChannelsPerFrame == 2 else {
            throw VideoMediaAudioDecodeError.unsupportedFormat
        }
        let format = VideoMediaAudioFormat(sampleRate: Int(stream.mSampleRate),
                                           channels: Int(stream.mChannelsPerFrame))
        let range = try await track.load(.timeRange)
        guard range.isValid, range.start == .zero,
              range.duration.isNumeric, range.duration.epoch == 0,
              range.duration > .zero, range.duration <= maximumDuration else {
            throw VideoMediaAudioDecodeError.invalidTime
        }
        let totalFrames = try frameIndex(range.duration, rate: format.sampleRate)
        guard totalFrames > 0, startFrame >= 0, startFrame <= totalFrames else {
            throw VideoMediaAudioDecodeError.invalidTime
        }
        try Task.checkCancellation()

        let reader = try AVAssetReader(asset: asset)
        let settings: [String: Any] = [
            AVFormatIDKey: kAudioFormatLinearPCM,
            AVSampleRateKey: Double(format.sampleRate),
            AVNumberOfChannelsKey: format.channels,
            AVLinearPCMBitDepthKey: 32,
            AVLinearPCMIsFloatKey: true,
            AVLinearPCMIsBigEndianKey: false,
            AVLinearPCMIsNonInterleaved: false,
        ]
        let output = AVAssetReaderTrackOutput(track: track, outputSettings: settings)
        guard reader.canAdd(output) else { throw VideoMediaAudioDecodeError.readerFailed }
        reader.add(output)
        guard reader.startReading() else { throw VideoMediaAudioDecodeError.readerFailed }
        let decoder = VideoMediaAudioDecoder(reader: reader, output: output, format: format,
                                             totalFrames: totalFrames, startFrame: startFrame,
                                             assetURL: url, accessingSecurityScope: accessed)
        transferred = true
        return decoder
    }

    func nextChunk() throws -> VideoMediaAudioChunk? {
        guard !closed else { throw VideoMediaAudioDecodeError.closed }
        if ended { return nil }
        do {
            while true {
                try Task.checkCancellation()
                guard let sample = output.copyNextSampleBuffer() else {
                    guard reader.status == .completed else { throw VideoMediaAudioDecodeError.readerFailed }
                    guard decodedFrames == totalFrames else { throw VideoMediaAudioDecodeError.discontinuousTimeline }
                    ended = true
                    return nil
                }
                let chunk = try decode(sample)
                let end = chunk.startFrame + Int64(chunk.frameCount)
                decodedFrames = end
                if end <= startFrame { continue }
                let discarded = Int(max(0, startFrame - chunk.startFrame))
                if discarded == 0 { return chunk }
                return VideoMediaAudioChunk(
                    startFrame: startFrame, frameCount: chunk.frameCount - discarded,
                    interleaved: Array(chunk.interleaved.dropFirst(discarded * format.channels))
                )
            }
        } catch {
            close()
            throw error
        }
    }

    func close() {
        guard !closed else { return }
        reader.cancelReading()
        closed = true
        if accessingSecurityScope {
            assetURL.stopAccessingSecurityScopedResource()
            accessingSecurityScope = false
        }
    }

    /// Round absolute timestamps to the nearest native sample frame. Each
    /// timestamp is converted independently so rounding cannot accumulate.
    private static func frameIndex(_ time: CMTime, rate: Int) throws -> Int64 {
        guard time.isNumeric, time.epoch == 0, time >= .zero, time <= maximumDuration else {
            throw VideoMediaAudioDecodeError.invalidTime
        }
        let converted = CMTimeConvertScale(time, timescale: CMTimeScale(rate), method: .roundHalfAwayFromZero)
        guard converted.isNumeric, converted.value >= 0 else { throw VideoMediaAudioDecodeError.invalidTime }
        return converted.value
    }

    private func decode(_ sample: CMSampleBuffer) throws -> VideoMediaAudioChunk {
        let count = CMSampleBufferGetNumSamples(sample)
        let bytesPerFrame = format.channels * MemoryLayout<Float>.size
        guard count > 0, count <= Self.maximumChunkFrames, CMSampleBufferDataIsReady(sample),
              let description = CMSampleBufferGetFormatDescription(sample),
              let stream = CMAudioFormatDescriptionGetStreamBasicDescription(description)?.pointee,
              stream.mFormatID == kAudioFormatLinearPCM,
              stream.mSampleRate == Double(format.sampleRate),
              Int(stream.mChannelsPerFrame) == format.channels,
              stream.mBitsPerChannel == 32,
              Int(stream.mBytesPerFrame) == bytesPerFrame,
              stream.mFramesPerPacket == 1, Int(stream.mBytesPerPacket) == bytesPerFrame,
              stream.mFormatFlags & (kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked)
                  == (kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked),
              stream.mFormatFlags & (kAudioFormatFlagIsBigEndian | kAudioFormatFlagIsNonInterleaved) == 0,
              let block = CMSampleBufferGetDataBuffer(sample),
              CMSampleBufferGetTotalSampleSize(sample) == count * bytesPerFrame,
              CMBlockBufferGetDataLength(block) == count * bytesPerFrame else {
            throw VideoMediaAudioDecodeError.invalidSampleLayout
        }
        let presentationTime = CMSampleBufferGetPresentationTimeStamp(sample)
        let start = try Self.frameIndex(presentationTime, rate: format.sampleRate)
        let end = start + Int64(count)
        let duration = CMSampleBufferGetDuration(sample)
        let outputStart = try Self.frameIndex(CMSampleBufferGetOutputPresentationTimeStamp(sample), rate: format.sampleRate)
        let outputDuration = CMSampleBufferGetOutputDuration(sample)
        guard start == decodedFrames, end <= totalFrames,
              decodedFrames != 0 || presentationTime == .zero,
              duration.isNumeric, duration.epoch == 0, duration > .zero,
              try Self.frameIndex(CMTimeAdd(presentationTime, duration), rate: format.sampleRate) == end,
              outputStart == start, outputDuration == duration else {
            throw VideoMediaAudioDecodeError.discontinuousTimeline
        }
        let frameDuration = CMTime(value: 1, timescale: CMTimeScale(format.sampleRate))
        var timing = CMSampleTimingInfo(duration: .invalid, presentationTimeStamp: .invalid, decodeTimeStamp: .invalid)
        var timingCount = 0
        guard CMSampleBufferGetSampleTimingInfoArray(sample, entryCount: 1, arrayToFill: &timing,
                                                     entriesNeededOut: &timingCount) == noErr,
              timingCount == 1, timing.duration == frameDuration,
              timing.presentationTimeStamp == presentationTime else {
            throw VideoMediaAudioDecodeError.discontinuousTimeline
        }
        for index in 0..<count {
            guard CMSampleBufferGetSampleSize(sample, at: index) == bytesPerFrame else {
                throw VideoMediaAudioDecodeError.invalidSampleLayout
            }
        }
        var pcm = [Float](repeating: 0, count: count * format.channels)
        let status = try pcm.withUnsafeMutableBytes { bytes in
            guard let destination = bytes.baseAddress else { throw VideoMediaAudioDecodeError.invalidSampleLayout }
            return CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: bytes.count, destination: destination)
        }
        guard status == noErr else { throw VideoMediaAudioDecodeError.invalidSampleLayout }
        guard pcm.allSatisfy(\.isFinite) else { throw VideoMediaAudioDecodeError.invalidPCM }
        return VideoMediaAudioChunk(startFrame: start, frameCount: count, interleaved: pcm)
    }
}
