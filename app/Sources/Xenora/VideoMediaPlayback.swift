// SPDX-License-Identifier: GPL-3.0-or-later

import AVFoundation
import CoreMedia
import Foundation
import SwiftUI
import UniformTypeIdentifiers

struct VideoMediaSelection: Equatable {
    let format: VideoPixelFormat
    let matrix: VideoColorMatrix?
}

enum VideoMediaError: LocalizedError {
    case invalidAsset
    case protectedAsset
    case unsupportedTransform
    case durationLimit
    case frameLimit
    case invalidTimestamp
    case missingMatrix
    case emptyVideo

    var errorDescription: String? {
        switch self {
        case .invalidAsset: "Select a local movie with a video track."
        case .protectedAsset: "Protected media cannot be opened."
        case .unsupportedTransform: "Rotated or transformed video tracks are unsupported."
        case .durationLimit: "The movie must have a finite positive duration of at most ten minutes."
        case .frameLimit: "The movie exceeds the 36,000-frame decoding limit."
        case .invalidTimestamp: "The movie supplied a negative, invalid or reordered presentation timestamp."
        case .missingMatrix: "Select the source Y’CbCr color matrix for NV12 playback."
        case .emptyVideo: "The movie contains no decodable frames."
        }
    }
}

/// A dedicated local-media session. The worker owns its decoder and releases
/// it before a replacement worker starts. The model holds at most the current
/// imported frame while the worker decodes one frame ahead.
@MainActor
@Observable
final class VideoMediaPlaybackModel {
    enum Phase: String {
        case empty, loading, paused, playing, ended, failed
    }

    static let maximumDuration = 600.0
    static let maximumFrames = 36_000

    private(set) var phase: Phase = .empty
    private(set) var url: URL?
    private(set) var selection: VideoMediaSelection?
    private(set) var duration = 0.0
    private(set) var position = 0.0
    private(set) var currentFrame: ImportedVideoTextures?
    private(set) var hardwareDecodeConfirmed = false
    private(set) var submittedFrames = 0
    private(set) var droppedFrames = 0
    private(set) var error: String?
    private(set) var generation = 0

    @ObservationIgnored private var worker: Task<Void, Never>?
    @ObservationIgnored private var clock: VideoPresentationClock?
    @ObservationIgnored private var textureCache: VideoTextureCache?

    var canSeek: Bool {
        phase == .paused || phase == .playing || phase == .ended
    }

    func open(_ url: URL, selection: VideoMediaSelection) {
        replaceWorker(url: url, selection: selection, target: .zero)
    }

    func play() {
        guard phase == .paused else { return }
        do {
            guard clock != nil else { throw VideoMediaError.invalidTimestamp }
            try clock?.resume(now: Self.now)
            phase = .playing
        } catch {
            fail(error)
        }
    }

    func pause() {
        guard phase == .playing else { return }
        do {
            guard clock != nil else { throw VideoMediaError.invalidTimestamp }
            try clock?.pause(now: Self.now)
            phase = .paused
        } catch {
            fail(error)
        }
    }

    func seek(to seconds: Double) {
        guard canSeek, let url, let selection, seconds.isFinite,
              seconds >= 0, seconds < duration else { return }
        replaceWorker(url: url, selection: selection,
                      target: CMTime(seconds: seconds, preferredTimescale: 600_000))
    }

    func restart() {
        seek(to: 0)
    }

    func close() {
        generation += 1
        retireWorker()
        releaseFrame()
        url = nil
        selection = nil
        duration = 0
        position = 0
        submittedFrames = 0
        droppedFrames = 0
        hardwareDecodeConfirmed = false
        error = nil
        phase = .empty
    }

    func rendererFailed(_ message: String, generation: Int) {
        guard self.generation == generation, currentFrame != nil else { return }
        fail(VideoPresentationFailure(message: message))
    }

    private struct VideoPresentationFailure: LocalizedError {
        let message: String
        var errorDescription: String? { message }
    }

    private static var now: UInt64 { DispatchTime.now().uptimeNanoseconds }

    private func replaceWorker(url: URL, selection: VideoMediaSelection, target: CMTime) {
        generation += 1
        let currentGeneration = generation
        let previous = worker
        previous?.cancel()
        releaseFrame()
        self.url = url
        self.selection = selection
        duration = 0
        position = CMTimeGetSeconds(target)
        submittedFrames = 0
        droppedFrames = 0
        hardwareDecodeConfirmed = false
        error = nil
        phase = .loading
        worker = Task { @MainActor in
            await previous?.value
            guard !Task.isCancelled, self.generation == currentGeneration else { return }
            await run(url: url, selection: selection, target: target, generation: currentGeneration)
        }
    }

