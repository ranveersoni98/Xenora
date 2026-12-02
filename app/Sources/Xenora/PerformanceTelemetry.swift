// SPDX-License-Identifier: GPL-3.0-or-later
//
// Measured performance telemetry for the native app. Optional fields are nil
// only when the operating system or runtime genuinely did not provide that
// measurement; `unavailableMetrics` names measurements the current contract
// cannot provide at all. Nothing is estimated or fabricated.

import Darwin
import Foundation
import os.log

/// One immutable telemetry sample.
struct PerformanceSample: Codable, Equatable, Sendable {
    var timestamp: Date
    var sessionGeneration: Int
    var guestFrames: UInt64
    var guestFramesPerSecond: Double?
    var lastGuestFrameMilliseconds: Double?
    var averageGuestFrameMilliseconds: Double?
    var presentedFrames: UInt64?
    /// Measured new-frame presentation rate derived from timestamps and the
    /// transport's shown-frame count; `nil` until two samples exist.
    var presentedFramesPerSecond: Double?
    var displayLatencyMedianMilliseconds: Double?
    var gpuFrameMilliseconds: Double?
    var processMemoryBytes: UInt64?
    var processCPUPercent: Double?
    var graphicsAllocationBytes: UInt64?
    var inputWidth: Int?
    var inputHeight: Int?
    var outputWidth: Int?
    var outputHeight: Int?
    var scalingSummary: String?
    var thermalState: String
    /// Measurements deliberately shown as unavailable rather than invented.
    var unavailableMetrics: [String]
}

/// The measured session/presentation inputs for one sample.
struct PerformanceSessionInput: Equatable, Sendable {
    var sessionGeneration: Int
    var guestFrames: UInt64
    var guestFramesPerSecond: Double
    var lastGuestFrameMilliseconds: Double
    var averageGuestFrameMilliseconds: Double
    var presentedFrames: UInt64?
    /// Measured new-frame presentation rate derived from timestamps and the
    /// transport's shown-frame count; `nil` until two samples exist.
    var presentedFramesPerSecond: Double?
    var displayLatencyMedianMilliseconds: Double?
    var gpuFrameMilliseconds: Double?
    var graphicsAllocationBytes: Int
    var inputWidth: Int?
    var inputHeight: Int?
    var outputWidth: Int?
    var outputHeight: Int?
    var scalingSummary: String?
}

/// Bounded performance history and deterministic export. Sampling is driven by
/// presentation reports, at most four times per second in the current surface.
@MainActor
@Observable
final class PerformanceTelemetryModel {
    static let historyLimit = 240

    private(set) var samples: [PerformanceSample] = []
    private var previousCPUTimeNanoseconds: UInt64?
    private var previousCPUTimeAt: Date?

    var latest: PerformanceSample? { samples.last }

    static let contractUnavailableMetrics = [
        "generated FPS (frame interpolation is not active in this session)",
        "CPU frame time (the runtime does not report guest CPU work per frame)",
        "guest instruction throughput (the runtime does not report retired instructions)",
        "shader cache statistics (no shader-cache contract yet)",
    ]

    func record(_ input: PerformanceSessionInput, at timestamp: Date = Date()) {
        let host = HostProcessMetrics.read()
        var cpuPercent: Double?
        if let cpuTime = host.cpuTimeNanoseconds,
           let previousTime = previousCPUTimeNanoseconds,
           let previousAt = previousCPUTimeAt {
            let elapsed = timestamp.timeIntervalSince(previousAt)
            if elapsed > 0, cpuTime >= previousTime {
                cpuPercent = Double(cpuTime - previousTime) / 1_000_000_000 / elapsed * 100
            }
        }
        if let cpuTime = host.cpuTimeNanoseconds {
            previousCPUTimeNanoseconds = cpuTime
            previousCPUTimeAt = timestamp
        }
        var presentedFramesPerSecond: Double?
        if let presented = input.presentedFrames,
           let previous = samples.last,
           let previousPresented = previous.presentedFrames {
            let elapsed = timestamp.timeIntervalSince(previous.timestamp)
            if elapsed > 0, presented >= previousPresented {
                presentedFramesPerSecond = Double(presented - previousPresented) / elapsed
            }
        }
        samples.append(PerformanceSample(
            timestamp: timestamp,
            sessionGeneration: input.sessionGeneration,
            guestFrames: input.guestFrames,
            guestFramesPerSecond: input.guestFramesPerSecond > 0 ? input.guestFramesPerSecond : nil,
            lastGuestFrameMilliseconds: input.lastGuestFrameMilliseconds > 0 ? input.lastGuestFrameMilliseconds : nil,
            averageGuestFrameMilliseconds: input.averageGuestFrameMilliseconds > 0 ? input.averageGuestFrameMilliseconds : nil,
            presentedFrames: input.presentedFrames,
            presentedFramesPerSecond: presentedFramesPerSecond,
            displayLatencyMedianMilliseconds: input.displayLatencyMedianMilliseconds,
            gpuFrameMilliseconds: input.gpuFrameMilliseconds,
            processMemoryBytes: host.memoryBytes,
            processCPUPercent: cpuPercent,
            graphicsAllocationBytes: input.graphicsAllocationBytes > 0 ? UInt64(input.graphicsAllocationBytes) : nil,
            inputWidth: input.inputWidth,
            inputHeight: input.inputHeight,
            outputWidth: input.outputWidth,
            outputHeight: input.outputHeight,
            scalingSummary: input.scalingSummary,
            thermalState: Self.thermalStateDescription(ProcessInfo.processInfo.thermalState),
            unavailableMetrics: Self.contractUnavailableMetrics
        ))
        if samples.count > Self.historyLimit {
            samples.removeFirst(samples.count - Self.historyLimit)
        }
    }

