// SPDX-License-Identifier: GPL-3.0-or-later

import AppKit
import IOSurface
import Metal
import MetalKit
import QuartzCore
import SwiftUI

private let videoPresentationShader = """
#include <metal_stdlib>
using namespace metal;

struct VideoVertexOut {
    float4 position [[position]];
    float2 uv;
};

vertex VideoVertexOut video_vertex(uint vid [[vertex_id]]) {
    const float2 positions[4] = {
        float2(-1.0, -1.0), float2(1.0, -1.0),
        float2(-1.0,  1.0), float2(1.0,  1.0)
    };
    const float2 uvs[4] = {
        float2(0.0, 1.0), float2(1.0, 1.0),
        float2(0.0, 0.0), float2(1.0, 0.0)
    };
    return {float4(positions[vid], 0.0, 1.0), uvs[vid]};
}

fragment float4 video_bgra(VideoVertexOut in [[stage_in]],
                           texture2d<float> image [[texture(0)]]) {
    constexpr sampler nearest(coord::normalized, address::clamp_to_edge, filter::nearest);
    return image.sample(nearest, in.uv);
}

fragment float4 video_nv12(VideoVertexOut in [[stage_in]],
                           texture2d<float> luma [[texture(0)]],
                           texture2d<float> chroma [[texture(1)]],
                           constant uint2& flags [[buffer(0)]]) {
    uint2 dimensions = uint2(luma.get_width(), luma.get_height());
    uint2 pixel = min(uint2(in.uv * float2(dimensions)), dimensions - 1);
    // Each source luma texel uses the chroma texel of its 2x2 NV12 block.
    // This also handles source dimensions that are odd.
    float yByte = luma.read(pixel).r * 255.0f;
    float2 uvBytes = chroma.read(pixel / 2).rg * 255.0f;
    bool fullRange = flags.y != 0;
    float y = fullRange ? yByte / 255.0f : (yByte - 16.0f) / 219.0f;
    float2 cbcr = (uvBytes - 128.0f) / (fullRange ? 255.0f : 224.0f);
    float kr = flags.x == 0 ? 0.299f : 0.2126f;
    float kb = flags.x == 0 ? 0.114f : 0.0722f;
    float kg = 1.0f - kr - kb;
    float r = y + 2.0f * (1.0f - kr) * cbcr.y;
    float b = y + 2.0f * (1.0f - kb) * cbcr.x;
    float g = (y - kr * r - kb * b) / kg;
    return float4(clamp(float3(r, g, b), 0.0f, 1.0f), 1.0f);
}
"""

enum VideoMetalPresentationError: LocalizedError, Equatable {
    case noMetalDevice
    case noCommandQueue
    case missingShaderFunction
    case missingColorMatrix
    case wrongDevice
    case invalidTarget
    case commandCreationFailed
    case commandFailed(String)
    case renderBusy

    var errorDescription: String? {
        switch self {
        case .noMetalDevice: "No Metal device is available for video presentation."
        case .noCommandQueue: "Could not create the video presentation command queue."
        case .missingShaderFunction: "The video presentation shader is incomplete."
        case .missingColorMatrix: "NV12 video presentation requires an explicit color matrix."
        case .wrongDevice: "The video textures and target must use the render device."
        case .invalidTarget: "The video presentation target must be a separate BGRA8Unorm 2D render target."
        case .commandCreationFailed: "Could not encode the video presentation command."
        case let .commandFailed(detail): "Video presentation failed: \(detail)"
        case .renderBusy: "A video presentation command is already in flight."
        }
    }
}

/// Direct fragment sampling of Core Video's imported textures. One command can
/// be in flight, and its imported owner remains alive until Metal completes it.
/// Both formats use nearest-neighbor presentation, and letterboxing is opaque
/// black. The explicit matrix governs NV12 only; BGRA channels pass through.
@MainActor
final class VideoMetalRenderer {
    private let device: MTLDevice
    private let queue: MTLCommandQueue
    private let bgraPipeline: MTLRenderPipelineState
    private let nv12Pipeline: MTLRenderPipelineState
    private var rendering = false

