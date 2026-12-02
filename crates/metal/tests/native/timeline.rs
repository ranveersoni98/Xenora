// SPDX-License-Identifier: GPL-3.0-or-later

use std::ffi::c_void;
use std::mem::size_of_val;
use std::ptr::NonNull;
use std::time::Duration;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBlitCommandEncoder, MTLBuffer, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder,
    MTLCompileOptions, MTLComputeCommandEncoder, MTLComputePipelineState, MTLDevice, MTLLibrary,
    MTLLoadAction, MTLPixelFormat, MTLPrimitiveType, MTLRenderCommandEncoder,
    MTLRenderPassDescriptor, MTLRenderPipelineDescriptor, MTLRenderPipelineState,
    MTLResourceOptions, MTLSize, MTLStorageMode, MTLStoreAction, MTLTexture, MTLTextureDescriptor,
    MTLTextureUsage, MTLViewport,
};
use xenora_metal::{MAX_TIMELINE_IN_FLIGHT, MetalError, MetalTimelineQueue};

use super::{context, native};

const CHAIN_COMPUTE: &str = r"
#include <metal_stdlib>
using namespace metal;
kernel void produce(device uint *data [[buffer(0)]], uint id [[thread_position_in_grid]]) {
    if (id < 4u) {
        data[id] += 7u;
    }
}
kernel void consume(texture2d<float, access::read> image [[texture(0)]],
                    device uchar *output [[buffer(0)]],
                    uint id [[thread_position_in_grid]]) {
    if (id < 16u) {
        float4 color = image.read(uint2(id % 4u, id / 4u));
        output[id * 4u] = uchar(color.x * 255.0f);
        output[id * 4u + 1u] = uchar(color.y * 255.0f);
        output[id * 4u + 2u] = uchar(color.z * 255.0f);
        output[id * 4u + 3u] = uchar(color.w * 255.0f);
    }
}
";

const CHAIN_RENDER: &str = r"
#include <metal_stdlib>
using namespace metal;
struct VertexOut {
    float4 position [[position]];
    float4 color;
};
vertex VertexOut chain_vertex(uint id [[vertex_id]],
                              device const uint *data [[buffer(0)]]) {
    float x = id == 1u ? 3.0f : -1.0f;
    float y = id == 2u ? 3.0f : -1.0f;
    bool correct = data[0] == 8u && data[1] == 9u && data[2] == 10u && data[3] == 11u;
    return {float4(x, y, 0.5f, 1.0f), correct ? float4(0.0f, 1.0f, 0.0f, 1.0f)
                                               : float4(1.0f, 0.0f, 0.0f, 1.0f)};
}
fragment float4 chain_fragment(VertexOut input [[stage_in]]) {
    return input.color;
}
";

const BUMP: &str = r"
#include <metal_stdlib>
using namespace metal;
kernel void bump(device uint *output [[buffer(0)]], uint id [[thread_position_in_grid]]) {
    if (id == 0u) {
        output[0] += 1u;
    }
}
";

const SPIN: &str = r"
#include <metal_stdlib>
using namespace metal;
kernel void spin(device uint *output [[buffer(0)]]) {
    uint value = 1u;
    for (uint index = 0u; index < 5000000u; ++index) {
        value = value * 1664525u + 1013904223u;
    }
    output[0] = value;
}
";

const COPY_PLUS_ONE: &str = r"
#include <metal_stdlib>
using namespace metal;
kernel void copy_plus_one(device const uint *input [[buffer(0)]],
                          device uint *output [[buffer(1)]]) {
    output[0] = input[0] + 1u;
}
";

fn error(operation: &'static str, message: impl Into<String>) -> MetalError {
    MetalError {
        operation,
        detail: message.into(),
    }
}

fn library(
    device: &ProtocolObject<dyn MTLDevice>,
    source: &str,
) -> Result<Retained<ProtocolObject<dyn MTLLibrary>>, MetalError> {
    let options = MTLCompileOptions::new();
    device
        .newLibraryWithSource_options_error(&NSString::from_str(source), Some(&options))
        .map_err(|failure| {
            error(
                "newLibraryWithSource",
                failure.localizedDescription().to_string(),
            )
        })
}

