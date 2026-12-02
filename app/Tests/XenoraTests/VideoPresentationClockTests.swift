// SPDX-License-Identifier: GPL-3.0-or-later

import CoreMedia
import Testing
@testable import Xenora

struct VideoPresentationClockTests {
    @Test func deadlinesUseTheAnchorAndNotThePreviousPresentation() throws {
        var clock = try VideoPresentationClock()
        try clock.start(at: CMTime(value: 2, timescale: 1), now: 10_000_000_000)
        try clock.accept(CMTime(value: 2, timescale: 1))
        #expect(try clock.decision(now: 10_000_000_000) == .present)
        try clock.accept(CMTime(value: 61, timescale: 30))
        #expect(try clock.decision(now: 10_000_000_000) == .wait(nanoseconds: 33_333_334))
        #expect(try clock.decision(now: 10_040_000_000) == .present)
        try clock.accept(CMTime(value: 62, timescale: 30))
        #expect(try clock.decision(now: 10_040_000_000) == .wait(nanoseconds: 26_666_667))
        #expect(try clock.decision(now: 10_066_666_666) == .wait(nanoseconds: 1))
        #expect(try clock.decision(now: 10_066_666_667) == .present)
    }

    @Test func pausedTimeDoesNotAdvanceAndSeekRecues() throws {
        var clock = try VideoPresentationClock()
        try clock.start(at: .zero, now: 100_000_000)
        try clock.accept(CMTime(value: 1, timescale: 1))
        try clock.pause(now: 350_000_000)
        #expect(try clock.decision(now: 10_000_000_000) == .paused)
        try clock.resume(now: 10_000_000_000)
        #expect(try clock.decision(now: 10_000_000_000) == .wait(nanoseconds: 750_000_000))
        #expect(try clock.decision(now: 10_750_000_000) == .present)
        try clock.seek(to: CMTime(value: 1, timescale: 2), now: 10_750_000_000)
        #expect(try clock.decision(now: 20_000_000_000) == .paused)
        try clock.accept(CMTime(value: 1, timescale: 2))
        try clock.resume(now: 20_000_000_000)
        #expect(try clock.decision(now: 20_000_000_000) == .present)
        try clock.accept(CMTime(value: 3, timescale: 4))
        #expect(try clock.decision(now: 20_000_000_000) == .wait(nanoseconds: 250_000_000))
    }

    @Test func lateFramesUseTheInclusiveTolerance() throws {
        var clock = try VideoPresentationClock(latenessTolerance: CMTime(value: 20, timescale: 1_000))
        try clock.start(at: .zero, now: 1_000_000_000)
        try clock.accept(CMTime(value: 1, timescale: 10))
        #expect(try clock.decision(now: 1_120_000_000) == .present)
        #expect(try clock.decision(now: 1_120_000_001) == .drop)
        try clock.accept(CMTime(value: 2, timescale: 10))
        #expect(try clock.decision(now: 1_220_000_001) == .drop)
        try clock.accept(CMTime(value: 3, timescale: 10))
        #expect(try clock.decision(now: 1_220_000_001) == .wait(nanoseconds: 79_999_999))
    }

    @Test func invalidAndReorderedTimestampsLeavePendingFrameUnchanged() throws {
        var clock = try VideoPresentationClock()
        try clock.start(at: .zero, now: 0)
        try clock.accept(CMTime(value: 1, timescale: 2))
        for invalid in [CMTime.invalid, .indefinite, .positiveInfinity, .negativeInfinity,
                        CMTime(value: -1, timescale: 2), CMTime(value: 86_401, timescale: 1),
                        CMTime(value: 1, timescale: 1, flags: .valid, epoch: 1)] {
            #expect(throws: VideoPresentationClockError.invalidTimestamp) { try clock.accept(invalid) }
        }
        for reordered in [CMTime(value: 1, timescale: 4), CMTime(value: 2, timescale: 4)] {
            #expect(throws: VideoPresentationClockError.nonIncreasingTimestamp) { try clock.accept(reordered) }
        }
        #expect(try clock.decision(now: 100_000_000) == .wait(nanoseconds: 400_000_000))
        #expect(throws: VideoPresentationClockError.nonMonotonicClock) { try clock.pause(now: 99_999_999) }
        #expect(try clock.decision(now: 500_000_000) == .present)
    }

    @Test func transitionsAndTimestampBoundsAreExplicit() throws {
        #expect(throws: VideoPresentationClockError.invalidLatenessTolerance) {
            try VideoPresentationClock(latenessTolerance: CMTime(value: 11, timescale: 1))
        }
        var clock = try VideoPresentationClock()
        #expect(throws: VideoPresentationClockError.invalidTransition) { try clock.resume(now: 0) }
        #expect(throws: VideoPresentationClockError.invalidTimestamp) { try clock.start(at: .indefinite, now: 0) }
        try clock.start(at: CMTime(value: 1, timescale: 1), now: 0)
        #expect(throws: VideoPresentationClockError.noFrame) { try clock.decision(now: 0) }
        #expect(throws: VideoPresentationClockError.timestampBeforeStart) { try clock.accept(.zero) }
        #expect(throws: VideoPresentationClockError.invalidTransition) { try clock.start(at: .zero, now: 0) }
        try clock.accept(CMTime(value: 86_400, timescale: 1))
        #expect(try clock.decision(now: 0) == .wait(nanoseconds: 86_399_000_000_000))
        #expect(try clock.decision(now: UInt64.max) == .drop)
    }
}
