// SPDX-License-Identifier: GPL-3.0-or-later

import AVFoundation
import CoreMedia
import CoreVideo
import Foundation
import VideoToolbox

enum VideoHardwareDecodeError: Error, Equatable {
    case nonLocalAsset
    case missingVideoTrack
    case unsupportedFormat
    case invalidDimensions
    case readerFailed
    case sessionCreationFailed(OSStatus)
    case decoderPropertyFailed(OSStatus)
    case hardwareDecoderUnavailable
    case formatChanged
    case unexpectedSampleCount(Int)
    case tooManyMarkers
    case unreadyCompressedBuffer
    case compressedBufferTooLarge
    case unexpectedCallbackCount
    case invalidPresentationTime
    case decodeFailed(OSStatus)
    case frameDropped
    case unexpectedOutputFormat
    case closed
}

/// Immutable frame ownership crossing from the decoder actor. The pixel
/// buffer must be used read-only by clients; VideoToolbox can share its storage.
struct HardwareVideoFrame: @unchecked Sendable {
    let pixelBuffer: CVPixelBuffer
    let presentationTime: CMTime
    let duration: CMTime
    /// This is the live decoder property queried after successful decoding.
    let usingHardwareAcceleratedDecoder: Bool
}

/// The VideoToolbox callback can run on a decoder thread. The lock protects
/// the retained callback result until the synchronous decode call returns.
private final class VideoDecodeCompletion: @unchecked Sendable {
    struct Result {
        let status: OSStatus
        let flags: VTDecodeInfoFlags
        let frame: HardwareVideoFrameData?
    }

    struct HardwareVideoFrameData {
        let pixelBuffer: CVPixelBuffer
        let presentationTime: CMTime
        let duration: CMTime
    }

    private let lock = NSLock()
    private var results = 0
    private var result: Result?

    func store(status: OSStatus, flags: VTDecodeInfoFlags, image: CVPixelBuffer?, pts: CMTime, duration: CMTime) {
        lock.withLock {
            results += 1
            guard results == 1 else { return }
            result = Result(status: status, flags: flags, frame: image.map {
                HardwareVideoFrameData(pixelBuffer: $0, presentationTime: pts, duration: duration)
            })
        }
    }

    func read() -> Result? {
        lock.withLock { results == 1 ? result : nil }
    }
}

/// Invalidates the session when the actor closes or its last owner is released.
private final class VideoDecompressionSessionOwner {
    let session: VTDecompressionSession

    init(_ session: VTDecompressionSession) {
        self.session = session
    }

    deinit {
        VTDecompressionSessionInvalidate(session)
    }
}