fn function(
    library: &ProtocolObject<dyn MTLLibrary>,
    name: &str,
) -> Result<Retained<ProtocolObject<dyn objc2_metal::MTLFunction>>, MetalError> {
    library
        .newFunctionWithName(&NSString::from_str(name))
        .ok_or_else(|| error("newFunctionWithName", format!("missing {name}")))
}

fn compute_pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
    source: &str,
    entry: &str,
) -> Result<Retained<ProtocolObject<dyn MTLComputePipelineState>>, MetalError> {
    let library = library(device, source)?;
    let function = function(&library, entry)?;
    device
        .newComputePipelineStateWithFunction_error(&function)
        .map_err(|failure| {
            error(
                "newComputePipelineStateWithFunction",
                failure.localizedDescription().to_string(),
            )
        })
}

fn render_pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, MetalError> {
    let library = library(device, CHAIN_RENDER)?;
    let vertex = function(&library, "chain_vertex")?;
    let fragment = function(&library, "chain_fragment")?;
    let descriptor = MTLRenderPipelineDescriptor::new();
    descriptor.setVertexFunction(Some(&vertex));
    descriptor.setFragmentFunction(Some(&fragment));
    // SAFETY: slot zero is valid for every render pipeline descriptor.
    unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }
        .setPixelFormat(MTLPixelFormat::RGBA8Unorm);
    device
        .newRenderPipelineStateWithDescriptor_error(&descriptor)
        .map_err(|failure| {
            error(
                "newRenderPipelineStateWithDescriptor",
                failure.localizedDescription().to_string(),
            )
        })
}

fn buffer_with_words(
    device: &ProtocolObject<dyn MTLDevice>,
    words: &[u32],
) -> Result<Retained<ProtocolObject<dyn objc2_metal::MTLBuffer>>, MetalError> {
    let bytes = NonNull::from(words).cast::<c_void>();
    // SAFETY: Metal copies exactly size_of_val(words) initialized bytes before
    // returning. Shared storage permits exact CPU readback after completion.
    unsafe {
        device.newBufferWithBytes_length_options(
            bytes,
            size_of_val(words),
            MTLResourceOptions::StorageModeShared,
        )
    }
    .ok_or_else(|| error("newBufferWithBytes", "shared buffer allocation failed"))
}

fn empty_buffer(
    device: &ProtocolObject<dyn MTLDevice>,
    bytes: usize,
) -> Result<Retained<ProtocolObject<dyn objc2_metal::MTLBuffer>>, MetalError> {
    device
        .newBufferWithLength_options(bytes, MTLResourceOptions::StorageModeShared)
        .ok_or_else(|| error("newBufferWithLength", "shared buffer allocation failed"))
}

fn target_texture(
    device: &ProtocolObject<dyn MTLDevice>,
) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
    // SAFETY: 4x4 RGBA8Unorm is renderable on Apple family devices.
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::RGBA8Unorm,
            4,
            4,
            false,
        )
    };
    descriptor.setStorageMode(MTLStorageMode::Shared);
    descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
    device.newTextureWithDescriptor(&descriptor).ok_or_else(|| {
        error(
            "newTextureWithDescriptor",
            "render target allocation failed",
        )
    })
}

fn read_words(buffer: &ProtocolObject<dyn objc2_metal::MTLBuffer>, words: &mut [u32]) {
    // SAFETY: tests call this only after the relevant timeline completion.
    // The buffer is shared and at least words.len() * 4 bytes.
    unsafe {
        buffer
            .contents()
            .cast::<u32>()
            .as_ptr()
            .copy_to_nonoverlapping(words.as_mut_ptr(), words.len());
    }
}