    init(device: MTLDevice) throws {
        guard let queue = device.makeCommandQueue() else {
            throw VideoMetalPresentationError.noCommandQueue
        }
        let library = try device.makeLibrary(source: videoPresentationShader, options: nil)
        guard let vertex = library.makeFunction(name: "video_vertex"),
              let bgra = library.makeFunction(name: "video_bgra"),
              let nv12 = library.makeFunction(name: "video_nv12") else {
            throw VideoMetalPresentationError.missingShaderFunction
        }
        let descriptor = MTLRenderPipelineDescriptor()
        descriptor.vertexFunction = vertex
        descriptor.colorAttachments[0].pixelFormat = .bgra8Unorm
        descriptor.fragmentFunction = bgra
        bgraPipeline = try device.makeRenderPipelineState(descriptor: descriptor)
        descriptor.fragmentFunction = nv12
        nv12Pipeline = try device.makeRenderPipelineState(descriptor: descriptor)
        self.device = device
        self.queue = queue
    }

    private static func rootTexture(_ texture: MTLTexture) -> MTLTexture {
        var root = texture
        while let parent = root.parent { root = parent }
        return root
    }

    private static func aliases(_ first: MTLTexture, _ second: MTLTexture) -> Bool {
        let firstRoot = rootTexture(first)
        let secondRoot = rootTexture(second)
        if firstRoot === secondRoot { return true }
        // Independent Metal views of the same Core Video backing are not
        // separate render targets, even if their Swift objects differ.
        if let firstSurface = firstRoot.iosurface, let secondSurface = secondRoot.iosurface {
            return IOSurfaceGetID(firstSurface) == IOSurfaceGetID(secondSurface)
        }
        return false
    }

    /// Render into a caller-supplied texture for native readback, or present a
    /// drawable backed by that texture. A nil frame clears the entire target.
    func render(
        _ input: ImportedVideoTextures?, matrix: VideoColorMatrix?, into target: MTLTexture,
        presenting drawable: CAMetalDrawable? = nil
    ) async throws {
        guard !rendering else { throw VideoMetalPresentationError.renderBusy }
        guard target.device === device,
              input?.textures.allSatisfy({ $0.device === device }) ?? true else {
            throw VideoMetalPresentationError.wrongDevice
        }
        guard target.pixelFormat == .bgra8Unorm,
              target.textureType == .type2D,
              target.sampleCount == 1,
              target.usage == .unknown || target.usage.contains(.renderTarget),
              input?.textures.allSatisfy({ !Self.aliases($0, target) }) ?? true,
              drawable == nil || drawable?.texture === target else {
            throw VideoMetalPresentationError.invalidTarget
        }
        if let input, input.format != .bgra, matrix == nil {
            throw VideoMetalPresentationError.missingColorMatrix
        }
        rendering = true
        defer { rendering = false }
        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = target
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        pass.colorAttachments[0].clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 1)
        guard let command = queue.makeCommandBuffer(),
              let encoder = command.makeRenderCommandEncoder(descriptor: pass) else {
            throw VideoMetalPresentationError.commandCreationFailed
        }
        if let input {
            let source = input.textures[0]
            let fitted = GuestSurfaceRenderer.aspectFitPixels(
                content: PixelSize(width: source.width, height: source.height),
                into: PixelSize(width: target.width, height: target.height)
            )
            encoder.setViewport(MTLViewport(
                originX: Double(fitted.x), originY: Double(fitted.y),
                width: Double(fitted.size.width), height: Double(fitted.size.height),
                znear: 0, zfar: 1
            ))
            encoder.setFragmentTexture(source, index: 0)
            if input.format == .bgra {
                encoder.setRenderPipelineState(bgraPipeline)
            } else if let matrix {
                encoder.setRenderPipelineState(nv12Pipeline)
                encoder.setFragmentTexture(input.textures[1], index: 1)
                var flags = SIMD2<UInt32>(matrix.rawValue, input.format == .nv12FullRange ? 1 : 0)
                encoder.setFragmentBytes(&flags, length: MemoryLayout<SIMD2<UInt32>>.stride, index: 0)
            }
            encoder.drawPrimitives(type: .triangleStrip, vertexStart: 0, vertexCount: 4)
        }
        encoder.endEncoding()
        if let drawable { command.present(drawable) }
        let failure: String? = await withCheckedContinuation { continuation in
            command.addCompletedHandler { finished in
                continuation.resume(returning: finished.status == .completed ? nil :
                    (finished.error?.localizedDescription ?? "Metal status \(finished.status.rawValue)"))
            }
            command.commit()
        }
        withExtendedLifetime(input) {}
        if let failure { throw VideoMetalPresentationError.commandFailed(failure) }
    }
}

