// SPDX-License-Identifier: GPL-3.0-or-later
//
// An authored animated scene that supplies genuine temporal inputs.
//
// The scene is a zone plate (rings whose frequency rises with distance from
// the center) under a slowly panning camera, with striped quads that move,
// rotate and overlap at different depths. Xenora wrote it to test MetalFX
// temporal scaling; it is not guest content and says nothing about game
// compatibility.
//
// Every frame is rendered into three targets at the render size:
//
// - color (`rgba16Float`, linear);
// - depth (`depth32Float`, 1 is farthest), from each quad's depth;
// - motion vectors (`rg16Float`, render pixels), the difference between
//   where each vertex is now and where the same vertex was in the previous
//   frame. Both positions come from the scene description, so the vectors are
//   exact for the scene's rigid motion and contain no jitter.
//
// Jitter shifts the geometry, so the pixel center at (x, y) samples the scene
// at (x + 0.5 + jitter.x, y + 0.5 + jitter.y) render pixels, y pointing down.
//
// Scene positions are in view units: (0, 0) is the view's upper-left corner
// and (1, 1) its lower-right corner, so one description renders at any size.

import Foundation
import Metal
import simd

/// A striped quad, in view units.
struct FixtureQuad: Equatable, Sendable {
    var center: SIMD2<Float>
    var halfSize: SIMD2<Float>
    var rotation: Float = 0
    /// 0 is nearest, 1 farthest.
    var depth: Float
    /// Stripe cycles across the quad's width.
    var stripes: Float
    var colorA: SIMD3<Float>
    var colorB: SIMD3<Float>

    /// The corners, in view units, before the camera offset.
    var corners: [SIMD2<Float>] {
        let c = cos(rotation), s = sin(rotation)
        let local: [SIMD2<Float>] = [SIMD2(-1, -1), SIMD2(1, -1), SIMD2(1, 1), SIMD2(-1, 1)]
        return local.map { local in
            let p = local * halfSize
            return center + SIMD2(p.x * c - p.y * s, p.x * s + p.y * c)
        }
    }
}

/// One frame of the scene.
struct TemporalFixtureFrame: Equatable, Sendable {
    /// Subtracted from every world position: a camera at (0.1, 0) shows the
    /// world 0.1 view widths to the right.
    var camera: SIMD2<Float> = .zero
    /// Zone plate phase rate: the ring value is cos(rate × r²), r in view units.
    var zonePlateRate: Float = 400
    var backgroundA = SIMD3<Float>(0.05, 0.05, 0.08)
    var backgroundB = SIMD3<Float>(0.9, 0.9, 0.85)
    /// Drawn in order; quads are matched with the previous frame's by index.
    var quads: [FixtureQuad] = []
}

/// The animated scene the fixture window and tests use.
enum TemporalFixtureScene {
    enum Variant: Sendable { case first, second }

    static func frame(_ index: Int, variant: Variant = .first) -> TemporalFixtureFrame {
        let t = Float(index)
        var frame = TemporalFixtureFrame()
        frame.camera = SIMD2(0.04 * sin(t * 0.013), 0.03 * sin(t * 0.017))
        switch variant {
        case .first:
            frame.quads = [
                FixtureQuad(center: SIMD2(0.3 + 0.15 * sin(t * 0.021), 0.35), halfSize: SIMD2(0.12, 0.08),
                            rotation: t * 0.011, depth: 0.3, stripes: 18,
                            colorA: SIMD3(0.8, 0.15, 0.1), colorB: SIMD3(1, 0.85, 0.3)),
                FixtureQuad(center: SIMD2(0.62, 0.55 + 0.12 * sin(t * 0.016)), halfSize: SIMD2(0.16, 0.1),
                            rotation: -t * 0.007, depth: 0.5, stripes: 24,
                            colorA: SIMD3(0.1, 0.3, 0.85), colorB: SIMD3(0.7, 0.9, 1)),
                FixtureQuad(center: SIMD2(0.45 + 0.1 * cos(t * 0.019), 0.7), halfSize: SIMD2(0.09, 0.09),
                            rotation: t * 0.023, depth: 0.2, stripes: 12,
                            colorA: SIMD3(0.1, 0.6, 0.2), colorB: SIMD3(0.9, 1, 0.6)),
            ]
        case .second:
            frame.backgroundA = SIMD3(0.35, 0.05, 0.3)
            frame.backgroundB = SIMD3(0.95, 0.8, 0.95)
            frame.zonePlateRate = 260
            frame.quads = [
                FixtureQuad(center: SIMD2(0.7, 0.3), halfSize: SIMD2(0.2, 0.12), rotation: 0.4 + t * 0.009,
                            depth: 0.4, stripes: 30, colorA: SIMD3(0.05, 0.05, 0.05), colorB: SIMD3(1, 1, 1)),
            ]
        }
        return frame
    }
}

/// The 2, 3 Halton sequence, centered on zero: a common low-discrepancy jitter
/// pattern. `index` starts at 0; the sequence repeats after `period` frames.
enum TemporalJitterSequence {
    static let period = 32

