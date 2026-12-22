// SPDX-License-Identifier: GPL-3.0-or-later

//! Metal Performance Shaders (MPS) benchmark scaffold.
//!
//! MPS is Apple's library of GPU kernels tuned per GPU family for common
//! image-processing and linear-algebra work. This module names the kernels
//! Xenora could replace or compare against, describes each kernel's inputs
//! and outputs, validates benchmark parameters, and provides a repeatable
//! timing loop. Only the pure parts run in the test suite: kernel selection,
//! parameter validation, unsupported-kernel rejection and result formatting.
//! The GPU entry point ([`benchmark_on_gpu`]) needs a Metal device and is
//! exercised only by an `#[ignore]`d GPU test, never by the pure suite.
//!
//! Apple documentation:
//! - <https://developer.apple.com/documentation/metalperformanceshaders>
//! - <https://developer.apple.com/documentation/metalperformanceshaders/mpsimagegaussianblur>
//! - <https://developer.apple.com/documentation/metalperformanceshaders/mpsimagescale>
//! - <https://developer.apple.com/documentation/metalperformanceshaders/mpsmatrixmultiplication>
//!
//! The scale operations have their MPS headers enabled in this crate's
//! dependency features and are encoded for real. The other kernel classes
//! are named as strings but cannot be constructed here; they return an
//! explicit [`MpsBenchError::UnsupportedKernel`] rather than timing a
//! submission that does no MPS work.

use std::fmt;
use std::time::{Duration, Instant};

/// Upper bound on benchmark iterations, mirroring the crate's bounded-work
/// style: a benchmark request is data, and unbounded data is rejected.
pub const MAX_BENCH_ITERATIONS: u32 = 1_000_000;

/// Upper bound on untimed warmup submissions.
pub const MAX_BENCH_WARMUP: u32 = 1_000_000;

/// Upper bound on a benchmarked image dimension.
pub const MAX_BENCH_DIMENSION: u32 = 16384;

/// One MPS operation Xenora could replace or compare against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MpsOperation {
    /// Gaussian blur of an image (`MPSImageGaussianBlur`).
    GaussianBlur,
    /// Lanczos resampling (`MPSImageLanczosScale`).
    LanczosScale,
    /// Bilinear resampling (`MPSImageBilinearScale`).
    BilinearScale,
    /// Pixel-format / color-space conversion (`MPSImageConversion`).
    ColorConversion,
    /// Dense matrix multiplication (`MPSMatrixMultiplication`).
    MatrixMultiplication,
}

impl MpsOperation {
    /// Short human-readable name, used in formatted results.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::GaussianBlur => "Gaussian blur",
            Self::LanczosScale => "Lanczos scale",
            Self::BilinearScale => "bilinear scale",
            Self::ColorConversion => "color conversion",
            Self::MatrixMultiplication => "matrix multiplication",
        }
    }

    /// Whether this crate's enabled Metal Performance Shaders dependency
    /// features can construct the kernel for this operation.
    ///
    /// The scale operations are available. The others need the
    /// `MPSImageConvolution`, `MPSImageConversion` or `MPSMatrix` features
    /// respectively, which are not enabled in `crates/metal/Cargo.toml`;
    /// [`check_supported`] turns that into an explicit error instead of a
    /// silent no-op.
    #[must_use]
    pub fn is_supported(self) -> bool {
        matches!(self, Self::LanczosScale | Self::BilinearScale)
    }

    /// The MPS kernel descriptor for this operation.
    #[must_use]
    pub fn kernel(self) -> MpsKernel {
        match self {
            Self::GaussianBlur => MpsKernel {
                operation: self,
                class: "MPSImageGaussianBlur",
                required_feature: Some("MPSImageConvolution"),
                inputs: &["source texture (RGBA8Unorm)"],
                outputs: &["destination texture (RGBA8Unorm)"],
                xenora_counterpart: "presentation post-processing; no blur kernel exists yet",
            },
            Self::LanczosScale => MpsKernel {
                operation: self,
                class: "MPSImageLanczosScale",
                required_feature: None,
                inputs: &["source texture"],
                outputs: &["destination texture (resampled)"],
                xenora_counterpart: "crate::metalfx Lanczos stage already encodes it",
            },
            Self::BilinearScale => MpsKernel {
                operation: self,
                class: "MPSImageBilinearScale",
                required_feature: None,
                inputs: &["source texture"],
                outputs: &["destination texture (resampled)"],
                xenora_counterpart: "crate::sampler linear filtering (quality comparison)",
            },
            Self::ColorConversion => MpsKernel {
                operation: self,
                class: "MPSImageConversion",
                required_feature: Some("MPSImageConversion"),
                inputs: &[
                    "source texture",
                    "source color space",
                    "destination color space",
                ],
                outputs: &["destination texture"],
                xenora_counterpart: "crate::texture_pipeline upload / format paths",
            },
            Self::MatrixMultiplication => MpsKernel {
                operation: self,
                class: "MPSMatrixMultiplication",
                required_feature: Some("MPSMatrix"),
                inputs: &["matrix A", "matrix B"],
                outputs: &["matrix C = alpha * A * B + beta * C"],
                xenora_counterpart: "crate::compute dispatch; no matrix kernel exists yet",
            },
        }
    }
}

/// Descriptor of an MPS kernel: what it computes and which resources flow
/// through it. Static metadata, safe to build without a GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MpsKernel {
    pub operation: MpsOperation,
    /// Objective-C class name of the MPS kernel.
    pub class: &'static str,
    /// Cargo feature of `objc2-metal-performance-shaders` needed to
    /// construct this kernel (`None` when already enabled).
    pub required_feature: Option<&'static str>,
    /// Input resources, in encode order.
    pub inputs: &'static [&'static str],
    /// Output resources.
    pub outputs: &'static [&'static str],
    /// Where Xenora already does equivalent or comparable work.
    pub xenora_counterpart: &'static str,
}

impl MpsKernel {
    /// Select the kernel for an operation (same as [`MpsOperation::kernel`]).
    #[must_use]
    pub fn select(operation: MpsOperation) -> Self {
        operation.kernel()
    }
}

/// A 2D image extent in texels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageExtent {
    pub width: u32,
    pub height: u32,
}

