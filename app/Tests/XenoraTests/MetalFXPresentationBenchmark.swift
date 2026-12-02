// SPDX-License-Identifier: GPL-3.0-or-later
//
// Opt-in measurement of the Guest Presentation command buffer with
// conventional filtering and with MetalFX spatial scaling. It is disabled
// unless XENORA_METALFX_BENCHMARK=1, so ordinary test runs neither pass nor
// time it. Run it on an idle machine in release with Metal validation off:
//
//   XENORA_METALFX_BENCHMARK=1 swift test --package-path app -c release \
//       --filter MetalFXPresentationBenchmark -Xlinker -L -Xlinker <rust release dir>
//
// Each sample is one command buffer's GPU time (`gpuEndTime - gpuStartTime`),
// covering the MetalFX pass when used and the final draw. Both paths draw the
// same guest frame into the same target, so the difference is the cost of
// MetalFX in this presenter. It says nothing about guest rendering cost,
// which presentation scaling does not change.

import Foundation
import Metal
import MetalFX
import Testing
@testable import Xenora

private let benchmarkEnabled = ProcessInfo.processInfo.environment["XENORA_METALFX_BENCHMARK"] == "1"
    && (MTLCreateSystemDefaultDevice().map(MTLFXSpatialScalerDescriptor.supportsDevice) ?? false)

@MainActor
@Suite(.enabled(if: benchmarkEnabled, "set XENORA_METALFX_BENCHMARK=1 on a MetalFX-capable Mac"))
struct MetalFXPresentationBenchmark {
    struct Case: Sendable, CustomStringConvertible {
        var input: PixelSize
        var target: PixelSize
        var description: String { "\(input) → \(target)" }
    }

    nonisolated static let cases = [
        Case(input: PixelSize(width: 256, height: 256), target: PixelSize(width: 1400, height: 1400)),
        Case(input: PixelSize(width: 960, height: 540), target: PixelSize(width: 1920, height: 1080)),
        Case(input: PixelSize(width: 1280, height: 720), target: PixelSize(width: 2560, height: 1440)),
    ]
    nonisolated static let warmUp = 20
    nonisolated static let samples = 200

    private func gpuMilliseconds(
        renderer: GuestSurfaceRenderer, queue: MTLCommandQueue, target: MTLTexture
    ) throws -> (plan: PresentationScalingPlan?, milliseconds: [Double]) {
        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = target
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        var plan: PresentationScalingPlan?
        var times: [Double] = []
        for index in 0..<(Self.warmUp + Self.samples) {
            let command = try #require(queue.makeCommandBuffer())
            plan = renderer.encodePresentation(
                into: pass, target: PixelSize(width: target.width, height: target.height),
                commandBuffer: command, liveResize: false)
            command.commit()
            command.waitUntilCompleted()
            try #require(command.status == .completed)
            if index >= Self.warmUp {
                times.append((command.gpuEndTime - command.gpuStartTime) * 1000)
            }
        }
        return (plan, times.sorted())
    }

    private func percentile(_ sorted: [Double], _ fraction: Double) -> Double {
        sorted[min(sorted.count - 1, Int((Double(sorted.count - 1) * fraction).rounded()))]
    }

    @Test(arguments: cases)
    func conventionalVersusMetalFXSpatial(_ benchmark: Case) throws {
        let device = try #require(MTLCreateSystemDefaultDevice())
        let queue = try #require(device.makeCommandQueue())
        let renderer = try GuestSurfaceRenderer(device: device)
        var rgba = [UInt8](repeating: 0, count: benchmark.input.width * benchmark.input.height * 4)
        for index in stride(from: 0, to: rgba.count, by: 4) {
            let pixel = index / 4
            rgba[index] = UInt8(truncatingIfNeeded: pixel % benchmark.input.width)
            rgba[index + 1] = UInt8(truncatingIfNeeded: pixel / benchmark.input.width)
            rgba[index + 2] = UInt8(truncatingIfNeeded: (pixel * 7) >> 3)
            rgba[index + 3] = 255
        }
        renderer.update(frame: LiveGuestFrame(
            sequence: 1, width: benchmark.input.width, height: benchmark.input.height,
            presentedNanoseconds: 0, rgba: Data(rgba), sha256: [UInt8](repeating: 0, count: 32)))
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm, width: benchmark.target.width, height: benchmark.target.height,
            mipmapped: false)
        descriptor.usage = [.renderTarget]
        descriptor.storageMode = .private
        let target = try #require(device.makeTexture(descriptor: descriptor))

        renderer.scaling = .off
        let conventional = try gpuMilliseconds(renderer: renderer, queue: queue, target: target)
        renderer.scaling = .metalFXSpatial
        let metalFX = try gpuMilliseconds(renderer: renderer, queue: queue, target: target)
        #expect(conventional.plan?.path == .conventional)
        #expect(metalFX.plan?.path == .metalFXSpatial)
        #expect(renderer.metalFXScalerCreations == 1)

        let validation = ProcessInfo.processInfo.environment["MTL_DEBUG_LAYER"] == "1" ? "on" : "off"
        print(String(
            format: "metalfx-benchmark: device=%@ case=%@ output=%@ samples=%d validation=%@ "
                + "conventional_median_ms=%.4f conventional_p95_ms=%.4f "
                + "metalfx_median_ms=%.4f metalfx_p95_ms=%.4f",
            device.name, benchmark.description, metalFX.plan?.output.description ?? "-",
            Self.samples, validation,
            percentile(conventional.milliseconds, 0.5), percentile(conventional.milliseconds, 0.95),
            percentile(metalFX.milliseconds, 0.5), percentile(metalFX.milliseconds, 0.95)))
    }
}
