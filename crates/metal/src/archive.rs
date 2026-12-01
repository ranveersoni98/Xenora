// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded `MTLBinaryArchive` persistent compute pipeline cache.
//!
//! Wraps Metal binary archives with explicit file-hygiene validation (leaf
//! symlink refusal, regular-file checks, `MAX_ARCHIVE_BYTES` caps, atomic
//! temp-file + rename persistence) and explicit `MTL_SHADER_VALIDATION` mode
//! matching so cached pipelines never silently cross validation configurations.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSArray, NSString, NSURL};
use objc2_metal::{
    MTLBinaryArchive, MTLBinaryArchiveDescriptor, MTLComputePipelineDescriptor,
    MTLComputePipelineState, MTLDevice, MTLFunction, MTLPipelineOption,
};

use crate::compute::MetalError;

/// Upper bound on serialized `MTLBinaryArchive` files accepted or written.
pub const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Telemetry recorded for a [`PipelineBinaryArchive`] instance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BinaryArchiveStats {
    /// Whether an existing archive file on disk was loaded when opening.
    pub opened_existing: bool,
    /// Number of compute pipeline builds that searched this archive.
    pub archive_lookups: u64,
    /// Number of compute functions explicitly added into this archive.
    pub recorded_functions: u64,
    /// Number of successful atomic saves performed via [`PipelineBinaryArchive::save_to_path`].
    pub save_count: u64,
}

/// Bounded wrapper around a device-specific `MTLBinaryArchive`.
pub struct PipelineBinaryArchive {
    archive: Retained<ProtocolObject<dyn MTLBinaryArchive>>,
    shader_validation: bool,
    stats: BinaryArchiveStats,
}

// SAFETY: `MTLBinaryArchive` calls are synchronized by callers owning
// `PipelineBinaryArchive` (or `NativeCompute`'s mutex), and Metal documents
// pipeline archive serialization/lookup objects as safe for serialized host use.
unsafe impl Send for PipelineBinaryArchive {}

impl PipelineBinaryArchive {
    /// Creates an empty in-memory binary archive for `device`.
    pub fn create_empty(device: &ProtocolObject<dyn MTLDevice>) -> Result<Self, MetalError> {
        Self::open_or_create(device, None)
    }

    /// Opens an existing serialized binary archive from `path` after safety checks.
    pub fn open(device: &ProtocolObject<dyn MTLDevice>, path: &Path) -> Result<Self, MetalError> {
        let meta = inspect_leaf_path(path, "open_binary_archive")?
            .ok_or_else(|| MetalError::new("open_binary_archive", "archive file does not exist"))?;
        if meta.len() > MAX_ARCHIVE_BYTES {
            return Err(MetalError::new(
                "open_binary_archive",
                format!(
                    "archive file ({} bytes) exceeds {}-byte bound",
                    meta.len(),
                    MAX_ARCHIVE_BYTES
                ),
            ));
        }
        Self::open_or_create(device, Some(path))
    }

    /// Opens an existing archive at `path` if present, or creates an empty archive if absent.
    pub fn open_or_create(
        device: &ProtocolObject<dyn MTLDevice>,
        path: Option<&Path>,
    ) -> Result<Self, MetalError> {
        let shader_validation = current_shader_validation();
        let mut opened_existing = false;
        autoreleasepool(|_| {
            let descriptor = MTLBinaryArchiveDescriptor::new();
            if let Some(archive_path) = path
                && let Some(meta) = inspect_leaf_path(archive_path, "open_or_create_archive")?
            {
                if meta.len() > MAX_ARCHIVE_BYTES {
                    return Err(MetalError::new(
                        "open_or_create_archive",
                        format!(
                            "archive file ({} bytes) exceeds {}-byte bound",
                            meta.len(),
                            MAX_ARCHIVE_BYTES
                        ),
                    ));
                }
                let url = path_to_file_url(archive_path, "open_or_create_archive")?;
                descriptor.setUrl(Some(&url));
                opened_existing = true;
            }

            let archive = device
                .newBinaryArchiveWithDescriptor_error(&descriptor)
                .map_err(|error| {
                    MetalError::new(
                        "newBinaryArchiveWithDescriptor",
                        error.localizedDescription().to_string(),
                    )
                })?;

            Ok(Self {
                archive,
                shader_validation,
                stats: BinaryArchiveStats {
                    opened_existing,
                    archive_lookups: 0,
                    recorded_functions: 0,
                    save_count: 0,
                },
            })
        })
    }

    /// Returns whether shader validation was active when this archive was opened.
    pub const fn shader_validation(&self) -> bool {
        self.shader_validation
    }

    /// Returns accumulated lookup, recording, and save counters.
    pub const fn stats(&self) -> BinaryArchiveStats {
        self.stats
    }

    /// Records the compiled machine code for `function` into this archive.
    pub fn add_compute_function(
        &mut self,
        function: &ProtocolObject<dyn MTLFunction>,
    ) -> Result<(), MetalError> {
        autoreleasepool(|_| {
            let descriptor = MTLComputePipelineDescriptor::new();
            descriptor.setComputeFunction(Some(function));
            self.archive
                .addComputePipelineFunctionsWithDescriptor_error(&descriptor)
                .map_err(|error| {
                    MetalError::new(
                        "addComputePipelineFunctionsWithDescriptor",
                        error.localizedDescription().to_string(),
                    )
                })?;
            self.stats.recorded_functions = self.stats.recorded_functions.saturating_add(1);
            Ok(())
        })
    }