impl ImageExtent {
    /// Validate a non-zero extent within [`MAX_BENCH_DIMENSION`].
    pub fn new(width: u32, height: u32) -> Result<Self, MpsBenchError> {
        if width == 0 || height == 0 {
            return Err(MpsBenchError::InvalidParameter(
                "image extent must be non-zero".to_string(),
            ));
        }
        if width > MAX_BENCH_DIMENSION || height > MAX_BENCH_DIMENSION {
            return Err(MpsBenchError::InvalidParameter(format!(
                "image extent {width}x{height} exceeds the {MAX_BENCH_DIMENSION} texel limit"
            )));
        }
        Ok(Self { width, height })
    }

    /// Texel count, exact in `u64`.
    #[must_use]
    pub fn pixels(self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

impl fmt::Display for ImageExtent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

/// Parameters of one benchmarked operation. Each variant belongs to exactly
/// one [`MpsOperation`]; [`validate_request`] enforces the pairing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MpsParams {
    GaussianBlur {
        sigma: f32,
        extent: ImageExtent,
    },
    Scale {
        source: ImageExtent,
        destination: ImageExtent,
    },
    ColorConversion {
        extent: ImageExtent,
        source_channels: u8,
        destination_channels: u8,
    },
    MatrixMultiply {
        rows: u32,
        columns: u32,
        interior: u32,
    },
}

impl MpsParams {
    /// The operation this parameter set describes.
    #[must_use]
    pub fn operation(self) -> MpsOperation {
        match self {
            Self::GaussianBlur { .. } => MpsOperation::GaussianBlur,
            Self::Scale { .. } => MpsOperation::LanczosScale,
            Self::ColorConversion { .. } => MpsOperation::ColorConversion,
            Self::MatrixMultiply { .. } => MpsOperation::MatrixMultiplication,
        }
    }

    /// Short parameter-kind name for error messages.
    #[must_use]
    pub fn kind(self) -> &'static str {
        match self {
            Self::GaussianBlur { .. } => "gaussian-blur",
            Self::Scale { .. } => "scale",
            Self::ColorConversion { .. } => "color-conversion",
            Self::MatrixMultiply { .. } => "matrix-multiply",
        }
    }

    /// Elements processed by one encode, for throughput formatting.
    #[must_use]
    pub fn work_items(self) -> u64 {
        match self {
            Self::GaussianBlur { extent, .. } | Self::ColorConversion { extent, .. } => {
                extent.pixels()
            }
            Self::Scale { source, .. } => source.pixels(),
            Self::MatrixMultiply { rows, columns, .. } => u64::from(rows) * u64::from(columns),
        }
    }

