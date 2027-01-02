//! Bounded execution of trusted Metal compute kernels and render stages.

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
compile_error!("Xenora's Metal backend requires ARM64 macOS");

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
mod compute;

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub mod presentation;

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub mod temporal;

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub mod sampler;

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub mod frame;

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub mod metalfx;

pub mod encoder_status;

pub mod log_state;

pub mod counter_sampling;

pub mod capture;

pub mod texture_detile;

pub mod texture_pipeline;

pub mod resource_state_encoder;

pub mod texture_compression;

pub mod mps_bench;

pub mod rasterization_rate;

pub mod raytracing;

pub mod alias_before;

pub mod heap_prune;

pub mod ranges;

pub mod lazy_residency;

pub use compute::{
    BlendDraw, BlendFactor, BlendOperation, BlendPass, BlendState, ColorWriteMask,
    ConstantBufferBinding, DepthCompare, DepthDraw, DepthFill, DepthOutput, DepthPass, DepthState,
    GraphicsColorFormat, GraphicsColorTarget, GraphicsPass, GraphicsPassDraw, GraphicsPassOutput,
    GuestBuffer, GuestBufferView, IndexBuffer, IndexedDraw, IndexedPass, MetalBufferStream,
    MetalComputeBufferLayout, MetalError, MetalRenderFence, MetalResourceStage,
    MetalSamplerBinding, MetalTextureBinding, NativeCompute, PhoenixV366DepthDraw,
    PreparedBatchDraw, PreparedBlendAttachment, PreparedColorAttachment, PreparedComputeBindings,
    PreparedDepthFormat, PreparedPipelineDesc, PreparedRenderPipeline, PreparedRenderTargetFormat,
    RetainedDrawQueue, RunProfile, Submission, SubmissionGate, wait_and_check_command,
};

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub use presentation::{
    DEFAULT_PRESENT_HEIGHT, DEFAULT_PRESENT_WIDTH, HIGH_QUALITY_PRESENT_HEIGHT,
    HIGH_QUALITY_PRESENT_WIDTH, MAX_PRESENT_DIMENSION, MAX_PRESENT_FRAMES_IN_FLIGHT,
    MetalPresenter, PresentFrame, PresentationPostProcessor, PresentationPreset,
    PresentationResolution, PresentationStageDesc, PresentationStats, PresentedFrame,
    UpscaleFilter, fit_aspect_rect, is_16_by_9, retina_drawable_extent,
};

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub use sampler::MetalSampler;

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
mod device_memory;
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub use device_memory::{AllocatedReading, MetalDeviceMemory, ResidencyAdvice, ResidencyPressure};

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub use frame::MetalFrameBackend;

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub use metalfx::{MetalFxMode, macos_version};

pub use texture_detile::{
    MAX_DETILE_BLOCKS, MAX_DETILE_BYTES, MAX_DETILE_DIMENSION, MAX_DETILE_SUBRESOURCES,
    MetalBcDetileReport, MetalBcTexture,
};

pub use texture_pipeline::{
    BindingSlot, BoundSampledTexture, MetalRgba8Texture, Rgba8MipLevel, Rgba8Region,
    Rgba8TextureDesc as MetalRgba8TextureDesc,
};

pub mod indirect_commands;

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub mod parallel_encode;

pub use parallel_encode::{
    DrawKindSnapshot, DrawSnapshot, EncodePlan, ParallelEncodeConfig, Segment, SerialReason,
    encode_parallel_segments, plan_parallel_encode,
};

pub mod timeline;

pub use timeline::{
    MAX_TIMELINE_DEPENDENCIES, MAX_TIMELINE_IN_FLIGHT, MetalTimeline, MetalTimelineCompletion,
    MetalTimelineDependency, MetalTimelineQueue, MetalTimelineSubmission, MetalTimelineTicket,
};

pub mod uma;

pub use uma::{APPLE_VM_PAGE_SIZE, MAX_UMA_BUFFER_BYTES, UmaRunTiming, UmaSharedBuffer};

pub mod argument_table;

pub mod archive;

pub mod dynamic_library;

pub mod function_constants;

pub mod pipeline_data_set;

pub mod resources;

pub use archive::{
    BinaryArchiveStats, MAX_ARCHIVE_BYTES, PipelineBinaryArchive, binary_archive_identity_dir,
    sanitize_device_slug, shard_file_names,
};

pub use resources::{
    GuestGpuAddress, HeapAllocationKind, HeapArena, HeapArenaStats, HeapBuffer, HeapConfig,
    HeapKind, HeapResourceId, HeapStorageKind, HeapTexture, MAX_HEAP_ALLOCATIONS, MAX_HEAP_BYTES,
    MemoryContract,
};