    /// Builds a compute pipeline state searching this binary archive first.
    pub fn compile_compute_pipeline(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        function: &ProtocolObject<dyn MTLFunction>,
    ) -> Result<Retained<ProtocolObject<dyn MTLComputePipelineState>>, MetalError> {
        autoreleasepool(|_| {
            let descriptor = MTLComputePipelineDescriptor::new();
            descriptor.setComputeFunction(Some(function));
            let archive_ref: &ProtocolObject<dyn MTLBinaryArchive> = &self.archive;
            let archives = NSArray::from_slice(&[archive_ref]);
            descriptor.setBinaryArchives(Some(&archives));
            self.stats.archive_lookups = self.stats.archive_lookups.saturating_add(1);
            device
                .newComputePipelineStateWithDescriptor_options_reflection_error(
                    &descriptor,
                    MTLPipelineOption::None,
                    None,
                )
                .map_err(|error| {
                    MetalError::new(
                        "newComputePipelineStateWithDescriptor",
                        error.localizedDescription().to_string(),
                    )
                })
        })
    }

    /// Atomically serializes this archive to `path` via a sibling temp file and rename.
    pub fn save_to_path(&mut self, path: &Path) -> Result<u64, MetalError> {
        let _ = inspect_leaf_path(path, "save_binary_archive")?;
        let parent = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .ok_or_else(|| {
                MetalError::new("save_binary_archive", "archive path must name a directory")
            })?;
        let parent_meta = fs::metadata(parent).map_err(|error| {
            MetalError::new(
                "save_binary_archive",
                format!("archive parent directory unavailable: {error}"),
            )
        })?;
        if !parent_meta.is_dir() {
            return Err(MetalError::new(
                "save_binary_archive",
                "archive parent path is not a directory",
            ));
        }

        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                MetalError::new(
                    "save_binary_archive",
                    "archive file name must be valid UTF-8",
                )
            })?;

        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
        if fs::symlink_metadata(&temp_path).is_ok() {
            return Err(MetalError::new(
                "save_binary_archive",
                "temporary archive path already exists",
            ));
        }

        let url = path_to_file_url(&temp_path, "save_binary_archive")?;
        let serialize_result = autoreleasepool(|_| {
            self.archive.serializeToURL_error(&url).map_err(|error| {
                MetalError::new("serializeToURL", error.localizedDescription().to_string())
            })
        });
        if let Err(err) = serialize_result {
            let _ = fs::remove_file(&temp_path);
            return Err(err);
        }

        let written_len = match fs::symlink_metadata(&temp_path) {
            Ok(meta) if meta.file_type().is_file() => meta.len(),
            Ok(_) => {
                let _ = fs::remove_file(&temp_path);
                return Err(MetalError::new(
                    "save_binary_archive",
                    "serialized archive is not a regular file",
                ));
            }
            Err(error) => {
                let _ = fs::remove_file(&temp_path);
                return Err(MetalError::new(
                    "save_binary_archive",
                    format!("failed to stat serialized archive: {error}"),
                ));
            }
        };

        if written_len > MAX_ARCHIVE_BYTES {
            let _ = fs::remove_file(&temp_path);
            return Err(MetalError::new(
                "save_binary_archive",
                format!(
                    "serialized archive ({written_len} bytes) exceeds {}-byte bound",
                    MAX_ARCHIVE_BYTES
                ),
            ));
        }

        fs::rename(&temp_path, path).map_err(|error| {
            let _ = fs::remove_file(&temp_path);
            MetalError::new(
                "save_binary_archive",
                format!("failed to replace archive file: {error}"),
            )
        })?;
        self.stats.save_count = self.stats.save_count.saturating_add(1);
        Ok(written_len)
    }
}

pub(crate) fn current_shader_validation() -> bool {
    std::env::var("MTL_SHADER_VALIDATION").as_deref() == Ok("1")
}

fn inspect_leaf_path(path: &Path, op: &'static str) -> Result<Option<fs::Metadata>, MetalError> {
    if path.as_os_str().is_empty() {
        return Err(MetalError::new(op, "archive path must not be empty"));
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(MetalError::new(
                    op,
                    "refusing symlink at binary archive path",
                ));
            }
            if !meta.file_type().is_file() {
                return Err(MetalError::new(
                    op,
                    "binary archive path is not a regular file",
                ));
            }
            Ok(Some(meta))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(MetalError::new(
            op,
            format!("failed to inspect archive path: {error}"),
        )),
    }
}

fn path_to_file_url(path: &Path, op: &'static str) -> Result<Retained<NSURL>, MetalError> {
    let text = path
        .to_str()
        .ok_or_else(|| MetalError::new(op, "archive path must be valid UTF-8"))?;
    let ns_path = NSString::from_str(text);
    Ok(NSURL::fileURLWithPath(&ns_path))
}
