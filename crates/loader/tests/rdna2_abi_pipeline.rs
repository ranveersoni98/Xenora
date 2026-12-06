// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end native path for an authored console shader container.
//!
//! The fixture is assembled from parts this repository authored: a DXBC
//! container, a DXIL envelope whose XDAT directory holds a stored `XBCH`
//! record, and an `XR2S` payload that carries real gfx1030 instructions. The
//! XDAT, XBCH and FSSM layouts are Xenora's own definitions, not verified
//! console formats; the test proves that Xenora's ingestion and translation
//! agree with each other, not that a shipping title uses these layouts.
//!
//! The path under test is:
//!
//! ```text
//! authored container
//!   -> bounded CCI ingestion
//!   -> explicit graphics ABI derived from the pipeline stream
//!   -> RDNA2 -> verified IR -> MSL
//!   -> native Metal draw from the guest vertex buffer
//!   -> pixel readback
//! ```
//!
//! Every expected pixel is a literal. The test does not derive its expectation
//! from the renderer under test.

use std::sync::Arc;

use xenora_loader::cci::{self, ConsoleShader, ShaderStage};
use xenora_loader::graphics::{
    AbiBufferStream, AbiGeometryDraw, CommandListType, CompiledRdna2Pipeline, GraphicsContext,
    GraphicsError, ResourceDesc, ResourceDimension, ResourceStates,
};
use xenora_loader::graphics_pipeline::{InputElement, PipelineSpec};
use xenora_loader::pipeline_stream::{
    PipelineStream, PipelineStreamBuilder, SubobjectKind, blend_disabled_payload,
    input_layout_payload, rasterizer_payload, render_target_formats_payload,
    root_signature_payload, sample_desc_payload, shader_payload,
};
use xenora_metal::{
    MetalBufferStream, NativeCompute, PreparedPipelineDesc, PreparedRenderPipeline,
};
use xenora_shader::{
    Architecture, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT, compile_graphics_with_abi,
};

/// `R32G32B32A32_FLOAT`.
const R32G32B32A32_FLOAT: u32 = 2;
/// The clear colour the draw starts from.
const CLEAR: [u8; 4] = [9, 8, 7, 255];
/// The colour every vertex carries. The pixel stage interpolates it, so a
/// covered pixel is this exact value and no arithmetic is needed to predict it.
const VERTEX_COLOR: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
const EXPECTED_PIXEL: [u8; 4] = [255, 0, 0, 255];
/// The pixel shader is the repository's interpolating fixture: it exports the
/// interpolated PARAM0 to MRT0.
const VERTEX_CODE: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin");
const PIXEL_CODE: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-varying-ps.bin");

/// Build one 32-byte vertex record: a clip-space position then an RGBA colour.
fn vertex([x, y, z, w]: [f32; 4], [r, g, b, a]: [f32; 4]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (index, value) in [x, y, z, w, r, g, b, a].into_iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    out
}

/// One `D3D12_INPUT_ELEMENT_DESC` with a null semantic name.
fn input_element(format: u32, slot: u32, offset: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[12..16].copy_from_slice(&format.to_le_bytes());
    out[16..20].copy_from_slice(&slot.to_le_bytes());
    out[20..24].copy_from_slice(&offset.to_le_bytes());
    out
}