    static func offset(_ index: Int) -> SIMD2<Float> {
        let i = (index % period + period) % period + 1
        return SIMD2(halton(i, base: 2) - 0.5, halton(i, base: 3) - 0.5)
    }

    static func halton(_ index: Int, base: Int) -> Float {
        var result: Float = 0
        var fraction = 1 / Float(base)
        var i = index
        while i > 0 {
            result += Float(i % base) * fraction
            i /= base
            fraction /= Float(base)
        }
        return result
    }
}

/// The fixture's render targets at one size.
struct TemporalFixtureTargets {
    var size: PixelSize
    var color: MTLTexture
    var depth: MTLTexture
    var motion: MTLTexture
    /// Increases each time targets are created, for `renderTargetGeneration`.
    var generation: UInt64
}

enum TemporalFixtureError: Error, Equatable, LocalizedError {
    case pipeline(String)
    case targetAllocation(PixelSize)
    case quadCountChanged(previous: Int, current: Int)

    var errorDescription: String? {
        switch self {
        case .pipeline(let detail): "The temporal fixture's Metal pipeline could not be built: \(detail)"
        case .targetAllocation(let size): "Metal could not allocate the temporal fixture's \(size) render targets."
        case let .quadCountChanged(previous, current):
            "The previous frame has \(previous) quads and this one \(current), so motion vectors cannot be computed."
        }
    }
}

/// Renders `TemporalFixtureFrame`s. Not thread-safe.
final class TemporalFixtureRenderer {
    static let colorFormat = MTLPixelFormat.rgba16Float
    static let depthFormat = MTLPixelFormat.depth32Float
    static let motionFormat = MTLPixelFormat.rg16Float

    let device: MTLDevice
    private let pipeline: MTLRenderPipelineState
    private let depthState: MTLDepthStencilState
    private var generation: UInt64 = 0

    init(device: MTLDevice) throws(TemporalFixtureError) {
        self.device = device
        do {
            let library = try device.makeLibrary(source: Self.shaderSource, options: nil)
            let descriptor = MTLRenderPipelineDescriptor()
            descriptor.label = "Xenora temporal fixture"
            descriptor.vertexFunction = library.makeFunction(name: "fixture_vertex")
            descriptor.fragmentFunction = library.makeFunction(name: "fixture_fragment")
            descriptor.colorAttachments[0].pixelFormat = Self.colorFormat
            descriptor.colorAttachments[1].pixelFormat = Self.motionFormat
            descriptor.depthAttachmentPixelFormat = Self.depthFormat
            pipeline = try device.makeRenderPipelineState(descriptor: descriptor)
        } catch {
            throw .pipeline(error.localizedDescription)
        }
        let depthDescriptor = MTLDepthStencilDescriptor()
        depthDescriptor.depthCompareFunction = .lessEqual
        depthDescriptor.isDepthWriteEnabled = true
        guard let depthState = device.makeDepthStencilState(descriptor: depthDescriptor) else {
            throw .pipeline("no depth state")
        }
        self.depthState = depthState
    }

    /// Allocates private targets usable as render targets and shader inputs,
    /// plus `extraUsage` (for example what a MetalFX scaler requires).
    func makeTargets(size: PixelSize, extraUsage: MTLTextureUsage = []) throws(TemporalFixtureError) -> TemporalFixtureTargets {
        func texture(_ format: MTLPixelFormat, _ label: String) -> MTLTexture? {
            let descriptor = MTLTextureDescriptor.texture2DDescriptor(
                pixelFormat: format, width: size.width, height: size.height, mipmapped: false)
            descriptor.storageMode = .private
            descriptor.usage = MTLTextureUsage([.renderTarget, .shaderRead]).union(extraUsage)
            let texture = device.makeTexture(descriptor: descriptor)
            texture?.label = label
            return texture
        }
        guard !size.isEmpty,
              let color = texture(Self.colorFormat, "Xenora fixture color"),
              let depth = texture(Self.depthFormat, "Xenora fixture depth"),
              let motion = texture(Self.motionFormat, "Xenora fixture motion") else {
            throw .targetAllocation(size)
        }
        generation += 1
        return TemporalFixtureTargets(size: size, color: color, depth: depth, motion: motion, generation: generation)
    }

