// SPDX-License-Identifier: GPL-3.0-or-later
//
// Measured performance telemetry for the native app. Optional fields are nil
// only when the operating system or runtime genuinely did not provide that
// measurement; `unavailableMetrics` names measurements the current contract
// cannot provide at all. Nothing is estimated or fabricated.

import Darwin
import Foundation
import Metal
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
    /// Resident set size in bytes (`pti_resident_size` from `proc_pidinfo`):
    /// the pages currently resident in this process. This is the historical
    /// RSS field and is not the same measurement as physical footprint.
    var processMemoryBytes: UInt64?
    /// Physical footprint in bytes (`ri_phys_footprint` from
    /// `proc_pid_rusage`): dirty and compressed memory that the kernel charges
    /// to the process. It excludes clean file-backed pages, so it can differ
    /// from resident size in either direction, and it is the figure the
    /// system's memory-pressure accounting uses.
    var processPhysicalFootprintBytes: UInt64?
    /// Peak physical footprint over the process lifetime
    /// (`ri_lifetime_max_phys_footprint`), not a per-sample value.
    var processPeakPhysicalFootprintBytes: UInt64?
    /// Compressed memory charged to the process. `nil` until a host-memory
    /// query is exported by the FFI; unavailable is never reported as zero.
    var processCompressedBytes: UInt64?
    /// Purgeable volatile resident memory. `nil` until a host-memory query is
    /// exported by the FFI; unavailable is never reported as zero.
    var processPurgeableBytes: UInt64?
    /// Latest `DispatchSource` memory-pressure event (`normal`, `warning` or
    /// `critical`); `nil` until the first event is delivered.
    var memoryPressure: String?
    /// Bytes currently allocated by Metal resources in this process
    /// (`MTLDevice.currentAllocatedSize`); `nil` when there is no Metal device.
    var metalAllocatedBytes: UInt64?
    /// The Metal device's recommended working-set ceiling
    /// (`MTLDevice.recommendedMaxWorkingSetSize`); `nil` without a device.
    var metalRecommendedWorkingSetBytes: UInt64?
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
    /// Latest memory-pressure event from the dispatch source below.
    private(set) var memoryPressure: String?
    @ObservationIgnored private var memoryPressureSource: DispatchSourceMemoryPressure?
    private var previousCPUTimeNanoseconds: UInt64?
    private var previousCPUTimeAt: Date?

    var latest: PerformanceSample? { samples.last }

    init() {
        // A dispatch source delivers pressure transitions instead of polling.
        // The handler runs on the main queue, which is also this model's actor.
        let source = DispatchSource.makeMemoryPressureSource(
            eventMask: [.normal, .warning, .critical],
            queue: .main
        )
        source.setEventHandler { [weak self] in
            MainActor.assumeIsolated {
                guard let self, let source = self.memoryPressureSource else { return }
                self.memoryPressure = Self.memoryPressureDescription(source.data)
            }
        }
        memoryPressureSource = source
        source.resume()
    }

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
        let metal = MetalMemoryStatistics.read()
        var unavailableMetrics = Self.contractUnavailableMetrics
        if host.compressedBytes == nil {
            unavailableMetrics.append("compressed memory (the host-memory query is not exported by the FFI yet)")
        }
        if host.purgeableBytes == nil {
            unavailableMetrics.append("purgeable memory (the host-memory query is not exported by the FFI yet)")
        }
        if metal.allocatedBytes == nil {
            unavailableMetrics.append("Metal allocated size (no Metal device)")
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
            processPhysicalFootprintBytes: host.physicalFootprintBytes,
            processPeakPhysicalFootprintBytes: host.peakPhysicalFootprintBytes,
            processCompressedBytes: host.compressedBytes,
            processPurgeableBytes: host.purgeableBytes,
            memoryPressure: memoryPressure,
            metalAllocatedBytes: metal.allocatedBytes,
            metalRecommendedWorkingSetBytes: metal.recommendedWorkingSetBytes,
            processCPUPercent: cpuPercent,
            graphicsAllocationBytes: input.graphicsAllocationBytes > 0 ? UInt64(input.graphicsAllocationBytes) : nil,
            inputWidth: input.inputWidth,
            inputHeight: input.inputHeight,
            outputWidth: input.outputWidth,
            outputHeight: input.outputHeight,
            scalingSummary: input.scalingSummary,
            thermalState: Self.thermalStateDescription(ProcessInfo.processInfo.thermalState),
            unavailableMetrics: unavailableMetrics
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
        var rows = ["timestamp,session,guest_frames,guest_fps,presented_fps,last_guest_ms,avg_guest_ms,presented_frames,display_latency_median_ms,gpu_ms,memory_bytes,physical_footprint_bytes,peak_physical_footprint_bytes,compressed_bytes,purgeable_bytes,memory_pressure,metal_allocated_bytes,metal_recommended_working_set_bytes,cpu_percent,graphics_allocation_bytes,input_width,input_height,output_width,output_height,scaling,thermal_state,unavailable"]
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
                sample.processPhysicalFootprintBytes.map(String.init) ?? "",
                sample.processPeakPhysicalFootprintBytes.map(String.init) ?? "",
                sample.processCompressedBytes.map(String.init) ?? "",
                sample.processPurgeableBytes.map(String.init) ?? "",
                Self.csvEscape(sample.memoryPressure ?? ""),
                sample.metalAllocatedBytes.map(String.init) ?? "",
                sample.metalRecommendedWorkingSetBytes.map(String.init) ?? "",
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

    /// Keeps the strongest flag when the kernel delivers several at once,
    /// matching the runtime's own pressure observer.
    nonisolated static func memoryPressureDescription(_ event: DispatchSource.MemoryPressureEvent) -> String {
        if event.contains(.critical) { return "critical" }
        if event.contains(.warning) { return "warning" }
        if event.contains(.normal) { return "normal" }
        return "unknown"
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
///
/// Two different memory measurements are reported and must not be conflated:
/// resident size (RSS) counts pages currently resident, while physical
/// footprint counts the dirty and compressed memory the kernel charges to the
/// process. Neither one is a stand-in for the other.
struct HostProcessMetrics {
    var memoryBytes: UInt64?
    var physicalFootprintBytes: UInt64?
    var peakPhysicalFootprintBytes: UInt64?
    var compressedBytes: UInt64?
    var purgeableBytes: UInt64?
    var cpuTimeNanoseconds: UInt64?

    static func read() -> HostProcessMetrics {
        var info = proc_taskinfo()
        let expected = MemoryLayout<proc_taskinfo>.size
        let count = proc_pidinfo(getpid(), PROC_PIDTASKINFO, 0, &info, Int32(expected))
        let taskInfoValid = count == expected

        // `proc_pid_rusage` is the public Darwin API for the footprint ledger;
        // it does not require reproducing the TASK_VM_INFO layout in Swift.
        var usage = rusage_info_v4()
        let usageResult = withUnsafeMutablePointer(to: &usage) { pointer -> Int32 in
            // `rusage_info_t *` is `void *` in C: the kernel writes the struct
            // at the address passed, so the pointer must address `usage`
            // itself, not a separate pointer variable holding its address.
            let buffer = UnsafeMutableRawPointer(pointer).assumingMemoryBound(to: rusage_info_t?.self)
            return proc_pid_rusage(getpid(), RUSAGE_INFO_V4, buffer)
        }
        let usageValid = usageResult == 0

        return HostProcessMetrics(
            memoryBytes: taskInfoValid ? info.pti_resident_size : nil,
            physicalFootprintBytes: usageValid ? usage.ri_phys_footprint : nil,
            peakPhysicalFootprintBytes: usageValid ? usage.ri_lifetime_max_phys_footprint : nil,
            // Compressed and purgeable live in TASK_VM_INFO, which is only
            // exposed by the FFI host-memory query; unavailable stays nil.
            compressedBytes: nil,
            purgeableBytes: nil,
            cpuTimeNanoseconds: taskInfoValid ? info.pti_total_user &+ info.pti_total_system : nil
        )
    }
}

/// Metal resource accounting for the process. The device is created once and
/// reused; sizes are queried on every sample because they change.
@MainActor
enum MetalMemoryStatistics {
    private static let device: MTLDevice? = MTLCreateSystemDefaultDevice()

    static func read() -> (allocatedBytes: UInt64?, recommendedWorkingSetBytes: UInt64?) {
        guard let device else { return (nil, nil) }
        return (UInt64(device.currentAllocatedSize), device.recommendedMaxWorkingSetSize)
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