/// The pipeline stream a Slot86 caller supplies for this fixture.
///
/// Shader bytecode pointers are not resolved by this test; it extracts the
/// native code from the containers directly and only uses the stream for the
/// declared state and input layout, exactly as `PipelineSpec::derive` does.
fn pipeline_stream(layout_pointer: u64) -> Vec<u8> {
    PipelineStreamBuilder::new()
        .subobject(SubobjectKind::RootSignature, &root_signature_payload(0))
        .subobject(
            SubobjectKind::VertexShader,
            &shader_payload(0x1000, VERTEX_CODE.len() as u64),
        )
        .subobject(
            SubobjectKind::PixelShader,
            &shader_payload(0x2000, PIXEL_CODE.len() as u64),
        )
        .subobject(
            SubobjectKind::Blend,
            &blend_disabled_payload(&[0xf, 0, 0, 0, 0, 0, 0, 0]),
        )
        .subobject(SubobjectKind::SampleMask, &u32::MAX.to_le_bytes())
        .subobject(SubobjectKind::Rasterizer, &rasterizer_payload(3, 1, true))
        .subobject(SubobjectKind::SampleDesc, &sample_desc_payload(1, 0))
        .subobject(
            SubobjectKind::InputLayout,
            &input_layout_payload(layout_pointer, 2),
        )
        .subobject(SubobjectKind::PrimitiveTopology, &3u32.to_le_bytes())
        .subobject(
            SubobjectKind::RenderTargetFormats,
            &render_target_formats_payload(&[28]),
        )
        .subobject(
            SubobjectKind::DepthStencilFormat,
            &0u32.to_le_bytes(),
        )
        .build()
}

/// Ingest the authored container for one stage and return its native code.
fn native_code(stage: ShaderStage, code: &[u8]) -> Vec<u8> {
    let container = cci::build_console_shader(stage, 6, code, 0, 0);
    let shader = ConsoleShader::parse(&container, stage).expect("ingest the authored container");
    assert_eq!(shader.stage, stage);
    assert_eq!(
        shader.code(stage),
        Some(code),
        "the ingested native program must be the authored one"
    );
    shader
        .code(stage)
        .expect("a native program")
        .to_vec()
}

fn backend(
    graphics: &mut GraphicsContext,
    gpu: Arc<NativeCompute>,
) {
    let compile_gpu = Arc::clone(&gpu);
    graphics.set_rdna2_abi_pipeline_backend(
        move |vs, ps, abi| {
            let compiled = compile_graphics_with_abi(Architecture::Gfx1030, vs, ps, abi)
                .map_err(|error| GraphicsError::BackendError(error.to_string()))?;
            let prepared = compile_gpu
                .prepare_render_pipeline(&PreparedPipelineDesc::single_rgba8(
                    compiled.msl.clone(),
                    VERTEX_ENTRY_POINT,
                    PIXEL_ENTRY_POINT,
                ))
                .map_err(|error| GraphicsError::BackendError(error.to_string()))?;
            Ok(CompiledRdna2Pipeline {
                uses_textures: false,
                msl: compiled.msl,
                prepared: Some(Arc::clone(&prepared) as Arc<dyn std::any::Any + Send + Sync>),
            })
        },
        move |draw: &AbiGeometryDraw<'_>| {
            let vertex: Vec<MetalBufferStream<'_>> = draw
                .vertex_buffers
                .iter()
                .map(|stream| MetalBufferStream {
                    slot: stream.slot,
                    bytes: &stream.bytes,
                })
                .collect();
            let constants: Vec<MetalBufferStream<'_>> = draw
                .constant_buffers
                .iter()
                .map(|stream| MetalBufferStream {
                    slot: stream.slot,
                    bytes: &stream.bytes,
                })
                .collect();
            let prepared = draw
                .prepared
                .and_then(|any| any.downcast_ref::<PreparedRenderPipeline>())
                .expect("Slot86/native pipeline must carry a prepared Metal PSO");
            gpu.render_with_prepared_pipeline(
                prepared,
                &vertex,
                &constants,
                None,
                draw.vertex_count,
                draw.instance_count,
                [draw.viewport.0, draw.viewport.1],
                draw.clear_color,
                draw.initial_pixels,
                None,
            )
            .map_err(|error| GraphicsError::BackendError(error.to_string()))
        },
    );
}