    /// Validate every parameter of this set.
    pub fn validate(self) -> Result<(), MpsBenchError> {
        match self {
            Self::GaussianBlur { sigma, extent } => {
                ImageExtent::new(extent.width, extent.height)?;
                if !sigma.is_finite() || sigma <= 0.0 {
                    return Err(MpsBenchError::InvalidParameter(format!(
                        "Gaussian sigma must be finite and positive, got {sigma}"
                    )));
                }
            }
            Self::Scale {
                source,
                destination,
            } => {
                ImageExtent::new(source.width, source.height)?;
                ImageExtent::new(destination.width, destination.height)?;
            }
            Self::ColorConversion {
                extent,
                source_channels,
                destination_channels,
            } => {
                ImageExtent::new(extent.width, extent.height)?;
                for channels in [source_channels, destination_channels] {
                    if !(1..=4).contains(&channels) {
                        return Err(MpsBenchError::InvalidParameter(format!(
                            "channel count must be 1..=4, got {channels}"
                        )));
                    }
                }
            }
            Self::MatrixMultiply {
                rows,
                columns,
                interior,
            } => {
                for (name, value) in [("rows", rows), ("columns", columns), ("interior", interior)]
                {
                    if value == 0 {
                        return Err(MpsBenchError::InvalidParameter(format!(
                            "matrix {name} must be non-zero"
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

impl fmt::Display for MpsParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GaussianBlur { sigma, extent } => {
                write!(f, "sigma={sigma:.2} extent={extent}")
            }
            Self::Scale {
                source,
                destination,
            } => write!(f, "scale {source} -> {destination}"),
            Self::ColorConversion {
                extent,
                source_channels,
                destination_channels,
            } => write!(
                f,
                "convert {source_channels}ch->{destination_channels}ch extent={extent}"
            ),
            Self::MatrixMultiply {
                rows,
                columns,
                interior,
            } => write!(f, "matmul {rows}x{columns}x{interior}"),
        }
    }
}

/// Repetition counts for a benchmark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BenchmarkConfig {
    /// Timed submissions.
    pub iterations: u32,
    /// Untimed submissions before timing starts.
    pub warmup: u32,
}

impl BenchmarkConfig {
    /// A configuration of `iterations` timed runs after `warmup` untimed ones.
    #[must_use]
    pub const fn new(iterations: u32, warmup: u32) -> Self {
        Self { iterations, warmup }
    }

    /// Validate the repetition counts against the module bounds.
    pub fn validate(self) -> Result<(), MpsBenchError> {
        if self.iterations == 0 {
            return Err(MpsBenchError::InvalidConfiguration(
                "iterations must be at least 1".to_string(),
            ));
        }
        if self.iterations > MAX_BENCH_ITERATIONS {
            return Err(MpsBenchError::InvalidConfiguration(format!(
                "iterations {} exceeds {MAX_BENCH_ITERATIONS}",
                self.iterations
            )));
        }
        if self.warmup > MAX_BENCH_WARMUP {
            return Err(MpsBenchError::InvalidConfiguration(format!(
                "warmup {} exceeds {MAX_BENCH_WARMUP}",
                self.warmup
            )));
        }
        Ok(())
    }
}

/// Validate that the operation, parameters and repetition counts belong
/// together before any Metal object is created.
pub fn validate_request(
    operation: MpsOperation,
    params: MpsParams,
    config: BenchmarkConfig,
) -> Result<MpsKernel, MpsBenchError> {
    let kernel = operation.kernel();
    let params_operation = params.operation();
    let matched = match operation {
        MpsOperation::LanczosScale | MpsOperation::BilinearScale => {
            params_operation == MpsOperation::LanczosScale
        }
        other => params_operation == other,
    };
    if !matched {
        return Err(MpsBenchError::ParameterMismatch {
            operation,
            params: params.kind(),
        });
    }
    params.validate()?;
    config.validate()?;
    Ok(kernel)
}

/// Reject an operation whose MPS kernel class is not available with the
/// dependency features enabled in this crate.
///
/// This is checked separately from [`validate_request`]: the request can be
/// well-formed even when the kernel cannot be constructed here.
pub fn check_supported(operation: MpsOperation) -> Result<(), MpsBenchError> {
    if operation.is_supported() {
        Ok(())
    } else {
        Err(MpsBenchError::UnsupportedKernel {
            class: operation.kernel().class,
        })
    }
}

/// One timed submission, called `config.warmup + config.iterations` times.
///
/// The clock wraps only the timed calls, so warmup cost never enters the
/// samples. An error from `run_once` aborts the loop and discards the
/// partial samples: a failed submission is not a measurement.
pub fn timed_loop<F>(
    config: BenchmarkConfig,
    mut run_once: F,
) -> Result<Vec<Duration>, MpsBenchError>
where
    F: FnMut() -> Result<(), MpsBenchError>,
{
    config.validate()?;
    for _ in 0..config.warmup {
        run_once()?;
    }
    let mut samples = Vec::with_capacity(config.iterations as usize);
    for _ in 0..config.iterations {
        let start = Instant::now();
        run_once()?;
        samples.push(start.elapsed());
    }
    Ok(samples)
}

/// Summary statistics of a completed benchmark, with the descriptor and
/// parameters it was run with.
#[derive(Debug, Clone, PartialEq)]
pub struct BenchmarkReport {
    pub kernel: MpsKernel,
    pub params: MpsParams,
    pub config: BenchmarkConfig,
    pub min: Duration,
    pub max: Duration,
    pub mean: Duration,
    pub median: Duration,
}

impl BenchmarkReport {
    /// Summarize `samples`. The samples must be non-empty; they are not
    /// required to be sorted (the median sorts a copy).
    pub fn from_samples(
        kernel: MpsKernel,
        params: MpsParams,
        config: BenchmarkConfig,
        samples: &[Duration],
    ) -> Result<Self, MpsBenchError> {
        if samples.is_empty() {
            return Err(MpsBenchError::NoSamples);
        }
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let min = sorted[0];
        let max = sorted[sorted.len() - 1];
        let mean =
            samples.iter().sum::<Duration>() / u32::try_from(samples.len()).unwrap_or(u32::MAX);
        let median = if sorted.len().is_multiple_of(2) {
            let mid = sorted.len() / 2;
            (sorted[mid - 1] + sorted[mid]) / 2
        } else {
            sorted[sorted.len() / 2]
        };
        Ok(Self {
            kernel,
            params,
            config,
            min,
            max,
            mean,
            median,
        })
    }

    /// Throughput in megapixels (or megamatmul output elements) per second,
    /// or `None` when the mean is zero.
    #[must_use]
    pub fn throughput_mega_per_second(&self) -> Option<f64> {
        let seconds = self.mean.as_secs_f64();
        if seconds == 0.0 {
            return None;
        }
        Some(self.params.work_items() as f64 / seconds / 1e6)
    }

    /// Stable multi-line rendering used by benchmarks and tests.
    #[must_use]
    pub fn format(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "MPS benchmark: {} ({})\n",
            self.kernel.class,
            self.kernel.operation.label()
        ));
        out.push_str(&format!("params: {}\n", self.params));
        out.push_str(&format!(
            "iterations: {} warmup: {}\n",
            self.config.iterations, self.config.warmup
        ));
        out.push_str(&format!(
            "mean {:.3} ms  min {:.3} ms  max {:.3} ms  median {:.3} ms\n",
            self.mean.as_secs_f64() * 1e3,
            self.min.as_secs_f64() * 1e3,
            self.max.as_secs_f64() * 1e3,
            self.median.as_secs_f64() * 1e3,
        ));
        if let Some(throughput) = self.throughput_mega_per_second() {
            out.push_str(&format!("throughput: {throughput:.1} Mpix/s\n"));
        }
        out
    }
}

/// Errors from benchmark parameter validation or GPU execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MpsBenchError {
    /// The parameter set does not belong to the requested operation.
    ParameterMismatch {
        operation: MpsOperation,
        params: &'static str,
    },
    /// A parameter value is invalid.
    InvalidParameter(String),
    /// The repetition counts are invalid.
    InvalidConfiguration(String),
    /// A report was requested from an empty sample set.
    NoSamples,
    /// The MPS kernel class is unavailable with the enabled dependency features.
    UnsupportedKernel { class: &'static str },
    /// A Metal resource could not be created.
    MetalResource(String),
    /// The GPU entry point was called without a Metal device.
    NoGpuDevice,
    /// The device refused to create a command queue.
    CommandQueueUnavailable,
    /// The queue refused to create a command buffer.
    CommandBufferUnavailable,
    /// A submitted command buffer did not complete.
    CommandFailed(String),
}

impl fmt::Display for MpsBenchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ParameterMismatch { operation, params } => write!(
                f,
                "{params} parameters do not belong to the {} operation",
                operation.label()
            ),
            Self::InvalidParameter(message) => write!(f, "invalid parameter: {message}"),
            Self::InvalidConfiguration(message) => {
                write!(f, "invalid benchmark configuration: {message}")
            }
            Self::NoSamples => f.write_str("cannot summarize an empty sample set"),
            Self::UnsupportedKernel { class } => write!(
                f,
                "{class} is not available with the enabled Metal Performance Shaders features"
            ),
            Self::MetalResource(message) => write!(f, "Metal resource creation failed: {message}"),
            Self::NoGpuDevice => f.write_str("this benchmark requires a Metal device"),
            Self::CommandQueueUnavailable => f.write_str("Metal command queue unavailable"),
            Self::CommandBufferUnavailable => f.write_str("Metal command buffer unavailable"),
            Self::CommandFailed(message) => write!(f, "Metal command failed: {message}"),
        }
    }
}

impl std::error::Error for MpsBenchError {}