    private func run(url: URL, selection: VideoMediaSelection, target: CMTime, generation: Int) async {
        let accessed = url.startAccessingSecurityScopedResource()
        defer { if accessed { url.stopAccessingSecurityScopedResource() } }
        var decoder: VideoHardwareDecoder?
        do {
            guard url.isFileURL else { throw VideoMediaError.invalidAsset }
            if selection.format != .bgra && selection.matrix == nil {
                throw VideoMediaError.missingMatrix
            }
            let asset = AVURLAsset(url: url)
            guard try await !asset.load(.hasProtectedContent) else { throw VideoMediaError.protectedAsset }
            guard let track = try await asset.loadTracks(withMediaType: .video).first else {
                throw VideoMediaError.invalidAsset
            }
            guard try await track.load(.preferredTransform) == .identity else {
                throw VideoMediaError.unsupportedTransform
            }
            let trackRange = try await track.load(.timeRange)
            let endTime = CMTimeRangeGetEnd(trackRange)
            let assetDuration = CMTimeGetSeconds(endTime)
            guard assetDuration.isFinite, assetDuration > 0, assetDuration <= Self.maximumDuration,
                  CMTimeGetSeconds(target) < assetDuration else { throw VideoMediaError.durationLimit }
            let loaded = try await VideoHardwareDecoder.load(url: url, pixelFormat: selection.format)
            decoder = loaded
            try Task.checkCancellation()
            let cache = try VideoTextureCache()
            textureCache = cache
            duration = assetDuration

            var decodedCount = 0
            var lastPTS: CMTime?
            var preview: HardwareVideoFrame?
            var reachedEnd = false
            // Recue from the beginning so inter-frame dependencies remain valid.
            // Only the most recent frame is retained during this bounded scan.
            while let frame = try await nextChecked(loaded, count: &decodedCount, lastPTS: &lastPTS) {
                preview = frame
                if frame.presentationTime >= target { break }
            }
            if let preview, preview.presentationTime < target { reachedEnd = true }
            guard let preview else { throw VideoMediaError.emptyVideo }
            try Task.checkCancellation()
            var presentationClock = try VideoPresentationClock()
            let now = Self.now
            try presentationClock.start(at: preview.presentationTime, now: now)
            try presentationClock.accept(preview.presentationTime)
            try presentationClock.pause(now: now)
            clock = presentationClock
            try publish(preview, cache: cache)
            phase = .paused

            if reachedEnd {
                try await waitForPlay()
            } else {
                while !Task.isCancelled {
                    try await waitForPlay()
                    guard let next = try await nextChecked(loaded, count: &decodedCount, lastPTS: &lastPTS) else { break }
                    try clock?.accept(next.presentationTime)
                    let shouldPresent = try await waitForTimestamp()
                    try Task.checkCancellation()
                    if shouldPresent {
                        try publish(next, cache: cache)
                    } else {
                        droppedFrames += 1
                    }
                }
            }
            // Keep the final frame visible for the rest of the video timeline.
            // An end marker is scheduled on the same clock and honors pause.
            if let lastPTS, endTime > lastPTS {
                try clock?.accept(endTime)
                _ = try await waitForTimestamp()
            } else {
                try await waitForPlay()
            }
            try Task.checkCancellation()
            if self.generation == generation {
                position = duration
                phase = .ended
            }
        } catch is CancellationError {
            // A replacement or close owns the visible state.
        } catch {
            if self.generation == generation, !Task.isCancelled { fail(error) }
        }
        await decoder?.close()
    }

    private func nextChecked(_ decoder: VideoHardwareDecoder, count: inout Int,
                             lastPTS: inout CMTime?) async throws -> HardwareVideoFrame? {
        try Task.checkCancellation()
        let frame = try await decoder.nextFrame()
        try Task.checkCancellation()
        guard let frame else { return nil }
        guard count < Self.maximumFrames else { throw VideoMediaError.frameLimit }
        let pts = frame.presentationTime
        guard pts.isNumeric, pts.epoch == 0, pts >= .zero,
              CMTimeGetSeconds(pts) <= Self.maximumDuration,
              lastPTS.map({ pts > $0 }) ?? true else { throw VideoMediaError.invalidTimestamp }
        lastPTS = pts
        count += 1
        return frame
    }

    private func waitForPlay() async throws {
        while phase == .paused {
            try await Task.sleep(for: .milliseconds(25))
        }
        try Task.checkCancellation()
    }

    private func waitForTimestamp() async throws -> Bool {
        while true {
            try Task.checkCancellation()
            guard let decision = try clock?.decision(now: Self.now) else {
                throw VideoMediaError.invalidTimestamp
            }
            switch decision {
            case .paused:
                try await waitForPlay()
            case .wait(let nanoseconds):
                // A long timestamp interval must not delay pause or close.
                try await Task.sleep(for: .nanoseconds(Int64(min(nanoseconds, 25_000_000))))
            case .present: return true
            case .drop: return false
            }
        }
    }

