// SPDX-License-Identifier: GPL-3.0-or-later

import Metal

/// Equal whole-pixel panels. An odd drawable width leaves one clear pixel
/// between them, so both images have exactly the same available area.
struct TemporalComparisonLayout: Equatable, Sendable {
    let drawable: PixelSize
    let panelSize: PixelSize
    let leftX: Int
    let rightX: Int

    init?(drawable: PixelSize) {
        guard drawable.width >= 2, drawable.height > 0 else { return nil }
        self.drawable = drawable
        panelSize = PixelSize(width: drawable.width / 2, height: drawable.height)
        leftX = 0
        rightX = drawable.width - panelSize.width
    }
}

/// Presents the fixture's raw color and its applied scaling result in one
/// render pass with the fixture's existing fullscreen triangle pipeline.
/// Both textures belong to the same rendered frame.
@MainActor
enum TemporalComparisonPresentation {
    static func encode(
        raw: MTLTexture, applied: MTLTexture, layout: TemporalComparisonLayout,
        pipeline: MTLRenderPipelineState, nearestSampler: MTLSamplerState,
        linearSampler: MTLSamplerState, pass: MTLRenderPassDescriptor,
        commandBuffer: MTLCommandBuffer
    ) -> Bool {
        let device = commandBuffer.device
        guard let destination = pass.colorAttachments[0].texture,
              destination.device === device, raw.device === device, applied.device === device,
              pipeline.device === device, nearestSampler.device === device, linearSampler.device === device,
              destination.textureType == .type2D, destination.sampleCount == 1,
              destination.pixelFormat == TemporalFixturePresenter.drawableFormat,
              destination.usage == .unknown || destination.usage.contains(.renderTarget),
              raw.pixelFormat == TemporalFixtureRenderer.colorFormat,
              applied.pixelFormat == TemporalFixtureRenderer.colorFormat,
              raw.usage == .unknown || raw.usage.contains(.shaderRead),
              applied.usage == .unknown || applied.usage.contains(.shaderRead),
              raw.sampleCount == 1, applied.sampleCount == 1,
              destination.width == layout.drawable.width,
              destination.height == layout.drawable.height,
              raw.textureType == .type2D, applied.textureType == .type2D else { return false }

        // Clear letterboxing and the odd center column on every frame, even
        // when the two draws do not cover every pixel of the drawable.
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        pass.colorAttachments[0].clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 1)
        guard let encoder = commandBuffer.makeRenderCommandEncoder(descriptor: pass) else { return false }
        encoder.label = "Xenora temporal fixture comparison"
        encoder.setRenderPipelineState(pipeline)

        func draw(_ texture: MTLTexture, at x: Int, sampler: MTLSamplerState) {
            let fit = GuestSurfaceRenderer.aspectFitPixels(
                content: PixelSize(width: texture.width, height: texture.height), into: layout.panelSize)
            encoder.setViewport(MTLViewport(
                originX: Double(x + fit.x), originY: Double(fit.y),
                width: Double(fit.size.width), height: Double(fit.size.height), znear: 0, zfar: 1))
            encoder.setScissorRect(MTLScissorRect(x: x + fit.x, y: fit.y, width: fit.size.width, height: fit.size.height))
            encoder.setFragmentTexture(texture, index: 0)
            encoder.setFragmentSamplerState(sampler, index: 0)
            encoder.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3)
        }
        draw(raw, at: layout.leftX, sampler: nearestSampler)
        draw(applied, at: layout.rightX, sampler: linearSampler)
        encoder.endEncoding()
        return true
    }
}