// ---------------------------------------------------------------------------
// GPU execution. Requires a Metal device; the real encode runs only in the
// `#[ignore]`d GPU test, never in the pure test suite.
// ---------------------------------------------------------------------------

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use objc2::AnyThread;
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use objc2::rc::{Retained, autoreleasepool};
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use objc2_metal::{MTLCommandBuffer, MTLCommandQueue, MTLDevice, MTLTexture};
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use objc2_metal_performance_shaders::{
    MPSImageBilinearScale, MPSImageEdgeMode, MPSImageLanczosScale,
};

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use crate::texture_pipeline::{MetalRgba8Texture, Rgba8TextureDesc};

/// The concrete MPS scale kernel for one operation.
///
/// Only the scale kernels can be constructed with this crate's enabled
/// `objc2-metal-performance-shaders` features.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
enum ScaleKernel {
    Lanczos(Retained<MPSImageLanczosScale>),
    Bilinear(Retained<MPSImageBilinearScale>),
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
impl ScaleKernel {
    /// Create and configure the kernel for `operation` on `device`.
    fn new(
        device: &objc2::runtime::ProtocolObject<dyn MTLDevice>,
        operation: MpsOperation,
    ) -> Result<Self, MpsBenchError> {
        let kernel = match operation {
            MpsOperation::LanczosScale => {
                // SAFETY: `device` is a live Metal device and the kernel
                // retains what it needs from it.
                let kernel = unsafe {
                    MPSImageLanczosScale::initWithDevice(MPSImageLanczosScale::alloc(), device)
                };
                // Clamp at the image border: zero padding mixes transparent
                // black into opaque edge texels while scaling.
                // SAFETY: the kernel is new and not yet shared or encoded.
                unsafe { kernel.setEdgeMode(MPSImageEdgeMode::Clamp) };
                Self::Lanczos(kernel)
            }
            MpsOperation::BilinearScale => {
                // SAFETY: as above.
                let kernel = unsafe {
                    MPSImageBilinearScale::initWithDevice(MPSImageBilinearScale::alloc(), device)
                };
                // SAFETY: as above.
                unsafe { kernel.setEdgeMode(MPSImageEdgeMode::Clamp) };
                Self::Bilinear(kernel)
            }
            other => {
                return Err(MpsBenchError::UnsupportedKernel {
                    class: other.kernel().class,
                });
            }
        };
        Ok(kernel)
    }