    private func publish(_ frame: HardwareVideoFrame, cache: VideoTextureCache) throws {
        currentFrame = try cache.importBuffer(frame.pixelBuffer)
        hardwareDecodeConfirmed = frame.usingHardwareAcceleratedDecoder
        position = CMTimeGetSeconds(frame.presentationTime)
        submittedFrames += 1
    }

    private func releaseFrame() {
        currentFrame = nil
        textureCache?.flush()
        textureCache = nil
        clock = nil
    }

    private func fail(_ error: Error) {
        retireWorker()
        releaseFrame()
        self.error = error.localizedDescription
        phase = .failed
    }

    /// Cancels the current worker and keeps a join task in `worker` so the next
    /// worker cannot start until the cancelled one has released its decoder.
    /// The join clears itself only when no later operation replaced it.
    private func retireWorker() {
        let previous = worker
        previous?.cancel()
        guard previous != nil else { return }
        let generation = self.generation
        worker = Task { @MainActor [weak self] in
            await previous?.value
            guard let self, self.generation == generation else { return }
            self.worker = nil
        }
    }
}

struct VideoMediaWindow: View {
    static let windowID = "native-media"

    @ViewState private var model = VideoMediaPlaybackModel()
    @ViewState private var importing = false
    @ViewState private var format = VideoPixelFormat.bgra
    @ViewState private var matrix: VideoColorMatrix?
    @ViewState private var seekDraft = 0.0
    @ViewState private var seeking = false
    @ViewState private var importError: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Button("Open Movie…") { importing = true }
                    .disabled(format != .bgra && matrix == nil)
                Picker("Decode format", selection: $format) {
                    Text("BGRA").tag(VideoPixelFormat.bgra)
                    Text("NV12 video range").tag(VideoPixelFormat.nv12VideoRange)
                    Text("NV12 full range").tag(VideoPixelFormat.nv12FullRange)
                }
                .fixedSize()
                if format != .bgra {
                    Picker("Source matrix", selection: $matrix) {
                        Text("Choose matrix").tag(nil as VideoColorMatrix?)
                        Text("BT.601").tag(VideoColorMatrix.bt601 as VideoColorMatrix?)
                        Text("BT.709").tag(VideoColorMatrix.bt709 as VideoColorMatrix?)
                    }.fixedSize()
                }
                Spacer()
            }
            if let url = model.url {
                Text(url.lastPathComponent).font(.headline).lineLimit(1)
            }
            let generation = model.generation
            VideoMetalPresentation(frame: model.currentFrame, matrix: model.selection?.matrix) { message in
                model.rendererFailed(message, generation: generation)
            }
            .frame(minWidth: 320, minHeight: 180)
            .background(.black)
            .accessibilityLabel("Native Metal video presentation")
            if let error = model.error ?? importError {
                Text(error).foregroundStyle(.red)
            }
            HStack {
                Button("Play") { model.play() }.disabled(model.phase != .paused)
                Button("Pause") { model.pause() }.disabled(model.phase != .playing)
                Button("Restart") { model.restart() }.disabled(!model.canSeek)
                Button("Close Movie") { model.close() }.disabled(model.phase == .empty)
                Spacer()
                Text(model.phase.rawValue.capitalized).foregroundStyle(.secondary)
            }
            HStack {
                Slider(value: Binding(get: { min(seeking ? seekDraft : model.position, max(0.001, model.duration - 0.001)) }, set: { seekDraft = $0 }),
                       in: 0...max(0.001, model.duration - 0.001)) { editing in
                    if editing {
                        seekDraft = model.position
                    } else if seeking {
                        model.seek(to: seekDraft)
                    }
                    seeking = editing
                }
                .disabled(!model.canSeek)
                .accessibilityLabel("Seek video")
                Text(String(format: "%.2f / %.2f s", model.position, model.duration))
                    .monospacedDigit()
            }
            HStack {
                Label(model.hardwareDecodeConfirmed ? "Hardware decode confirmed" : "Hardware decode awaiting frame",
                      systemImage: "film")
                Spacer()
                Text("\(model.submittedFrames) frames submitted · \(model.droppedFrames) late drops")
                    .monospacedDigit()
            }
            .font(.caption)
            .foregroundStyle(.secondary)
        }
        .padding()
        .fileImporter(isPresented: $importing, allowedContentTypes: [.movie]) { result in
            do {
                let url = try result.get()
                importError = nil
                model.open(url, selection: VideoMediaSelection(format: format, matrix: matrix))
            } catch {
                importError = error.localizedDescription
            }
        }
        .onDisappear { model.close() }
    }
}
