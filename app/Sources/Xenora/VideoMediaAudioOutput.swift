// SPDX-License-Identifier: GPL-3.0-or-later

import AVFoundation
import AudioToolbox
import CoreAudio
import Foundation

struct VideoMediaAudioSnapshot {
    let sampleFrame: Int64
    let queuedFrames: Int
    let queuedChunks: Int
    let isPlaying: Bool
    let isDrained: Bool
    let underruns: Int
    let outputDeviceID: AudioDeviceID?
}

enum VideoMediaAudioOutputError: LocalizedError {
    case invalidFormat
    case invalidFrame
    case invalidChunk
    case queueFull
    case bufferAllocation
    case inputFinished
    case closed
    case backend(String)

    var errorDescription: String? {
        switch self {
        case .invalidFormat: "Unsupported video audio output format."
        case .invalidFrame: "Invalid video audio sample position."
        case .invalidChunk: "Invalid or discontinuous video audio PCM chunk."
        case .queueFull: "The video audio output queue is full."
        case .bufferAllocation: "Could not allocate a video audio output buffer."
        case .inputFinished: "The video audio output has finished accepting input."
        case .closed: "The video audio output is closed."
        case .backend(let detail): "Native video audio output failed: \(detail)"
        }
    }
}

@MainActor
final class VideoMediaAudioOutput {
    private struct ScheduledChunk {
        let endFrame: Int64
        let frames: Int
        var played = false
    }

    let format: VideoMediaAudioFormat
    let maxQueuedFrames: Int
    let maxQueuedChunks = 64

    private let engine = AVAudioEngine()
    private let player = AVAudioPlayerNode()
    private let pcmFormat: AVAudioFormat
    private var generation = UUID()
    private var pending: [ScheduledChunk] = []
    private var queuedFrames = 0
    private var origin: Int64
    private var scheduledEnd: Int64
    private var sampleFrame: Int64
    private var completedFrame: Int64
    private var inputFinished = false
    private var wantsPlayback = false
    private var waitingForDrain = false
    private var started = false
    private var engineStarted = false
    private var outputDeviceID: AudioDeviceID?
    private var backendFailure: String?
    private var closed = false
    private var underruns = 0

    init(format: VideoMediaAudioFormat, startFrame: Int64 = 0) throws {
        guard (8_000...192_000).contains(format.sampleRate),
              (1...2).contains(format.channels),
              let pcmFormat = AVAudioFormat(
                standardFormatWithSampleRate: Double(format.sampleRate),
                channels: AVAudioChannelCount(format.channels)
              ) else {
            throw VideoMediaAudioOutputError.invalidFormat
        }
        guard startFrame >= 0 else { throw VideoMediaAudioOutputError.invalidFrame }
        self.format = format
        self.pcmFormat = pcmFormat
        maxQueuedFrames = max(8_192, format.sampleRate)
        origin = startFrame
        scheduledEnd = startFrame
        sampleFrame = startFrame
        completedFrame = startFrame
        guard engine.outputNode.audioUnit != nil else {
            throw VideoMediaAudioOutputError.backend("no audio output unit")
        }
        let output = engine.outputNode.inputFormat(forBus: 0)
        guard output.sampleRate > 0, output.channelCount > 0 else {
            throw VideoMediaAudioOutputError.backend("no available audio output device")
        }
        engine.attach(player)
        engine.connect(player, to: engine.mainMixerNode, format: pcmFormat)
    }

    var availableFrames: Int {
        inputFinished || closed || backendFailure != nil || waitingForDrain ? 0 : maxQueuedFrames - queuedFrames
    }

    var availableChunks: Int {
        inputFinished || closed || backendFailure != nil || waitingForDrain ? 0 : maxQueuedChunks - pending.count
    }