    /// Encode one scale pass into `command`.
    fn encode(
        &self,
        command: &objc2::runtime::ProtocolObject<dyn MTLCommandBuffer>,
        source: &objc2::runtime::ProtocolObject<dyn MTLTexture>,
        destination: &objc2::runtime::ProtocolObject<dyn MTLTexture>,
    ) {
        // SAFETY: both textures are live, belong to the kernel's device and
        // stay alive while the command buffer runs; the caller waits for
        // completion before releasing them. No encoder is open on
        // `command`, which MPS requires.
        unsafe {
            match self {
                Self::Lanczos(kernel) => kernel
                    .encodeToCommandBuffer_sourceTexture_destinationTexture(
                        command,
                        source,
                        destination,
                    ),
                Self::Bilinear(kernel) => kernel
                    .encodeToCommandBuffer_sourceTexture_destinationTexture(
                        command,
                        source,
                        destination,
                    ),
            }
        }
    }
}

/// Run one benchmark on the GPU. **Requires a Metal device.**
///
/// With no device this returns [`MpsBenchError::NoGpuDevice`] without
/// touching Metal. With a device it validates the request, then for the
/// scale operations ([`MpsOperation::LanczosScale`],
/// [`MpsOperation::BilinearScale`]) it creates the MPS kernel, allocates
/// source and destination RGBA8 textures, encodes one scale pass per
/// submission and waits for completion, returning real per-submission
/// timings. Operations whose MPS class is unavailable with the enabled
/// dependency features return [`MpsBenchError::UnsupportedKernel`] instead
/// of measuring an empty submission.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub fn benchmark_on_gpu(
    device: Option<&objc2::runtime::ProtocolObject<dyn objc2_metal::MTLDevice>>,
    operation: MpsOperation,
    params: MpsParams,
    config: BenchmarkConfig,
) -> Result<BenchmarkReport, MpsBenchError> {
    let device = device.ok_or(MpsBenchError::NoGpuDevice)?;
    let kernel_desc = validate_request(operation, params, config)?;
    check_supported(operation)?;
    let queue = device
        .newCommandQueue()
        .ok_or(MpsBenchError::CommandQueueUnavailable)?;
    let MpsParams::Scale {
        source,
        destination,
    } = params
    else {
        return Err(MpsBenchError::ParameterMismatch {
            operation,
            params: params.kind(),
        });
    };
    let kernel = ScaleKernel::new(device, operation)?;
    let texture_desc = |extent: ImageExtent| {
        Rgba8TextureDesc::new(extent.width as usize, extent.height as usize, 1)
            .map_err(|err| MpsBenchError::MetalResource(err.to_string()))
    };
    let source_texture = MetalRgba8Texture::allocate(device, texture_desc(source)?)
        .map_err(|err| MpsBenchError::MetalResource(err.to_string()))?;
    let destination_texture = MetalRgba8Texture::allocate(device, texture_desc(destination)?)
        .map_err(|err| MpsBenchError::MetalResource(err.to_string()))?;

    let samples = timed_loop(config, || {
        autoreleasepool(|_| {
            let command = queue
                .commandBuffer()
                .ok_or(MpsBenchError::CommandBufferUnavailable)?;
            kernel.encode(&command, source_texture.raw(), destination_texture.raw());
            command.commit();
            command.waitUntilCompleted();
            crate::wait_and_check_command(&command)
                .map_err(|err| MpsBenchError::CommandFailed(err.to_string()))
        })
    })?;
    BenchmarkReport::from_samples(kernel_desc, params, config, &samples)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extent(width: u32, height: u32) -> ImageExtent {
        ImageExtent::new(width, height).expect("valid extent")
    }

    #[test]
    fn every_operation_selects_its_own_kernel() {
        for operation in [
            MpsOperation::GaussianBlur,
            MpsOperation::LanczosScale,
            MpsOperation::BilinearScale,
            MpsOperation::ColorConversion,
            MpsOperation::MatrixMultiplication,
        ] {
            let kernel = MpsKernel::select(operation);
            assert_eq!(kernel.operation, operation);
            assert!(!kernel.class.is_empty());
            assert!(!kernel.inputs.is_empty());
            assert!(!kernel.outputs.is_empty());
        }
    }

    #[test]
    fn scale_operations_share_one_parameter_set() {
        let params = MpsParams::Scale {
            source: extent(640, 480),
            destination: extent(1280, 960),
        };
        assert!(
            validate_request(
                MpsOperation::LanczosScale,
                params,
                BenchmarkConfig::new(4, 1)
            )
            .is_ok()
        );
        assert!(
            validate_request(
                MpsOperation::BilinearScale,
                params,
                BenchmarkConfig::new(4, 1)
            )
            .is_ok()
        );
        assert_eq!(
            validate_request(
                MpsOperation::GaussianBlur,
                params,
                BenchmarkConfig::new(4, 1)
            ),
            Err(MpsBenchError::ParameterMismatch {
                operation: MpsOperation::GaussianBlur,
                params: "scale",
            })
        );
    }

    #[test]
    fn invalid_parameters_are_rejected() {
        assert!(matches!(
            MpsParams::GaussianBlur {
                sigma: 0.0,
                extent: extent(64, 64)
            }
            .validate(),
            Err(MpsBenchError::InvalidParameter(_))
        ));
        assert!(matches!(
            MpsParams::GaussianBlur {
                sigma: f32::NAN,
                extent: extent(64, 64)
            }
            .validate(),
            Err(MpsBenchError::InvalidParameter(_))
        ));
        assert!(matches!(
            MpsParams::ColorConversion {
                extent: extent(64, 64),
                source_channels: 0,
                destination_channels: 4
            }
            .validate(),
            Err(MpsBenchError::InvalidParameter(_))
        ));
        assert!(matches!(
            MpsParams::MatrixMultiply {
                rows: 1,
                columns: 0,
                interior: 1
            }
            .validate(),
            Err(MpsBenchError::InvalidParameter(_))
        ));
        assert!(matches!(
            ImageExtent::new(0, 8),
            Err(MpsBenchError::InvalidParameter(_))
        ));
        assert!(matches!(
            ImageExtent::new(MAX_BENCH_DIMENSION + 1, 8),
            Err(MpsBenchError::InvalidParameter(_))
        ));
    }

    #[test]
    fn invalid_configuration_is_rejected() {
        assert!(BenchmarkConfig::new(0, 0).validate().is_err());
        assert!(
            BenchmarkConfig::new(MAX_BENCH_ITERATIONS + 1, 0)
                .validate()
                .is_err()
        );
        assert!(
            BenchmarkConfig::new(1, MAX_BENCH_WARMUP + 1)
                .validate()
                .is_err()
        );
        assert!(BenchmarkConfig::new(1, 1).validate().is_ok());
    }

    #[test]
    fn timing_loop_runs_warmup_plus_iterations() {
        let mut calls = 0;
        let samples = timed_loop(BenchmarkConfig::new(3, 2), || {
            calls += 1;
            Ok(())
        })
        .expect("loop succeeds");
        assert_eq!(calls, 5);
        assert_eq!(samples.len(), 3);
    }

    #[test]
    fn timing_loop_propagates_errors() {
        let mut calls = 0;
        let result = timed_loop(BenchmarkConfig::new(3, 0), || {
            calls += 1;
            if calls == 2 {
                Err(MpsBenchError::CommandFailed("boom".to_string()))
            } else {
                Ok(())
            }
        });
        assert!(matches!(result, Err(MpsBenchError::CommandFailed(_))));
        assert_eq!(calls, 2);
    }

    #[test]
    fn report_summarizes_samples() {
        let params = MpsParams::Scale {
            source: extent(1920, 1080),
            destination: extent(960, 540),
        };
        let kernel = MpsOperation::LanczosScale.kernel();
        let samples = [Duration::from_millis(3), Duration::from_millis(1)];
        let report =
            BenchmarkReport::from_samples(kernel, params, BenchmarkConfig::new(2, 0), &samples)
                .expect("two samples");
        assert_eq!(report.min, Duration::from_millis(1));
        assert_eq!(report.max, Duration::from_millis(3));
        assert_eq!(report.mean, Duration::from_millis(2));
        assert_eq!(report.median, Duration::from_millis(2));
        let throughput = report
            .throughput_mega_per_second()
            .expect("non-zero mean has throughput");
        assert!(
            (throughput - 1036.8).abs() < 1e-6,
            "unexpected throughput {throughput}"
        );
    }

    #[test]
    fn report_requires_samples() {
        assert_eq!(
            BenchmarkReport::from_samples(
                MpsOperation::GaussianBlur.kernel(),
                MpsParams::GaussianBlur {
                    sigma: 1.0,
                    extent: extent(8, 8)
                },
                BenchmarkConfig::new(1, 0),
                &[],
            ),
            Err(MpsBenchError::NoSamples)
        );
    }

    #[test]
    fn formatting_is_stable() {
        let report = BenchmarkReport::from_samples(
            MpsOperation::LanczosScale.kernel(),
            MpsParams::Scale {
                source: extent(1920, 1080),
                destination: extent(960, 540),
            },
            BenchmarkConfig::new(2, 1),
            &[Duration::from_millis(1), Duration::from_millis(3)],
        )
        .expect("two samples");
        assert_eq!(
            report.format(),
            "MPS benchmark: MPSImageLanczosScale (Lanczos scale)\n\
             params: scale 1920x1080 -> 960x540\n\
             iterations: 2 warmup: 1\n\
             mean 2.000 ms  min 1.000 ms  max 3.000 ms  median 2.000 ms\n\
             throughput: 1036.8 Mpix/s\n"
        );
    }

    #[test]
    fn unsupported_kernels_are_explicit_errors() {
        assert_eq!(check_supported(MpsOperation::LanczosScale), Ok(()));
        assert_eq!(check_supported(MpsOperation::BilinearScale), Ok(()));
        for operation in [
            MpsOperation::GaussianBlur,
            MpsOperation::ColorConversion,
            MpsOperation::MatrixMultiplication,
        ] {
            let error = check_supported(operation).expect_err("kernel is not enabled");
            assert_eq!(
                error,
                MpsBenchError::UnsupportedKernel {
                    class: operation.kernel().class
                }
            );
            assert!(operation.kernel().required_feature.is_some());
            assert!(error.to_string().contains("not available"));
        }
    }

    #[test]
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    fn gpu_entry_point_without_device_returns_no_gpu_device() {
        let params = MpsParams::Scale {
            source: extent(8, 8),
            destination: extent(4, 4),
        };
        assert_eq!(
            benchmark_on_gpu(
                None,
                MpsOperation::LanczosScale,
                params,
                BenchmarkConfig::new(1, 0)
            ),
            Err(MpsBenchError::NoGpuDevice)
        );
    }

    /// GPU test: runs a real `MPSImageLanczosScale` encode. Ignored by
    /// default; it needs a Metal device and was not run by the pure suite.
    ///
    /// This only checks that a submission completed with a non-zero mean
    /// duration; [`benchmark_on_gpu`] discards the destination texture, so it
    /// cannot say anything about the pixels. Pixel correctness is covered by
    /// `gpu_bilinear_scale_matches_scalar_reference` and
    /// `gpu_lanczos_scale_matches_scalar_reference` below.
    #[test]
    #[ignore = "requires a Metal device"]
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    fn gpu_scale_benchmark_encodes_mps() {
        let device = objc2_metal::MTLCreateSystemDefaultDevice().expect("Metal device");
        let params = MpsParams::Scale {
            source: extent(64, 64),
            destination: extent(32, 32),
        };
        let report = benchmark_on_gpu(
            Some(&device),
            MpsOperation::LanczosScale,
            params,
            BenchmarkConfig::new(4, 1),
        )
        .expect("MPS scale benchmark");
        assert!(report.mean > Duration::ZERO);
    }

    // ---------------------------------------------------------------------
    // Independent pixel validation of the MPS scale kernels.
    //
    // MPS is a black box: the GPU writes an RGBA8 texture and the only
    // trustworthy check is to read it back and compare it with a scalar
    // reference computed here on the CPU, without calling MPS. The references
    // below implement plain bilinear and Lanczos-3 resampling with clamp
    // addressing, using the usual sampler mapping
    // `src = (dst + 0.5) * src_size / dst_size - 0.5`.
    //
    // The references are pure and are themselves tested by the pure suite. The
    // GPU round-trip tests are `#[ignore]`d because they need a Metal device.
    // ---------------------------------------------------------------------

    /// Deterministic RGBA8 test image: a smooth, low-amplitude ramp in RGB
    /// with opaque alpha.
    ///
    /// The amplitude is deliberately small (a few levels per texel) so that a
    /// half-texel phase difference between MPS and the reference moves a
    /// channel by well under one level. That keeps the comparison about the
    /// filter rather than about an undocumented sampling-grid convention.
    fn deterministic_rgba8(width: usize, height: usize) -> Vec<u8> {
        let mut pixels = Vec::with_capacity(width * height * 4);
        for y in 0..height {
            for x in 0..width {
                pixels.push(u8::try_from(x * 4).expect("test image fits 8 bits"));
                pixels.push(u8::try_from(y * 4).expect("test image fits 8 bits"));
                pixels.push(u8::try_from((x + y) * 2).expect("test image fits 8 bits"));
                pixels.push(255);
            }
        }
        pixels
    }

    /// One channel of one texel as a normalized value, with clamp addressing.
    fn texel(
        source: &[u8],
        width: usize,
        height: usize,
        x: isize,
        y: isize,
        channel: usize,
    ) -> f64 {
        let x = x.clamp(0, width as isize - 1) as usize;
        let y = y.clamp(0, height as isize - 1) as usize;
        f64::from(source[(y * width + x) * 4 + channel]) / 255.0
    }

    /// Round a normalized value back to an 8-bit unorm sample.
    fn quantize(value: f64) -> u8 {
        (value.clamp(0.0, 1.0) * 255.0).round() as u8
    }

    /// Scalar bilinear resample of tightly packed RGBA8 with clamp addressing.
    fn bilinear_reference(
        source: &[u8],
        source_width: usize,
        source_height: usize,
        width: usize,
        height: usize,
    ) -> Vec<u8> {
        assert_eq!(source.len(), source_width * source_height * 4);
        let mut output = vec![0u8; width * height * 4];
        for y in 0..height {
            let source_y = (y as f64 + 0.5) * (source_height as f64 / height as f64) - 0.5;
            let y0 = source_y.floor();
            let fy = source_y - y0;
            let y0 = y0 as isize;
            for x in 0..width {
                let source_x = (x as f64 + 0.5) * (source_width as f64 / width as f64) - 0.5;
                let x0 = source_x.floor();
                let fx = source_x - x0;
                let x0 = x0 as isize;
                let mut texel_out = [0u8; 4];
                for (channel, value) in texel_out.iter_mut().enumerate() {
                    let top = texel(source, source_width, source_height, x0, y0, channel)
                        * (1.0 - fx)
                        + texel(source, source_width, source_height, x0 + 1, y0, channel) * fx;
                    let bottom = texel(source, source_width, source_height, x0, y0 + 1, channel)
                        * (1.0 - fx)
                        + texel(source, source_width, source_height, x0 + 1, y0 + 1, channel) * fx;
                    *value = quantize(top * (1.0 - fy) + bottom * fy);
                }
                output[(y * width + x) * 4..][..4].copy_from_slice(&texel_out);
            }
        }
        output
    }

    /// Lanczos reconstruction kernel: `sinc(x) * sinc(x / lobes)` for
    /// `|x| < lobes`, and zero beyond.
    fn lanczos_weight(distance: f64, lobes: f64) -> f64 {
        if distance == 0.0 {
            return 1.0;
        }
        if distance.abs() >= lobes {
            return 0.0;
        }
        let pi_x = std::f64::consts::PI * distance;
        let sinc = pi_x.sin() / pi_x;
        let pi_x_over_lobes = pi_x / lobes;
        sinc * (pi_x_over_lobes.sin() / pi_x_over_lobes)
    }

    /// Scalar separable Lanczos-`lobes` resample of RGBA8 with clamp
    /// addressing. Weights are normalized per output texel so a constant image
    /// is reproduced exactly regardless of how edge taps are handled.
    fn lanczos_reference(
        source: &[u8],
        source_width: usize,
        source_height: usize,
        width: usize,
        height: usize,
        lobes: usize,
    ) -> Vec<u8> {
        assert_eq!(source.len(), source_width * source_height * 4);
        let mut output = vec![0u8; width * height * 4];
        let lobes = lobes as isize;
        let lobe_scale = lobes as f64;
        for y in 0..height {
            let source_y = (y as f64 + 0.5) * (source_height as f64 / height as f64) - 0.5;
            let y0 = source_y.floor() as isize;
            let taps_y: Vec<(isize, f64)> = (y0 - lobes + 1..=y0 + lobes)
                .map(|tap| (tap, lanczos_weight(source_y - tap as f64, lobe_scale)))
                .collect();
            for x in 0..width {
                let source_x = (x as f64 + 0.5) * (source_width as f64 / width as f64) - 0.5;
                let x0 = source_x.floor() as isize;
                let taps_x: Vec<(isize, f64)> = (x0 - lobes + 1..=x0 + lobes)
                    .map(|tap| (tap, lanczos_weight(source_x - tap as f64, lobe_scale)))
                    .collect();
                let mut texel_out = [0u8; 4];
                for (channel, value) in texel_out.iter_mut().enumerate() {
                    let mut sum = 0.0;
                    let mut weight_sum = 0.0;
                    for &(tap_x, weight_x) in &taps_x {
                        for &(tap_y, weight_y) in &taps_y {
                            let weight = weight_x * weight_y;
                            sum +=
                                texel(source, source_width, source_height, tap_x, tap_y, channel)
                                    * weight;
                            weight_sum += weight;
                        }
                    }
                    *value = quantize(sum / weight_sum);
                }
                output[(y * width + x) * 4..][..4].copy_from_slice(&texel_out);
            }
        }
        output
    }

    /// Largest absolute per-channel difference between two RGBA8 images, and
    /// the byte index where it occurs.
    fn max_channel_error(actual: &[u8], expected: &[u8]) -> (u8, usize) {
        assert_eq!(actual.len(), expected.len(), "image sizes differ");
        let mut worst = (0u8, 0usize);
        for (index, (&actual, &expected)) in actual.iter().zip(expected).enumerate() {
            let error = actual.abs_diff(expected);
            if error > worst.0 {
                worst = (error, index);
            }
        }
        worst
    }

    /// Assert an RGBA8 image is non-empty, has non-zero RGB and is not a
    /// uniform colour, so a kernel that wrote nothing (or one texel) cannot
    /// pass. Alpha is excluded because opaque input makes it 255 everywhere.
    fn assert_non_trivial_image(pixels: &[u8], width: usize, height: usize) {
        assert_eq!(
            pixels.len(),
            width * height * 4,
            "image is empty or truncated"
        );
        let first = &pixels[..3];
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|texel| texel[..3].iter().any(|&channel| channel != 0)),
            "RGB is all zeros"
        );
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|texel| texel[..3] != first[..]),
            "RGB is uniform, so the kernel wrote no image structure"
        );
    }

    #[test]
    fn deterministic_test_image_is_non_trivial() {
        let image = deterministic_rgba8(8, 8);
        assert_non_trivial_image(&image, 8, 8);
        assert!(image.as_chunks::<4>().0.iter().all(|texel| texel[3] == 255));
    }

    #[test]
    fn bilinear_reference_is_identity_at_matching_extent() {
        let source = deterministic_rgba8(5, 7);
        let scaled = bilinear_reference(&source, 5, 7, 5, 7);
        assert_eq!(max_channel_error(&scaled, &source).0, 0);
    }

    #[test]
    fn bilinear_reference_upscale_matches_hand_computed_values() {
        // 2x1 source, red channel 0 then 100. At 4x1 the texel centres land at
        // source x = -0.25, 0.25, 0.75, 1.25, giving 0, 25, 75, 100.
        let source = [0u8, 0, 0, 0, 100, 0, 0, 0];
        let scaled = bilinear_reference(&source, 2, 1, 4, 1);
        let expected_red = [0u8, 25, 75, 100];
        for (texel, expected) in scaled.as_chunks::<4>().0.iter().zip(expected_red) {
            assert!(texel[0].abs_diff(expected) <= 1, "{texel:?} vs {expected}");
            assert_eq!(&texel[1..], &[0, 0, 0]);
        }
    }

    #[test]
    fn bilinear_reference_preserves_a_constant_image() {
        let constant = [37u8, 128, 200, 255];
        let source: Vec<u8> = (0..16).flat_map(|_| constant).collect();
        for (width, height) in [(8, 8), (3, 5), (1, 1)] {
            let scaled = bilinear_reference(&source, 4, 4, width, height);
            for texel in scaled.as_chunks::<4>().0 {
                assert_eq!(*texel, constant, "{width}x{height}");
            }
        }
    }

    #[test]
    fn lanczos_weight_has_the_expected_shape() {
        assert_eq!(lanczos_weight(0.0, 3.0), 1.0);
        assert_eq!(lanczos_weight(3.0, 3.0), 0.0);
        assert_eq!(lanczos_weight(-4.0, 3.0), 0.0);
        assert!(lanczos_weight(1.0, 3.0).abs() < 1e-12);
        assert!(lanczos_weight(2.0, 3.0).abs() < 1e-12);
    }

    #[test]
    fn lanczos_reference_is_identity_at_matching_extent() {
        let source = deterministic_rgba8(5, 7);
        let scaled = lanczos_reference(&source, 5, 7, 5, 7, 3);
        assert!(max_channel_error(&scaled, &source).0 <= 1);
    }

    #[test]
    fn lanczos_reference_preserves_a_constant_image() {
        let constant = [37u8, 128, 200, 255];
        let source: Vec<u8> = (0..16).flat_map(|_| constant).collect();
        for (width, height) in [(8, 8), (3, 5), (1, 1)] {
            let scaled = lanczos_reference(&source, 4, 4, width, height, 3);
            for texel in scaled.as_chunks::<4>().0 {
                assert!(
                    max_channel_error(texel, &constant).0 <= 1,
                    "{width}x{height}"
                );
            }
        }
    }

    /// Upload tightly packed RGBA8 pixels as a source texture.
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    fn upload_rgba8(
        device: &objc2::runtime::ProtocolObject<dyn objc2_metal::MTLDevice>,
        width: usize,
        height: usize,
        pixels: &[u8],
    ) -> MetalRgba8Texture {
        let descriptor = Rgba8TextureDesc::new(width, height, 1).expect("texture descriptor");
        let mip = crate::texture_pipeline::Rgba8MipLevel::new_packed(0, width, height, pixels);
        MetalRgba8Texture::upload(device, descriptor, &[mip]).expect("source texture")
    }

    /// Encode one MPS scale pass into `destination` and read it back.
    ///
    /// The benchmark entry point discards the destination texture, so pixel
    /// validation drives the kernel directly here.
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    fn scale_once_and_read_back(
        device: &objc2::runtime::ProtocolObject<dyn objc2_metal::MTLDevice>,
        operation: MpsOperation,
        source: &MetalRgba8Texture,
        destination: &MetalRgba8Texture,
    ) -> Vec<u8> {
        let queue = device.newCommandQueue().expect("command queue");
        let kernel = ScaleKernel::new(device, operation).expect("scale kernel");
        autoreleasepool(|_| {
            let command = queue.commandBuffer().expect("command buffer");
            kernel.encode(&command, source.raw(), destination.raw());
            command.commit();
            command.waitUntilCompleted();
            crate::wait_and_check_command(&command).expect("MPS scale pass completed");
        });
        destination
            .read_back(device, &queue, 0)
            .expect("read back destination")
    }

    /// GPU test: bilinear scale pixels against the scalar reference.
    ///
    /// Bound: every channel within `BILINEAR_TOLERANCE` (3 of 255).
    /// Bilinear is fully specified, but MPS runs on 8-bit unorm with
    /// undocumented fixed-point weights and sampling-grid phase, so exact
    /// byte equality would be over-specified. The budget is one level for
    /// unorm rounding on each side, one for weight precision and phase (the
    /// test image ramps by 4 per source texel, and at 2x the phase
    /// uncertainty moves a sample by well under one texel).
    #[test]
    #[ignore = "requires a Metal device"]
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    fn gpu_bilinear_scale_matches_scalar_reference() {
        const BILINEAR_TOLERANCE: u8 = 3;
        let device = objc2_metal::MTLCreateSystemDefaultDevice().expect("Metal device");
        let (source_width, source_height) = (8usize, 8usize);
        let (width, height) = (16usize, 16usize);
        let source_pixels = deterministic_rgba8(source_width, source_height);
        let source = upload_rgba8(&device, source_width, source_height, &source_pixels);
        let destination = MetalRgba8Texture::allocate(
            &device,
            Rgba8TextureDesc::new(width, height, 1).expect("destination descriptor"),
        )
        .expect("destination texture");

        let gpu =
            scale_once_and_read_back(&device, MpsOperation::BilinearScale, &source, &destination);
        assert_non_trivial_image(&gpu, width, height);

        let expected =
            bilinear_reference(&source_pixels, source_width, source_height, width, height);
        let (error, index) = max_channel_error(&gpu, &expected);
        assert!(
            error <= BILINEAR_TOLERANCE,
            "bilinear scale differs from the scalar reference by {error}/255 at byte {index} \
             (tolerance {BILINEAR_TOLERANCE})"
        );
    }

    /// GPU test: Lanczos scale pixels against the scalar reference.
    ///
    /// Lanczos is a family of filters, not one exact kernel: Apple does not
    /// document the lobe count, phase or edge normalization MPS uses. This
    /// test separates what can be pinned down from what cannot:
    /// - a constant image must come back constant within unorm rounding (any
    ///   normalized reconstruction filter reproduces a constant), which fails
    ///   for a kernel that did not run or wrote garbage;
    /// - a non-trivial image must come back non-empty and structured;
    /// - against the scalar Lanczos-3 reference every channel must stay
    ///   within `LANCZOS_TOLERANCE` (24 of 255). That bound is loose on
    ///   purpose: it catches a wrong extent, a broken filter or a kernel that
    ///   was never encoded, but it does not certify that Apple's kernel is
    ///   Lanczos-3.
    #[test]
    #[ignore = "requires a Metal device"]
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    fn gpu_lanczos_scale_matches_scalar_reference() {
        const LANCZOS_TOLERANCE: u8 = 24;
        const CONSTANT_TOLERANCE: u8 = 2;
        let device = objc2_metal::MTLCreateSystemDefaultDevice().expect("Metal device");
        let (source_width, source_height) = (8usize, 8usize);
        let (width, height) = (16usize, 16usize);
        let destination_desc =
            Rgba8TextureDesc::new(width, height, 1).expect("destination descriptor");

        // A constant image: any normalized filter must reproduce it.
        let constant = [37u8, 128, 200, 255];
        let constant_pixels: Vec<u8> = (0..source_width * source_height)
            .flat_map(|_| constant)
            .collect();
        let constant_source = upload_rgba8(&device, source_width, source_height, &constant_pixels);
        let constant_destination =
            MetalRgba8Texture::allocate(&device, destination_desc).expect("destination texture");
        let gpu_constant = scale_once_and_read_back(
            &device,
            MpsOperation::LanczosScale,
            &constant_source,
            &constant_destination,
        );
        let (constant_error, constant_index) = max_channel_error(&gpu_constant, &{
            let mut expected = Vec::with_capacity(width * height * 4);
            for _ in 0..width * height {
                expected.extend_from_slice(&constant);
            }
            expected
        });
        assert!(
            constant_error <= CONSTANT_TOLERANCE,
            "Lanczos scale of a constant image differs by {constant_error}/255 at byte \
             {constant_index} (tolerance {CONSTANT_TOLERANCE})"
        );

        // A non-trivial image: structure plus a coarse match to Lanczos-3.
        let source_pixels = deterministic_rgba8(source_width, source_height);
        let source = upload_rgba8(&device, source_width, source_height, &source_pixels);
        let destination =
            MetalRgba8Texture::allocate(&device, destination_desc).expect("destination texture");
        let gpu =
            scale_once_and_read_back(&device, MpsOperation::LanczosScale, &source, &destination);
        assert_non_trivial_image(&gpu, width, height);

        let expected = lanczos_reference(
            &source_pixels,
            source_width,
            source_height,
            width,
            height,
            3,
        );
        let (error, index) = max_channel_error(&gpu, &expected);
        assert!(
            error <= LANCZOS_TOLERANCE,
            "Lanczos scale differs from the scalar Lanczos-3 reference by {error}/255 at byte \
             {index} (tolerance {LANCZOS_TOLERANCE})"
        );
    }
}