fn read_bytes(buffer: &ProtocolObject<dyn objc2_metal::MTLBuffer>, bytes: &mut [u8]) {
    // SAFETY: tests call this only after the relevant timeline completion.
    // The buffer is shared and at least bytes.len() bytes.
    unsafe {
        buffer
            .contents()
            .cast::<u8>()
            .as_ptr()
            .copy_to_nonoverlapping(bytes.as_mut_ptr(), bytes.len());
    }
}

#[test]
fn compute_render_compute_timeline_preserves_exact_data() {
    let metal = context();
    let device = metal.device();
    let timeline = native(metal.new_timeline_scheduler());
    let data = native(buffer_with_words(device, &[1, 2, 3, 4]));
    let copied = native(buffer_with_words(device, &[0, 0, 0, 0]));
    let output = native(empty_buffer(device, 64));
    let spin_output = native(buffer_with_words(device, &[0]));
    let texture = native(target_texture(device));
    let spin = native(compute_pipeline(device, SPIN, "spin"));
    let produce = native(compute_pipeline(device, CHAIN_COMPUTE, "produce"));
    let consume = native(compute_pipeline(device, CHAIN_COMPUTE, "consume"));
    let render = native(render_pipeline(device));

    let produced = native(
        timeline.submit(MetalTimelineQueue::Compute, &[], |command| {
            let encoder = command.computeCommandEncoder().ok_or_else(|| {
                error("computeCommandEncoder", "producer encoder creation failed")
            })?;
            encoder.setComputePipelineState(&spin);
            // SAFETY: the spin output is one valid shared word. This deliberately
            // delays completion so the test cannot pass merely because a short
            // producer usually wins an unordered race with the copy queue.
            unsafe {
                encoder.setBuffer_offset_atIndex(Some(&spin_output), 0, 0);
                encoder.dispatchThreads_threadsPerThreadgroup(
                    MTLSize {
                        width: 1,
                        height: 1,
                        depth: 1,
                    },
                    MTLSize {
                        width: 1,
                        height: 1,
                        depth: 1,
                    },
                );
            }
            encoder.setComputePipelineState(&produce);
            // SAFETY: the buffer is live, shared, device-owned and four words;
            // one threadgroup covers the bound in the kernel.
            unsafe {
                encoder.setBuffer_offset_atIndex(Some(&data), 0, 0);
                encoder.dispatchThreads_threadsPerThreadgroup(
                    MTLSize {
                        width: 4,
                        height: 1,
                        depth: 1,
                    },
                    MTLSize {
                        width: 4,
                        height: 1,
                        depth: 1,
                    },
                );
            }
            encoder.endEncoding();
            Ok(())
        }),
    );

    let copied_upload = native(timeline.submit(
        MetalTimelineQueue::Copy,
        &[produced.dependency()],
        |command| {
            let encoder = command
                .blitCommandEncoder()
                .ok_or_else(|| error("blitCommandEncoder", "copy encoder creation failed"))?;
            // SAFETY: both shared buffers are live device objects and the copy
            // covers exactly their four-word intersection. The encoded shared
            // event wait orders this copy after the producer compute command.
            unsafe {
                encoder.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(
                    &data, 0, &copied, 0, 16,
                );
            }
            encoder.endEncoding();
            Ok(())
        },
    ));
    drop(produced);

    let rendered = native(timeline.submit(
        MetalTimelineQueue::Render,
        &[copied_upload.dependency()],
        |command| {
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            // SAFETY: slot zero is valid for the pass descriptor.
            let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            attachment.setTexture(Some(&texture));
            attachment.setLoadAction(MTLLoadAction::Clear);
            attachment.setStoreAction(MTLStoreAction::Store);
            attachment.setClearColor(MTLClearColor {
                red: 1.0,
                green: 0.0,
                blue: 0.0,
                alpha: 1.0,
            });
            let encoder = command
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| {
                    error(
                        "renderCommandEncoderWithDescriptor",
                        "render encoder creation failed",
                    )
                })?;
            encoder.setRenderPipelineState(&render);
            encoder.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: 4.0,
                height: 4.0,
                znear: 0.0,
                zfar: 1.0,
            });
            // SAFETY: the producer output buffer is retained by the normal
            // command buffer and read only after the encoded cross-queue wait.
            unsafe {
                encoder.setVertexBuffer_offset_atIndex(Some(&copied), 0, 0);
                encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
            }
            encoder.endEncoding();
            Ok(())
        },
    ));
    drop(copied_upload);

    let readback = native(timeline.submit(
        MetalTimelineQueue::Compute,
        &[rendered.dependency()],
        |command| {
            let encoder = command.computeCommandEncoder().ok_or_else(|| {
                error("computeCommandEncoder", "consumer encoder creation failed")
            })?;
            encoder.setComputePipelineState(&consume);
            // SAFETY: the texture and output buffer are live device objects.
            // Sixteen threads cover the 4x4 image; the kernel bounds itself.
            unsafe {
                encoder.setTexture_atIndex(Some(&texture), 0);
                encoder.setBuffer_offset_atIndex(Some(&output), 0, 0);
                encoder.dispatchThreads_threadsPerThreadgroup(
                    MTLSize {
                        width: 16,
                        height: 1,
                        depth: 1,
                    },
                    MTLSize {
                        width: 16,
                        height: 1,
                        depth: 1,
                    },
                );
            }
            encoder.endEncoding();
            Ok(())
        },
    ));
    drop(rendered);

    let completion = native(timeline.wait(readback));
    assert_eq!(completion.queue, MetalTimelineQueue::Compute);
    assert!(completion.host_seconds.is_finite());
    assert!(completion.wait_seconds.is_finite());
    let mut pixels = [0u8; 64];
    read_bytes(&output, &mut pixels);
    assert!(
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == [0, 255, 0, 255]),
        "cross-queue chain produced {pixels:?}"
    );
    assert!(timeline.completed_value(MetalTimelineQueue::Compute) >= 2);
    assert!(timeline.completed_value(MetalTimelineQueue::Render) >= 1);
    assert!(timeline.completed_value(MetalTimelineQueue::Copy) >= 1);
    assert_eq!(timeline.tracked(), 0);
}