    func enqueue(_ chunk: VideoMediaAudioChunk) throws {
        try requireOpen()
        guard !inputFinished else { throw VideoMediaAudioOutputError.inputFinished }
        let (sampleCount, overflow) = chunk.frameCount.multipliedReportingOverflow(by: format.channels)
        let (endFrame, endOverflow) = chunk.startFrame.addingReportingOverflow(Int64(chunk.frameCount))
        guard chunk.startFrame == scheduledEnd, chunk.frameCount > 0,
              !overflow, !endOverflow, sampleCount == chunk.interleaved.count else {
            throw VideoMediaAudioOutputError.invalidChunk
        }
        try updateClock()
        guard chunk.frameCount <= availableFrames, availableChunks > 0 else {
            throw VideoMediaAudioOutputError.queueFull
        }
        guard chunk.interleaved.allSatisfy(\.isFinite) else {
            throw VideoMediaAudioOutputError.invalidChunk
        }
        guard let buffer = AVAudioPCMBuffer(pcmFormat: pcmFormat, frameCapacity: AVAudioFrameCount(chunk.frameCount)),
              let channels = buffer.floatChannelData else {
            throw VideoMediaAudioOutputError.bufferAllocation
        }
        buffer.frameLength = buffer.frameCapacity
        for channel in 0..<format.channels {
            for frame in 0..<chunk.frameCount {
                channels[channel][frame] = chunk.interleaved[frame * format.channels + channel]
            }
        }

        // Buffer construction can consume host time. Recheck the native lead
        // immediately before scheduling a time on the running player.
        try updateClock()
        guard chunk.frameCount <= availableFrames, availableChunks > 0 else {
            throw VideoMediaAudioOutputError.queueFull
        }
        let runningAtSubmission = started
        // Use the player's own timeline. Every stop resets that timeline and
        // replaces the generation, so canceled completions cannot affect it.
        let time = AVAudioTime(sampleTime: chunk.startFrame - origin, atRate: pcmFormat.sampleRate)
        pending.append(ScheduledChunk(endFrame: endFrame, frames: chunk.frameCount))
        queuedFrames += chunk.frameCount
        scheduledEnd = endFrame
        let scheduledGeneration = generation
        player.scheduleBuffer(buffer, at: time, options: [], completionCallbackType: .dataPlayedBack) { [weak self] _ in
            Task { @MainActor in
                self?.completed(endFrame: endFrame, generation: scheduledGeneration)
            }
        }
        if runningAtSubmission {
            try updateClock()
            guard sampleFrame < chunk.startFrame else {
                throw failBackend("native playback reached the refill boundary before scheduling could be verified")
            }
        } else if wantsPlayback {
            try startPlayer()
        }
    }

    func play() throws {
        try requireOpen()
        wantsPlayback = true
        sampleFrame = max(sampleFrame, completedFrame)
        if !pending.isEmpty && !started {
            try startPlayer()
        }
    }

    func pause() throws {
        try requireOpen()
        try updateClock()
        wantsPlayback = false
        if started {
            player.pause()
            started = false
            if sampleFrame < scheduledEnd { waitingForDrain = false }
        }
    }

    func finishInput() throws {
        try requireOpen()
        inputFinished = true
    }

    func snapshot() throws -> VideoMediaAudioSnapshot {
        try requireOpen()
        try updateClock()
        return VideoMediaAudioSnapshot(
            sampleFrame: sampleFrame,
            queuedFrames: queuedFrames,
            queuedChunks: pending.count,
            isPlaying: started,
            isDrained: inputFinished && pending.isEmpty && sampleFrame == scheduledEnd,
            underruns: underruns,
            outputDeviceID: outputDeviceID
        )
    }

    func reset(to frame: Int64) throws {
        try requireOpen()
        guard frame >= 0 else { throw VideoMediaAudioOutputError.invalidFrame }
        stopPlayer()
        pending.removeAll()
        queuedFrames = 0
        origin = frame
        scheduledEnd = frame
        sampleFrame = frame
        completedFrame = frame
        inputFinished = false
        wantsPlayback = false
        underruns = 0
    }