/// On-demand native view. A frame received while a command is in flight
/// replaces the pending frame, so the view holds at most the latest frame and
/// the frame whose GPU work is outstanding.
struct VideoMetalPresentation: NSViewRepresentable {
    let frame: ImportedVideoTextures?
    let matrix: VideoColorMatrix?
    let onRendererError: (String) -> Void

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeNSView(context: Context) -> MTKView {
        let view = MTKView(frame: .zero, device: frame?.textures.first?.device ?? MTLCreateSystemDefaultDevice())
        view.colorPixelFormat = .bgra8Unorm
        view.framebufferOnly = true
        view.isPaused = true
        view.enableSetNeedsDisplay = true
        view.autoResizeDrawable = true
        context.coordinator.onRendererError = onRendererError
        context.coordinator.attach(view)
        context.coordinator.update(frame: frame, matrix: matrix, view: view)
        view.setNeedsDisplay(view.bounds)
        return view
    }

    func updateNSView(_ view: MTKView, context: Context) {
        context.coordinator.onRendererError = onRendererError
        context.coordinator.update(frame: frame, matrix: matrix, view: view)
    }

    @MainActor
    final class Coordinator: NSObject, MTKViewDelegate {
        private var renderer: VideoMetalRenderer?
        private var setupError: String?
        private var frame: ImportedVideoTextures?
        private var matrix: VideoColorMatrix?
        private var drawing = false
        private var redrawPending = false
        var onRendererError: ((String) -> Void)?

        func attach(_ view: MTKView) {
            do {
                guard let device = view.device else { throw VideoMetalPresentationError.noMetalDevice }
                renderer = try VideoMetalRenderer(device: device)
                view.delegate = self
            } catch {
                setupError = error.localizedDescription
            }
        }

        func update(frame: ImportedVideoTextures?, matrix: VideoColorMatrix?, view: MTKView) {
            guard self.frame !== frame || self.matrix != matrix else { return }
            self.frame = frame
            self.matrix = matrix
            if let setupError, frame != nil {
                let report = onRendererError
                Task { @MainActor in report?(setupError) }
            }
            view.setNeedsDisplay(view.bounds)
        }

        func mtkView(_ view: MTKView, drawableSizeWillChange size: CGSize) {
            view.setNeedsDisplay(view.bounds)
        }

        func draw(in view: MTKView) {
            guard let renderer else { return }
            guard !drawing else {
                redrawPending = true
                return
            }
            guard let drawable = view.currentDrawable else { return }
            drawing = true
            redrawPending = false
            let input = frame
            let inputMatrix = matrix
            let report = onRendererError
            Task { @MainActor [weak self, weak view] in
                do {
                    try await renderer.render(input, matrix: inputMatrix, into: drawable.texture, presenting: drawable)
                } catch {
                    report?(error.localizedDescription)
                }
                guard let self else { return }
                self.drawing = false
                if self.redrawPending, let view {
                    view.setNeedsDisplay(view.bounds)
                }
            }
        }
    }
}