#[test]
fn dropped_source_resources_survive_until_execution() {
    let metal = context();
    let device = metal.device();
    let timeline = native(metal.new_timeline_scheduler());
    let output = native(buffer_with_words(device, &[0]));
    let pipeline = native(compute_pipeline(device, COPY_PLUS_ONE, "copy_plus_one"));
    let submission = native(
        timeline.submit(MetalTimelineQueue::Compute, &[], |command| {
            let temporary = buffer_with_words(device, &[41])?;
            let encoder = command.computeCommandEncoder().ok_or_else(|| {
                error("computeCommandEncoder", "lifetime encoder creation failed")
            })?;
            encoder.setComputePipelineState(&pipeline);
            // SAFETY: both buffers are device-owned shared allocations of one word.
            // `temporary` is deliberately dropped when this closure returns; the
            // normal retained-reference command buffer must keep it alive.
            unsafe {
                encoder.setBuffer_offset_atIndex(Some(&temporary), 0, 0);
                encoder.setBuffer_offset_atIndex(Some(&output), 0, 1);
                encoder.dispatchThreads_threadsPerThreadgroup(
                    MTLSize {
                        width: 1,
                        height: 1,
                        depth: 1,
                    },
                    MTLSize {
                        width: 1,
                        height: 1,
                        depth: 1,
                    },
                );
            }
            encoder.endEncoding();
            Ok(())
        }),
    );
    native(timeline.wait(submission));
    let mut word = [0u32];
    read_words(&output, &mut word);
    assert_eq!(word[0], 42);
    assert_eq!(timeline.tracked(), 0);
}