    func close() {
        guard !closed else { return }
        closed = true
        stopPlayer()
        pending.removeAll()
        queuedFrames = 0
        engine.stop()
        engine.detach(player)
        outputDeviceID = nil
    }

    private func failBackend(_ detail: String) -> VideoMediaAudioOutputError {
        backendFailure = detail
        stopPlayer()
        engine.stop()
        engineStarted = false
        outputDeviceID = nil
        return .backend(detail)
    }

    private func requireOpen() throws {
        guard !closed else { throw VideoMediaAudioOutputError.closed }
        if engineStarted && !engine.isRunning {
            throw failBackend("audio engine stopped unexpectedly")
        }
        if let backendFailure { throw VideoMediaAudioOutputError.backend(backendFailure) }
    }

    private func startPlayer() throws {
        if !engine.isRunning {
            let output = engine.outputNode.inputFormat(forBus: 0)
            guard output.sampleRate > 0, output.channelCount > 0 else {
                throw failBackend("no available audio output device")
            }
            do {
                try engine.start()
                engineStarted = true
            } catch {
                throw failBackend(error.localizedDescription)
            }
        }
        guard engine.isRunning, let outputUnit = engine.outputNode.audioUnit else {
            throw failBackend("audio engine or output unit unavailable")
        }
        var device = AudioDeviceID(kAudioObjectUnknown)
        var size = UInt32(MemoryLayout<AudioDeviceID>.size)
        let status = AudioUnitGetProperty(outputUnit, kAudioOutputUnitProperty_CurrentDevice,
                                          kAudioUnitScope_Global, 0, &device, &size)
        guard status == noErr, device != kAudioObjectUnknown else {
            throw failBackend("could not determine the active audio output device (status \(status))")
        }
        outputDeviceID = device
        player.play()
        started = true
    }

    private func updateClock() throws {
        guard started else { return }
        guard engine.isRunning, player.isPlaying else {
            throw failBackend("audio engine or player stopped during playback")
        }
        guard let renderTime = player.lastRenderTime,
              let time = player.playerTime(forNodeTime: renderTime) else {
            // Before the first render callback, there is no new clock sample.
            return
        }
        guard time.isSampleTimeValid, time.sampleRate.isFinite, time.sampleRate > 0 else {
            throw failBackend("invalid player sample clock")
        }
        let relative = Double(time.sampleTime) * Double(format.sampleRate) / time.sampleRate
        guard relative.isFinite else { throw failBackend("invalid player sample position") }
        let scheduledLength = scheduledEnd - origin
        if relative >= Double(scheduledLength) {
            sampleFrame = scheduledEnd
        } else if relative > 0 {
            sampleFrame = max(sampleFrame, origin + Int64(relative.rounded(.down)))
        }
        // Preserve a 20 ms refill lead. A producer arriving inside the final
        // render interval waits for the played-back completion and then
        // rebases; the underrun is counted and the sample clock stops.
        if scheduledEnd - sampleFrame < Int64(max(1, format.sampleRate / 50)) {
            waitingForDrain = true
        }
    }

    private func completed(endFrame: Int64, generation: UUID) {
        guard !closed, generation == self.generation,
              let index = pending.firstIndex(where: { $0.endFrame == endFrame }) else { return }
        guard engine.isRunning, !started || player.isPlaying else {
            _ = failBackend("audio engine or player stopped before the queued audio completed")
            return
        }
        pending[index].played = true
        while let first = pending.first, first.played {
            queuedFrames -= first.frames
            completedFrame = max(completedFrame, first.endFrame)
            if wantsPlayback { sampleFrame = max(sampleFrame, completedFrame) }
            pending.removeFirst()
        }
        if pending.isEmpty {
            if wantsPlayback && !inputFinished {
                underruns += 1
            }
            stopPlayer()
            origin = scheduledEnd
        }
    }

    private func stopPlayer() {
        generation = UUID()
        player.stop()
        started = false
        waitingForDrain = false
    }
}