/// A bounded native H.264 decoder for one local track. Compressed samples are
/// pulled in decode order and decoded synchronously. It does not schedule
/// presentation, reorder frames or attempt a software fallback.
actor VideoHardwareDecoder {
    private let reader: AVAssetReader
    private let output: AVAssetReaderTrackOutput
    private let formatDescription: CMFormatDescription
    private let pixelFormat: VideoPixelFormat
    private let width: Int
    private let height: Int
    private var sessionOwner: VideoDecompressionSessionOwner?
    private var ended = false

    private init(reader: AVAssetReader, output: AVAssetReaderTrackOutput, formatDescription: CMFormatDescription,
                 pixelFormat: VideoPixelFormat, width: Int, height: Int, session: VTDecompressionSession) {
        self.reader = reader
        self.output = output
        self.formatDescription = formatDescription
        self.pixelFormat = pixelFormat
        self.width = width
        self.height = height
        self.sessionOwner = VideoDecompressionSessionOwner(session)
    }

    static func load(url: URL, pixelFormat: VideoPixelFormat = .nv12VideoRange) async throws -> VideoHardwareDecoder {
        guard url.isFileURL else { throw VideoHardwareDecodeError.nonLocalAsset }
        let asset = AVURLAsset(url: url)
        guard let track = try await asset.loadTracks(withMediaType: .video).first else {
            throw VideoHardwareDecodeError.missingVideoTrack
        }
        let formats = try await track.load(.formatDescriptions)
        guard formats.count == 1, let format = formats.first,
              CMFormatDescriptionGetMediaSubType(format) == kCMVideoCodecType_H264 else {
            throw VideoHardwareDecodeError.unsupportedFormat
        }
        let dimensions = CMVideoFormatDescriptionGetDimensions(format)
        guard dimensions.width > 0, dimensions.height > 0,
              dimensions.width <= 4096, dimensions.height <= 4096 else {
            throw VideoHardwareDecodeError.invalidDimensions
        }
        let reader = try AVAssetReader(asset: asset)
        // A nil output settings dictionary returns the track's compressed samples.
        let output = AVAssetReaderTrackOutput(track: track, outputSettings: nil)
        guard reader.canAdd(output) else { throw VideoHardwareDecodeError.readerFailed }
        reader.add(output)
        let specification = [kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder as String: true] as CFDictionary
        let attributes = [
            kCVPixelBufferPixelFormatTypeKey as String: pixelFormat.coreVideo,
            kCVPixelBufferMetalCompatibilityKey as String: true,
            kCVPixelBufferIOSurfacePropertiesKey as String: [:] as [String: Any],
        ] as CFDictionary
        var session: VTDecompressionSession?
        let status = VTDecompressionSessionCreate(allocator: kCFAllocatorDefault, formatDescription: format,
                                                  decoderSpecification: specification, imageBufferAttributes: attributes,
                                                  outputCallback: nil, decompressionSessionOut: &session)
        guard status == noErr, let session else {
            throw VideoHardwareDecodeError.sessionCreationFailed(status)
        }
        guard reader.startReading() else {
            VTDecompressionSessionInvalidate(session)
            throw VideoHardwareDecodeError.readerFailed
        }
        return VideoHardwareDecoder(reader: reader, output: output, formatDescription: format,
                                    pixelFormat: pixelFormat, width: Int(dimensions.width), height: Int(dimensions.height), session: session)
    }

    func nextFrame() throws -> HardwareVideoFrame? {
        guard let session = sessionOwner?.session else { throw VideoHardwareDecodeError.closed }
        if ended { return nil }
        do {
            guard let sample = try nextCompressedSample() else {
                ended = true
                return nil
            }
            guard let sampleFormat = CMSampleBufferGetFormatDescription(sample),
                  CFEqual(sampleFormat, formatDescription) else {
                throw VideoHardwareDecodeError.formatChanged
            }
            let completion = VideoDecodeCompletion()
            var flags: VTDecodeInfoFlags = []
            // With both async and temporal processing flags clear, VideoToolbox
            // guarantees the output callback completes before this call returns.
            let status = VTDecompressionSessionDecodeFrame(session, sampleBuffer: sample, flags: [], infoFlagsOut: &flags) {
                status, infoFlags, image, pts, duration in
                completion.store(status: status, flags: infoFlags, image: image, pts: pts, duration: duration)
            }
            guard status == noErr else { throw VideoHardwareDecodeError.decodeFailed(status) }
            guard let result = completion.read() else { throw VideoHardwareDecodeError.unexpectedCallbackCount }
            guard result.status == noErr else { throw VideoHardwareDecodeError.decodeFailed(result.status) }
            guard !flags.contains(.frameDropped), !result.flags.contains(.frameDropped), let frame = result.frame else {
                throw VideoHardwareDecodeError.frameDropped
            }
            guard CVPixelBufferGetPixelFormatType(frame.pixelBuffer) == pixelFormat.coreVideo,
                  CVPixelBufferGetIOSurface(frame.pixelBuffer) != nil,
                  CVPixelBufferGetWidth(frame.pixelBuffer) == width,
                  CVPixelBufferGetHeight(frame.pixelBuffer) == height else {
                throw VideoHardwareDecodeError.unexpectedOutputFormat
            }
            guard frame.presentationTime.isValid, frame.presentationTime.isNumeric else {
                throw VideoHardwareDecodeError.invalidPresentationTime
            }
            var property: Unmanaged<CFTypeRef>?
            let propertyStatus = VTSessionCopyProperty(session, key: kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
                                                       allocator: kCFAllocatorDefault, valueOut: &property)
            guard propertyStatus == noErr else {
                throw VideoHardwareDecodeError.decoderPropertyFailed(propertyStatus)
            }
            guard let value = property?.takeRetainedValue(),
                  CFGetTypeID(value) == CFBooleanGetTypeID(), CFEqual(value, kCFBooleanTrue) else {
                throw VideoHardwareDecodeError.hardwareDecoderUnavailable
            }
            return HardwareVideoFrame(pixelBuffer: frame.pixelBuffer, presentationTime: frame.presentationTime, duration: frame.duration,
                                      usingHardwareAcceleratedDecoder: true)
        } catch {
            close()
            throw error
        }
    }

    /// AVAssetReaderOutput.copyNextSampleBuffer documents marker-only buffers
    /// (zero samples) for original-format output. This decoder does not need
    /// presentation/edit markers. Skip at most 64 between media samples.
    private func nextCompressedSample() throws -> CMSampleBuffer? {
        for markerCount in 0...64 {
            guard let sample = output.copyNextSampleBuffer() else {
                guard reader.status == .completed else { throw VideoHardwareDecodeError.readerFailed }
                return nil
            }
            let count = CMSampleBufferGetNumSamples(sample)
            if count == 0 {
                guard markerCount < 64 else { throw VideoHardwareDecodeError.tooManyMarkers }
                continue
            }
            guard count == 1 else { throw VideoHardwareDecodeError.unexpectedSampleCount(count) }
            guard CMSampleBufferDataIsReady(sample) else { throw VideoHardwareDecodeError.unreadyCompressedBuffer }
            let bytes = CMSampleBufferGetTotalSampleSize(sample)
            guard bytes > 0, bytes <= 64 * 1024 * 1024 else {
                throw VideoHardwareDecodeError.compressedBufferTooLarge
            }
            return sample
        }
        throw VideoHardwareDecodeError.tooManyMarkers
    }

    func close() {
        reader.cancelReading()
        sessionOwner = nil
    }
}
