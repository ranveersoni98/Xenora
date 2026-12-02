// SPDX-License-Identifier: GPL-3.0-or-later

import Foundation
import Testing
@testable import Xenora

@MainActor
struct PerformanceTelemetryTests {
    private func input(generation: Int = 1, frames: UInt64 = 1) -> PerformanceSessionInput {
        PerformanceSessionInput(
            sessionGeneration: generation,
            guestFrames: frames,
            guestFramesPerSecond: 12,
            lastGuestFrameMilliseconds: 80,
            averageGuestFrameMilliseconds: 82,
            presentedFrames: frames,
            displayLatencyMedianMilliseconds: 4,
            gpuFrameMilliseconds: 0.5,
            graphicsAllocationBytes: 1024,
            inputWidth: 64,
            inputHeight: 64,
            outputWidth: 128,
            outputHeight: 128,
            scalingSummary: "test scaling"
        )
    }

    @Test func historyIsBoundedAndExportsMeasuredFields() throws {
        let model = PerformanceTelemetryModel()
        for index in 0..<(PerformanceTelemetryModel.historyLimit + 7) {
            model.record(input(frames: UInt64(index + 1)), at: Date(timeIntervalSince1970: Double(index)))
        }
        #expect(model.samples.count == PerformanceTelemetryModel.historyLimit)
        #expect(model.samples.first?.guestFrames == 8)
        let latest = try #require(model.latest)
        #expect(latest.inputWidth == 64 && latest.outputWidth == 128)
        #expect(latest.unavailableMetrics.contains { $0.contains("generated FPS") })
        #expect(latest.unavailableMetrics.contains { $0.contains("guest instruction throughput") })

        let json = try model.jsonData()
        #expect(json.count > 100)
        #expect(String(data: json, encoding: .utf8)?.contains("\"generated FPS") == true)
        let csv = model.csv()
        #expect(csv.hasPrefix("timestamp,session,guest_frames,guest_fps,presented_fps"))
        #expect(csv.contains("test scaling"))
    }


    @Test func presentedFrameRateUsesMeasuredCounterDeltas() {
        let model = PerformanceTelemetryModel()
        model.record(input(frames: 1), at: Date(timeIntervalSince1970: 10))
        model.record(input(frames: 2), at: Date(timeIntervalSince1970: 12))
        #expect(model.samples[0].presentedFramesPerSecond == nil)
        #expect(model.samples[1].presentedFramesPerSecond == 0.5)
        #expect(model.samples[1].guestFramesPerSecond == 12, "guest cadence and presented cadence remain distinct")
    }

    @Test func missingPresentationMeasurementsStayEmpty() {
        var input = input()
        input.guestFramesPerSecond = 0
        input.gpuFrameMilliseconds = nil
        input.inputWidth = nil
        input.scalingSummary = nil
        let model = PerformanceTelemetryModel()
        model.record(input, at: Date(timeIntervalSince1970: 1))
        let sample = model.latest
        #expect(sample?.guestFramesPerSecond == nil)
        #expect(sample?.gpuFrameMilliseconds == nil)
        #expect(sample?.inputWidth == nil)
        #expect(sample?.scalingSummary == nil)
    }
}
