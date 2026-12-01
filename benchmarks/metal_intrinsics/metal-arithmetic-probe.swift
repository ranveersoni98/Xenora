// SPDX-License-Identifier: GPL-3.0-or-later

import Foundation
import Metal

precondition(CommandLine.arguments.count == 5, "source input_bin output_bin samples")
let arguments = CommandLine.arguments
let source = try String(contentsOfFile: arguments[1], encoding: .utf8)
let entry = "arithmetic_probe"
let samples = Int(arguments[4])!
precondition((1...50).contains(samples), "samples must be in 1...50")
let inputURL = URL(fileURLWithPath: arguments[2]).resolvingSymlinksInPath()
let outputURL = URL(fileURLWithPath: arguments[3]).resolvingSymlinksInPath()
precondition(inputURL.path != outputURL.path, "input and output must be distinct")
let inputs = try Data(contentsOf: inputURL, options: .mappedIfSafe)
let inputStride = 8
let outputStride = 4
precondition(!inputs.isEmpty && inputs.count.isMultiple(of: inputStride), "input must be a nonzero exact multiple of \(inputStride) bytes")
precondition(inputs.count <= 64 * 1024 * 1024, "input exceeds 64 MiB")
let records = inputs.count / inputStride

let device = MTLCreateSystemDefaultDevice()!
let options = MTLCompileOptions()
options.mathMode = .safe
options.mathFloatingPointFunctions = .precise
let library = try device.makeLibrary(source: source, options: options)
let function = library.makeFunction(name: entry)!
let pipeline = try device.makeComputePipelineState(function: function)
let input = inputs.withUnsafeBytes {
    device.makeBuffer(bytes: $0.baseAddress!, length: $0.count, options: .storageModeShared)!
}
let output = device.makeBuffer(length: records * outputStride, options: .storageModeShared)!
let queue = device.makeCommandQueue()!
let group = min(pipeline.threadExecutionWidth, pipeline.maxTotalThreadsPerThreadgroup, records)
var gpuSeconds: [Double] = []
for iteration in 0...samples {
    let command = queue.makeCommandBuffer()!
    let encoder = command.makeComputeCommandEncoder()!
    encoder.setComputePipelineState(pipeline)
    encoder.setBuffer(input, offset: 0, index: 0)
    encoder.setBuffer(output, offset: 0, index: 1)
    encoder.dispatchThreads(
        MTLSize(width: records, height: 1, depth: 1),
        threadsPerThreadgroup: MTLSize(width: group, height: 1, depth: 1))
    encoder.endEncoding()
    command.commit()
    command.waitUntilCompleted()
    precondition(command.status == .completed, "GPU command error: \(String(describing: command.error))")
    guard iteration > 0 else { continue }
    let duration = command.gpuEndTime - command.gpuStartTime
    precondition(duration.isFinite && duration >= 0, "negative or non-finite GPU duration")
    gpuSeconds.append(duration)
}
let result = Data(bytes: output.contents(), count: records * outputStride)
try result.write(to: outputURL, options: .atomic)
let payload: [String: Any] = [
    "device": device.name,
    "os": ProcessInfo.processInfo.operatingSystemVersionString,
    "math_mode": "safe",
    "math_floating_point_functions": "precise",
    "metal_api_validation": ProcessInfo.processInfo.environment["MTL_DEBUG_LAYER"] ?? "unset",
    "metal_shader_validation": ProcessInfo.processInfo.environment["MTL_SHADER_VALIDATION"] ?? "unset",
    "gpu_seconds": gpuSeconds,
    "record_count": records,
]
let json = try JSONSerialization.data(withJSONObject: payload)
print(String(data: json, encoding: .utf8)!)
