// SPDX-License-Identifier: GPL-3.0-or-later

import CoreMedia

/// Scheduling policy for a single accepted frame, using caller-supplied monotonic time.
enum VideoPresentationDecision: Equatable {
    case paused
    case wait(nanoseconds: UInt64)
    case present
    case drop
}

enum VideoPresentationClockError: Error, Equatable {
    case invalidTimestamp
    case invalidLatenessTolerance
    case nonIncreasingTimestamp
    case timestampBeforeStart
    case nonMonotonicClock
    case invalidTransition
    case noFrame
}

/// A bounded, video-only presentation clock. A frame's deadline is derived from
/// its timestamp and the current playback anchor, independently of earlier frame
/// delays. All host times are monotonic uptime in nanoseconds supplied by the caller.
/// Media timestamps are epoch zero, nonnegative and at most 24 hours.
struct VideoPresentationClock {
    private enum State {
        case idle, playing, paused
    }

    private static let maximumTime = CMTime(value: 24 * 60 * 60, timescale: 1)
    private let latenessNanoseconds: UInt64
    private var state = State.idle
    private var lastNow: UInt64 = 0
    private var anchorNow: UInt64 = 0
    private var anchorPosition: UInt64 = 0
    private var minimumPTS = CMTime.zero
    private var lastPTS: CMTime?
    private var pendingPosition: UInt64?

    /// A frame exactly at the tolerance limit is still eligible for presentation.
    /// The tolerance is bounded to ten seconds and defaults to 100 milliseconds.
    init(latenessTolerance: CMTime = CMTime(value: 1, timescale: 10)) throws {
        guard Self.validTime(latenessTolerance),
              CMTimeCompare(latenessTolerance, CMTime(value: 10, timescale: 1)) <= 0 else {
            throw VideoPresentationClockError.invalidLatenessTolerance
        }
        let converted = CMTimeConvertScale(latenessTolerance, timescale: 1_000_000_000, method: .roundTowardZero)
        latenessNanoseconds = UInt64(converted.value)
    }

    mutating func start(at timestamp: CMTime, now: UInt64) throws {
        guard state == .idle else { throw VideoPresentationClockError.invalidTransition }
        let position = try Self.position(timestamp)
        resetAnchor(timestamp: timestamp, position: position, now: now)
        state = .playing
    }

    mutating func pause(now: UInt64) throws {
        guard state == .playing else { throw VideoPresentationClockError.invalidTransition }
        try validateNow(now)
        anchorPosition = position(now: now)
        anchorNow = now
        lastNow = now
        state = .paused
    }

    mutating func resume(now: UInt64) throws {
        guard state == .paused else { throw VideoPresentationClockError.invalidTransition }
        try validateNow(now)
        anchorNow = now
        lastNow = now
        state = .playing
    }

    /// Recues the clock and clears timestamp ordering. No frames are scheduled
    /// until the caller supplies replacement timestamps and resumes playback.
    mutating func seek(to timestamp: CMTime, now: UInt64) throws {
        guard state != .idle else { throw VideoPresentationClockError.invalidTransition }
        try validateNow(now)
        let position = try Self.position(timestamp)
        resetAnchor(timestamp: timestamp, position: position, now: now)
        state = .paused
    }

    /// Accept each frame once, in strictly increasing presentation-time order.
    /// Reevaluate the most recent accepted frame with `decision(now:)` as needed.
    mutating func accept(_ pts: CMTime) throws {
        guard state != .idle else { throw VideoPresentationClockError.invalidTransition }
        let position = try Self.position(pts)
        guard CMTimeCompare(pts, minimumPTS) >= 0 else { throw VideoPresentationClockError.timestampBeforeStart }
        if let lastPTS, CMTimeCompare(pts, lastPTS) <= 0 {
            throw VideoPresentationClockError.nonIncreasingTimestamp
        }
        lastPTS = pts
        pendingPosition = position
    }

    mutating func decision(now: UInt64) throws -> VideoPresentationDecision {
        guard state != .idle else { throw VideoPresentationClockError.invalidTransition }
        try validateNow(now)
        if state == .paused {
            lastNow = now
            return .paused
        }
        guard let pendingPosition else { throw VideoPresentationClockError.noFrame }
        let current = position(now: now)
        lastNow = now
        if current < pendingPosition {
            return .wait(nanoseconds: pendingPosition - current)
        }
        return current - pendingPosition <= latenessNanoseconds ? .present : .drop
    }

    private mutating func resetAnchor(timestamp: CMTime, position: UInt64, now: UInt64) {
        anchorPosition = position
        anchorNow = now
        lastNow = now
        minimumPTS = timestamp
        lastPTS = nil
        pendingPosition = nil
    }

    private func validateNow(_ now: UInt64) throws {
        guard now >= lastNow else { throw VideoPresentationClockError.nonMonotonicClock }
    }

    private func position(now: UInt64) -> UInt64 {
        let (position, overflow) = anchorPosition.addingReportingOverflow(now - anchorNow)
        return overflow ? UInt64.max : position
    }

    private static func validTime(_ time: CMTime) -> Bool {
        time.isValid && time.isNumeric && time.epoch == 0 && time.timescale > 0 && time.value >= 0
    }

    private static func position(_ time: CMTime) throws -> UInt64 {
        guard validTime(time), CMTimeCompare(time, maximumTime) <= 0 else {
            throw VideoPresentationClockError.invalidTimestamp
        }
        // Ceiling avoids scheduling a fractional-nanosecond timestamp early.
        // The validated upper bound keeps the converted CMTimeValue in range.
        let converted = CMTimeConvertScale(time, timescale: 1_000_000_000, method: .roundAwayFromZero)
        return UInt64(converted.value)
    }
}