#[test]
fn invalid_dependencies_and_inflight_bound_are_explicit() {
    let metal = context();
    let timeline = native(metal.new_timeline_scheduler());
    let other = native(metal.new_timeline_scheduler());
    let foreign = native(other.submit(MetalTimelineQueue::Compute, &[], |_| Ok(())));
    let Err(foreign_error) =
        timeline.submit(MetalTimelineQueue::Render, &[foreign.dependency()], |_| {
            Ok(())
        })
    else {
        panic!("foreign timeline dependency was accepted");
    };
    assert_eq!(foreign_error.operation, "timeline dependencies");
    native(other.wait(foreign));

    let spin_pipeline = native(compute_pipeline(metal.device(), SPIN, "spin"));
    let spin_output = native(buffer_with_words(metal.device(), &[0]));
    let mut tokens = vec![native(timeline.submit(
        MetalTimelineQueue::Compute,
        &[],
        |command| {
            let encoder = command.computeCommandEncoder().ok_or_else(|| {
                error("computeCommandEncoder", "capacity encoder creation failed")
            })?;
            encoder.setComputePipelineState(&spin_pipeline);
            // SAFETY: one word is valid in the shared output buffer.
            unsafe {
                encoder.setBuffer_offset_atIndex(Some(&spin_output), 0, 0);
                encoder.dispatchThreads_threadsPerThreadgroup(
                    MTLSize {
                        width: 1,
                        height: 1,
                        depth: 1,
                    },
                    MTLSize {
                        width: 1,
                        height: 1,
                        depth: 1,
                    },
                );
            }
            encoder.endEncoding();
            Ok(())
        },
    ))];
    for _ in 1..MAX_TIMELINE_IN_FLIGHT {
        tokens.push(native(timeline.submit(
            MetalTimelineQueue::Compute,
            &[],
            |_| Ok(()),
        )));
    }
    let Err(capacity_error) = timeline.submit(MetalTimelineQueue::Compute, &[], |_| Ok(())) else {
        panic!("timeline accepted more than the in-flight bound");
    };
    assert_eq!(capacity_error.operation, "timeline in-flight limit");
    for token in tokens {
        native(timeline.wait(token));
    }
    assert_eq!(timeline.in_flight(), 0);
    assert_eq!(timeline.tracked(), 0);

    let timeout_token = native(
        timeline.submit(MetalTimelineQueue::Compute, &[], |command| {
            let encoder = command
                .computeCommandEncoder()
                .ok_or_else(|| error("computeCommandEncoder", "timeout encoder creation failed"))?;
            encoder.setComputePipelineState(&spin_pipeline);
            // SAFETY: one word is valid in the shared output buffer.
            unsafe {
                encoder.setBuffer_offset_atIndex(Some(&spin_output), 0, 0);
                encoder.dispatchThreads_threadsPerThreadgroup(
                    MTLSize {
                        width: 1,
                        height: 1,
                        depth: 1,
                    },
                    MTLSize {
                        width: 1,
                        height: 1,
                        depth: 1,
                    },
                );
            }
            encoder.endEncoding();
            Ok(())
        }),
    );
    let timeout_error = timeline
        .wait_timeout(&timeout_token, Duration::ZERO)
        .expect_err("a running compute command completed within a zero timeout");
    assert_eq!(timeout_error.operation, "timeline wait");
    let retried = native(timeline.wait_timeout(&timeout_token, Duration::from_millis(500)));
    assert_eq!(retried.queue, MetalTimelineQueue::Compute);
    let collected_error = timeline
        .wait_timeout(&timeout_token, Duration::from_millis(1))
        .expect_err("a collected timeline result was collected twice");
    assert_eq!(collected_error.operation, "timeline submission");

    let fresh = native(metal.new_timeline_scheduler());
    let token = native(fresh.submit(MetalTimelineQueue::Compute, &[], |_| Ok(())));
    let completion = native(fresh.wait_timeout(&token, Duration::from_millis(100)));
    assert_eq!(completion.value, 1);
}