    func jsonData() throws -> Data {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        encoder.dateEncodingStrategy = .iso8601
        return try encoder.encode(samples)
    }

    func csv() -> String {
        var rows = ["timestamp,session,guest_frames,guest_fps,presented_fps,last_guest_ms,avg_guest_ms,presented_frames,display_latency_median_ms,gpu_ms,memory_bytes,cpu_percent,graphics_allocation_bytes,input_width,input_height,output_width,output_height,scaling,thermal_state,unavailable"]
        let timestampFormatter = ISO8601DateFormatter()
        for sample in samples {
            let session = String(sample.sessionGeneration)
            let guestFrames = String(sample.guestFrames)
            let columns: [String] = [
                timestampFormatter.string(from: sample.timestamp),
                session,
                guestFrames,
                Self.csvNumber(sample.guestFramesPerSecond),
                Self.csvNumber(sample.presentedFramesPerSecond),
                Self.csvNumber(sample.lastGuestFrameMilliseconds),
                Self.csvNumber(sample.averageGuestFrameMilliseconds),
                sample.presentedFrames.map(String.init) ?? "",
                Self.csvNumber(sample.displayLatencyMedianMilliseconds),
                Self.csvNumber(sample.gpuFrameMilliseconds),
                sample.processMemoryBytes.map(String.init) ?? "",
                Self.csvNumber(sample.processCPUPercent),
                sample.graphicsAllocationBytes.map(String.init) ?? "",
                sample.inputWidth.map(String.init) ?? "",
                sample.inputHeight.map(String.init) ?? "",
                sample.outputWidth.map(String.init) ?? "",
                sample.outputHeight.map(String.init) ?? "",
                Self.csvEscape(sample.scalingSummary ?? ""),
                sample.thermalState,
                Self.csvEscape(sample.unavailableMetrics.joined(separator: "; ")),
            ]
            rows.append(columns.joined(separator: ","))
        }
        return rows.joined(separator: "\n") + "\n"
    }

    nonisolated static func thermalStateDescription(_ state: ProcessInfo.ThermalState) -> String {
        switch state {
        case .nominal: "nominal"
        case .fair: "fair"
        case .serious: "serious"
        case .critical: "critical"
        @unknown default: "unknown"
        }
    }

    private static func csvNumber(_ value: Double?) -> String {
        guard let value else { return "" }
        return String(format: "%.6f", locale: Locale(identifier: "en_US_POSIX"), value)
    }

    private static func csvEscape(_ value: String) -> String {
        guard value.contains(",") || value.contains("\"") || value.contains("\n") else { return value }
        return "\"\(value.replacingOccurrences(of: "\"", with: "\"\""))\""
    }
}

/// Host process metrics from Darwin. CPU percent is calculated by the model as
/// the delta between two measured samples; the first sample honestly has none.
struct HostProcessMetrics {
    var memoryBytes: UInt64?
    var cpuTimeNanoseconds: UInt64?

    static func read() -> HostProcessMetrics {
        var info = proc_taskinfo()
        let expected = MemoryLayout<proc_taskinfo>.size
        let count = proc_pidinfo(getpid(), PROC_PIDTASKINFO, 0, &info, Int32(expected))
        guard count == expected else { return HostProcessMetrics(memoryBytes: nil, cpuTimeNanoseconds: nil) }
        return HostProcessMetrics(
            memoryBytes: info.pti_resident_size,
            cpuTimeNanoseconds: info.pti_total_user &+ info.pti_total_system
        )
    }
}

/// Structured Instruments signposts in the Points of Interest category. These
/// wrappers keep signpost use consistent without inventing timing data.
enum PerformanceSignposts {
    static let log = OSLog(subsystem: "org.xenora.app", category: .pointsOfInterest)

    static func identifier() -> OSSignpostID { OSSignpostID(log: log) }

    static func begin(_ name: StaticString, id: OSSignpostID) {
        os_signpost(.begin, log: log, name: name, signpostID: id)
    }

    static func end(_ name: StaticString, id: OSSignpostID) {
        os_signpost(.end, log: log, name: name, signpostID: id)
    }

    static func event(_ name: StaticString, id: OSSignpostID? = nil) {
        if let id {
            os_signpost(.event, log: log, name: name, signpostID: id)
        } else {
            os_signpost(.event, log: log, name: name)
        }
    }
}