    /// Encodes one frame. Without `previous`, motion vectors are zero, which
    /// is correct only when history is reset for this frame.
    func encode(
        _ frame: TemporalFixtureFrame,
        previous: TemporalFixtureFrame?,
        jitter: SIMD2<Float>,
        into targets: TemporalFixtureTargets,
        commandBuffer: MTLCommandBuffer
    ) throws(TemporalFixtureError) {
        let vertices = try Self.vertices(frame, previous: previous ?? frame)
        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = targets.color
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        pass.colorAttachments[0].clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 1)
        pass.colorAttachments[1].texture = targets.motion
        pass.colorAttachments[1].loadAction = .clear
        pass.colorAttachments[1].storeAction = .store
        pass.colorAttachments[1].clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 0)
        pass.depthAttachment.texture = targets.depth
        pass.depthAttachment.loadAction = .clear
        pass.depthAttachment.storeAction = .store
        pass.depthAttachment.clearDepth = 1
        guard let encoder = commandBuffer.makeRenderCommandEncoder(descriptor: pass) else { return }
        encoder.label = "Xenora temporal fixture"
        encoder.setRenderPipelineState(pipeline)
        encoder.setDepthStencilState(depthState)
        var uniforms = SIMD4<Float>(Float(targets.size.width), Float(targets.size.height), jitter.x, jitter.y)
        encoder.setVertexBytes(&uniforms, length: MemoryLayout<SIMD4<Float>>.stride, index: 1)
        vertices.withUnsafeBytes { bytes in
            encoder.setVertexBytes(bytes.baseAddress!, length: bytes.count, index: 0)
        }
        encoder.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: vertices.count)
        encoder.endEncoding()
    }

    /// One vertex: current and previous view position, pattern inputs and colors.
    struct Vertex: Equatable {
        /// xy: current position, zw: previous position, in view units.
        var position: SIMD4<Float>
        /// xy: pattern coordinate, z: 0 for the zone plate, 1 for stripes,
        /// w: zone plate rate or stripe cycles.
        var pattern: SIMD4<Float>
        /// rgb: first color, a: depth.
        var colorA: SIMD4<Float>
        var colorB: SIMD4<Float>
    }

    static func vertices(_ frame: TemporalFixtureFrame, previous: TemporalFixtureFrame) throws(TemporalFixtureError) -> [Vertex] {
        guard frame.quads.count == previous.quads.count else {
            throw .quadCountChanged(previous: previous.quads.count, current: frame.quads.count)
        }
        var vertices: [Vertex] = []
        vertices.reserveCapacity(6 * (frame.quads.count + 1))
        func quad(_ current: [SIMD2<Float>], _ previous: [SIMD2<Float>], _ pattern: [SIMD2<Float>],
                  kind: Float, rate: Float, depth: Float, a: SIMD3<Float>, b: SIMD3<Float>) {
            for index in [0, 1, 2, 0, 2, 3] {
                vertices.append(Vertex(
                    position: SIMD4(lowHalf: current[index], highHalf: previous[index]),
                    pattern: SIMD4(pattern[index].x, pattern[index].y, kind, rate),
                    colorA: SIMD4(a, depth),
                    colorB: SIMD4(b, 0)
                ))
            }
        }
        // The background covers the view. Its pattern is fixed in the world,
        // so the previous view position of each corner follows the camera.
        let view: [SIMD2<Float>] = [SIMD2(0, 0), SIMD2(1, 0), SIMD2(1, 1), SIMD2(0, 1)]
        let world = view.map { $0 + frame.camera }
        quad(view, world.map { $0 - previous.camera }, world, kind: 0, rate: frame.zonePlateRate,
             depth: 1, a: frame.backgroundA, b: frame.backgroundB)
        let local: [SIMD2<Float>] = [SIMD2(-1, -1), SIMD2(1, -1), SIMD2(1, 1), SIMD2(-1, 1)]
        for (current, before) in zip(frame.quads, previous.quads) {
            quad(current.corners.map { $0 - frame.camera }, before.corners.map { $0 - previous.camera }, local,
                 kind: 1, rate: current.stripes, depth: current.depth, a: current.colorA, b: current.colorB)
        }
        return vertices
    }

    static let shaderSource = """
    #include <metal_stdlib>
    using namespace metal;

    struct FixtureVertex {
        float4 position;
        float4 pattern;
        float4 colorA;
        float4 colorB;
    };

    struct FixtureOut {
        float4 position [[position]];
        float2 motion;
        float4 pattern;
        float3 colorA;
        float3 colorB;
    };

    vertex FixtureOut fixture_vertex(uint vid [[vertex_id]],
                                     const device FixtureVertex *vertices [[buffer(0)]],
                                     constant float4 &uniforms [[buffer(1)]]) {
        FixtureVertex v = vertices[vid];
        float2 size = uniforms.xy;
        float2 jitter = uniforms.zw;
        float2 current = v.position.xy * size;
        float2 previous = v.position.zw * size;
        // Shifting the geometry by -jitter samples the scene at +jitter.
        float2 sampled = current - jitter;
        FixtureOut out;
        out.position = float4(sampled.x / size.x * 2.0 - 1.0, 1.0 - sampled.y / size.y * 2.0, v.colorA.w, 1.0);
        out.motion = previous - current;
        out.pattern = v.pattern;
        out.colorA = v.colorA.rgb;
        out.colorB = v.colorB.rgb;
        return out;
    }

    struct FixtureTargets {
        float4 color [[color(0)]];
        float2 motion [[color(1)]];
    };

    fragment FixtureTargets fixture_fragment(FixtureOut in [[stage_in]]) {
        float value;
        if (in.pattern.z < 0.5) {
            float2 d = in.pattern.xy - 0.5;
            value = 0.5 + 0.5 * cos(in.pattern.w * dot(d, d));
        } else {
            value = 0.5 + 0.5 * cos(M_PI_F * in.pattern.w * in.pattern.x);
        }
        FixtureTargets out;
        out.color = float4(mix(in.colorA, in.colorB, value), 1.0);
        out.motion = in.motion;
        return out;
    }
    """
}