fn footprint() -> u64 {
    unsafe extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut [u64; 32]) -> i32;
    }
    let mut info = [0u64; 32];
    assert_eq!(
        unsafe { proc_pid_rusage(std::process::id() as i32, 2, &mut info) },
        0
    );
    info[9]
}

#[test]
fn concurrent_cross_queue_stress_retires_everything_without_persistent_growth() {
    let metal = context();
    let device = metal.device();
    let timeline = native(metal.new_timeline_scheduler());
    const THREADS: usize = 4;
    const ROUNDS: usize = 12;

    // Repeat the same workload within one process to
    // separate cold driver initialization from growth.
    let workload = || {
        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    let pipeline = native(compute_pipeline(device, BUMP, "bump"));
                    let output = native(buffer_with_words(device, &[0]));
                    for _ in 0..ROUNDS {
                        let first = native(timeline.submit(
                            MetalTimelineQueue::Compute,
                            &[],
                            |command| {
                                let encoder = command.computeCommandEncoder().ok_or_else(|| {
                                    error("computeCommandEncoder", "stress producer encoder failed")
                                })?;
                                encoder.setComputePipelineState(&pipeline);
                                // SAFETY: one word is valid in this thread's shared output buffer.
                                unsafe {
                                    encoder.setBuffer_offset_atIndex(Some(&output), 0, 0);
                                    encoder.dispatchThreads_threadsPerThreadgroup(
                                        MTLSize {
                                            width: 1,
                                            height: 1,
                                            depth: 1,
                                        },
                                        MTLSize {
                                            width: 1,
                                            height: 1,
                                            depth: 1,
                                        },
                                    );
                                }
                                encoder.endEncoding();
                                Ok(())
                            },
                        ));
                        let render_marker = native(timeline.submit(
                            MetalTimelineQueue::Render,
                            &[first.dependency()],
                            |_| Ok(()),
                        ));
                        drop(first);
                        let second = native(timeline.submit(
                            MetalTimelineQueue::Compute,
                            &[render_marker.dependency()],
                            |command| {
                                let encoder = command.computeCommandEncoder().ok_or_else(|| {
                                    error("computeCommandEncoder", "stress consumer encoder failed")
                                })?;
                                encoder.setComputePipelineState(&pipeline);
                                // SAFETY: one word is valid in this thread's shared output buffer.
                                unsafe {
                                    encoder.setBuffer_offset_atIndex(Some(&output), 0, 0);
                                    encoder.dispatchThreads_threadsPerThreadgroup(
                                        MTLSize {
                                            width: 1,
                                            height: 1,
                                            depth: 1,
                                        },
                                        MTLSize {
                                            width: 1,
                                            height: 1,
                                            depth: 1,
                                        },
                                    );
                                }
                                encoder.endEncoding();
                                Ok(())
                            },
                        ));
                        drop(render_marker);
                        native(timeline.wait(second));
                    }
                    let mut word = [0u32];
                    read_words(&output, &mut word);
                    assert_eq!(word[0], (ROUNDS * 2) as u32);
                });
            }
        });
        for queue in [
            MetalTimelineQueue::Compute,
            MetalTimelineQueue::Render,
            MetalTimelineQueue::Copy,
        ] {
            assert!(timeline.completed_value(queue) > 0 || queue == MetalTimelineQueue::Copy);
        }
        assert_eq!(timeline.in_flight(), 0);
        assert_eq!(timeline.tracked(), 0);
    };

    let cold_start = footprint();

    workload();
    workload();

    let start = footprint();

    println!(
        "timeline warmup growth: {} bytes",
        start.saturating_sub(cold_start)
    );

    let mut peak = start;

    for round in 1..=8 {
        workload();

        let current = footprint();
        peak = peak.max(current);

        println!(
            "timeline round {round}: footprint={current}, growth={}",
            current.saturating_sub(start)
        );
    }

    let growth = peak.saturating_sub(start);
    println!("timeline stress footprint growth: {growth} bytes");
    assert!(
        growth < 16 * 1024 * 1024,
        "persistent footprint grew by {growth} bytes"
    );
}