#[test]
fn authored_container_reaches_a_native_metal_frame() {
    let Ok(gpu) = NativeCompute::new() else {
        eprintln!("skipping native Metal end-to-end test: no Metal device");
        return;
    };
    let gpu = Arc::new(gpu);

    // 1. Ingest the authored containers and keep only the native programs.
    let vertex_code = native_code(ShaderStage::Vertex, VERTEX_CODE);
    let pixel_code = native_code(ShaderStage::Pixel, PIXEL_CODE);

    // 2. Derive the explicit ABI from the declared input layout.
    let raw_elements = [
        input_element(R32G32B32A32_FLOAT, 0, 0),
        input_element(R32G32B32A32_FLOAT, 0, 16),
    ];
    let elements: Vec<InputElement> = raw_elements
        .iter()
        .map(|raw| InputElement::parse(raw).expect("the declared input element"))
        .collect();
    let stream = pipeline_stream(0);
    let parsed = PipelineStream::parse(&stream).expect("parse the authored pipeline stream");
    let spec = PipelineSpec::derive(&parsed, ShaderStage::Vertex, 0, &elements)
        .expect("derive the pipeline ABI");
    assert_eq!(spec.abi.vertex_buffers.len(), 1);
    assert_eq!(spec.abi.vertex_buffers[0].stride, 32);
    assert_eq!(spec.abi.vertex_attributes.len(), 2);

    // 3. Create the executable pipeline and the target.
    let mut graphics = GraphicsContext::new();
    backend(&mut graphics, Arc::clone(&gpu));
    let device = graphics.create_device().expect("create a device");
    let queue = graphics
        .create_command_queue(device, CommandListType::Direct)
        .expect("create a queue");
    let allocator = graphics
        .create_command_allocator(device, CommandListType::Direct)
        .expect("create an allocator");
    let list = graphics
        .create_command_list(device, allocator, CommandListType::Direct)
        .expect("create a command list");
    let pipeline = graphics
        .create_rdna2_pipeline_from_native(device, &vertex_code, &pixel_code, &spec.abi)
        .expect("create an executable pipeline");
    let target = graphics
        .create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Texture2D,
                width: 4,
                height: 4,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: true,
            },
            ResourceStates::RENDER_TARGET,
            None,
        )
        .expect("create the render target");

    // 4. Record and execute a draw whose vertex buffer is the stream the ABI
    //    declares. The small triangle leaves the top-left pixel uncovered.
    let vertices: Vec<u8> = [
        vertex([-0.5, -0.5, 0.0, 1.0], VERTEX_COLOR),
        vertex([0.5, -0.5, 0.0, 1.0], VERTEX_COLOR),
        vertex([0.0, 0.5, 0.0, 1.0], VERTEX_COLOR),
    ]
    .into_iter()
    .flatten()
    .collect();
    graphics
        .cmd_set_viewport(list, 4, 4)
        .expect("record the viewport");
    graphics
        .cmd_set_render_targets(list, Some(target), CLEAR)
        .expect("record the render target");
    graphics
        .record_abi_geometry(
            list,
            pipeline,
            vec![AbiBufferStream {
                slot: 0,
                bytes: vertices,
            }],
            Vec::new(),
            3,
        )
        .expect("record the explicit-ABI draw");
    graphics
        .close_command_list(list)
        .expect("close the list");
    let memory = xenora_loader::memory::GuestMemory::new();
    graphics
        .execute_command_list(queue, list, &memory)
        .expect("execute the draw on native Metal");

    // 5. Read the target back. Pixel (0, 0) is outside the triangle, and the
    //    centre is covered by it.
    let pixels = graphics.resource_bytes(target).expect("read the target");
    assert_eq!(pixels.len(), 4 * 4 * 4);
    let pixel = |x: usize, y: usize| -> [u8; 4] {
        let at = (y * 4 + x) * 4;
        pixels[at..at + 4].try_into().unwrap()
    };
    assert_eq!(pixel(0, 0), CLEAR, "an uncovered pixel keeps the clear colour");
    assert_eq!(
        pixel(2, 2),
        EXPECTED_PIXEL,
        "a covered pixel is the interpolated vertex colour"
    );
    // The three other corners are outside the small triangle as well.
    assert_eq!(pixel(3, 0), CLEAR);
    assert_eq!(pixel(0, 3), CLEAR);
    assert_eq!(pixel(3, 3), CLEAR);
}
