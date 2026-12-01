// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::VecDeque;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use objc2::Message;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::CGSize;
use objc2_metal::{
    MTLClearColor, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder, MTLCommandQueue,
    MTLDevice, MTLLoadAction, MTLPixelFormat, MTLRenderPassDescriptor, MTLResource, MTLSharedEvent,
    MTLStorageMode, MTLStoreAction, MTLTexture, MTLTextureDescriptor, MTLTextureType,
    MTLTextureUsage,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};

use crate::compute::{MetalError, NativeCompute, check_command_status};

/// Maximum width or height accepted by the bounded presentation contract.
pub const MAX_PRESENT_DIMENSION: usize = 4096;
/// Maximum number of submitted frames that may be incomplete at once.
pub const MAX_PRESENT_FRAMES_IN_FLIGHT: usize = 3;
/// The pixel format used by the synthetic presenter.
pub const PRESENT_PIXEL_FORMAT: MTLPixelFormat = MTLPixelFormat::RGBA8Unorm;
const PRESENT_WAIT_TIMEOUT: Duration = Duration::from_secs(1);

/// A bounded presentation surface backed either by a `CAMetalLayer` or by a
/// deterministic headless texture ring.
///
/// Frames are numbered from one. Before frame `n` is acquired, the presenter
/// waits for frame `n - MAX_PRESENT_FRAMES_IN_FLIGHT` to complete on the GPU. Every
/// successful finish encodes the frame number into one `MTLSharedEvent`, so
/// the same ordering rule applies to layer-backed and headless frames.
pub struct MetalPresenter {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    event: Retained<ProtocolObject<dyn MTLSharedEvent>>,
    target: PresentTarget,
    width: usize,
    height: usize,
    next_sequence: u64,
    retired_sequence: u64,
    submitted: VecDeque<SubmittedFrame>,
}

struct SubmittedFrame {
    sequence: u64,
    command: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
}

enum PresentTarget {
    Headless {
        ring: Vec<Retained<ProtocolObject<dyn MTLTexture>>>,
    },
    Layer {
        layer: Retained<CAMetalLayer>,
    },
}

/// One acquired frame. Call [`Self::finish`] exactly once. Dropping an
/// acquired frame without finishing it cancels that unsubmitted frame; its
/// sequence number is reused by the next acquire.
#[must_use]
pub struct PresentFrame<'a> {
    presenter: &'a mut MetalPresenter,
    sequence: u64,
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
    drawable: Option<Retained<ProtocolObject<dyn CAMetalDrawable>>>,
    command: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
}

/// A committed presentation submission. [`PresentFrame::finish`] returns before
/// GPU completion; wait with [`MetalPresenter::flush`] before reading it, or
/// use [`PresentFrame::finish_and_wait`] for synchronous completion. A headless
/// texture is reused after three frame numbers; read it before ring reuse.
/// Layer mode returns the drawable texture submitted for presentation.
pub struct PresentedFrame {
    pub sequence: u64,
    pub texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

impl NativeCompute {
    /// Create a headless presenter with a bounded ring of shared RGBA8 textures.
    pub fn new_headless_presenter(
        &self,
        width: usize,
        height: usize,
    ) -> Result<MetalPresenter, MetalError> {
        validate_present_extent(width, height)?;
        autoreleasepool(|_| {
            let ring = new_present_textures(self.device(), width, height)?;
            self.new_presenter(PresentTarget::Headless { ring }, width, height)
        })
    }

    /// Create a presenter and its configured `CAMetalLayer`.
    ///
    /// The caller owns attaching the layer to an AppKit view on the main
    /// thread. The layer uses three drawables, RGBA8Unorm, explicit drawable
    /// sizing and timeout-enabled acquisition. Xenora does not create or own
    /// the windowing object here.
    pub fn new_layer_presenter(
        &self,
        width: usize,
        height: usize,
    ) -> Result<MetalPresenter, MetalError> {
        validate_present_extent(width, height)?;
        autoreleasepool(|_| {
            let layer = CAMetalLayer::new();
            layer.setDevice(Some(self.device()));
            layer.setPixelFormat(PRESENT_PIXEL_FORMAT);
            layer.setFramebufferOnly(false);
            layer.setMaximumDrawableCount(MAX_PRESENT_FRAMES_IN_FLIGHT);
            layer.setAllowsNextDrawableTimeout(true);
            layer.setPresentsWithTransaction(false);
            layer.setDrawableSize(CGSize::new(width as f64, height as f64));
            self.new_presenter(PresentTarget::Layer { layer }, width, height)
        })
    }

    fn new_presenter(
        &self,
        target: PresentTarget,
        width: usize,
        height: usize,
    ) -> Result<MetalPresenter, MetalError> {
        let event = self
            .device()
            .newSharedEvent()
            .ok_or_else(|| MetalError::new("newSharedEvent", "presentation event unavailable"))?;
        event.setSignaledValue(0);
        Ok(MetalPresenter {
            device: Message::retain(self.device()),
            queue: Message::retain(self.queue()),
            event,
            target,
            width,
            height,
            next_sequence: 1,
            retired_sequence: 0,
            submitted: VecDeque::with_capacity(MAX_PRESENT_FRAMES_IN_FLIGHT),
        })
    }
}

impl MetalPresenter {
    /// Return the configured layer for an AppKit integration, or `None` in
    /// headless mode. The layer must only be attached on the main thread.
    pub fn layer(&self) -> Option<Retained<CAMetalLayer>> {
        match &self.target {
            PresentTarget::Layer { layer } => Some(layer.clone()),
            PresentTarget::Headless { .. } => None,
        }
    }

    pub fn extent(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// Resize the surface after every submitted frame has completed. Headless
    /// textures are recreated as a bounded ring; a layer receives a new explicit
    /// drawable size. Waiting here preserves the three-frame bound across the
    /// exchange rather than adding a new ring beside the old in-flight ring.
    ///
    /// A layer may be resized to a zero width or height to represent a minimized
    /// or invisible native view. Acquisition may report bounded drawable loss
    /// without treating minimization as a fatal backend error.
    /// Headless rings do not have a meaningful zero-sized target and reject it.
    pub fn resize(&mut self, width: usize, height: usize) -> Result<(), MetalError> {
        validate_resize_extent(
            matches!(self.target, PresentTarget::Headless { .. }),
            width,
            height,
        )?;
        self.retire_through(self.next_sequence.saturating_sub(1))?;
        autoreleasepool(|_| {
            match &mut self.target {
                PresentTarget::Headless { ring } => {
                    *ring = new_present_textures(&self.device, width, height)?;
                }
                PresentTarget::Layer { layer } => {
                    layer.setDrawableSize(CGSize::new(width as f64, height as f64));
                }
            }
            self.width = width;
            self.height = height;
            Ok(())
        })
    }

    /// Acquire the next frame after enforcing the bounded frames-in-flight
    /// timeline. A layer whose drawable is temporarily unavailable returns an
    /// explicit error instead of blocking forever.
    pub fn acquire_frame(&mut self) -> Result<PresentFrame<'_>, MetalError> {
        autoreleasepool(|_| {
            let sequence = self.next_sequence;
            if sequence > MAX_PRESENT_FRAMES_IN_FLIGHT as u64 {
                let required = sequence - MAX_PRESENT_FRAMES_IN_FLIGHT as u64;
                self.retire_through(required)?;
            }

            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new(
                    "commandBuffer",
                    "presentation command buffer creation failed",
                )
            })?;
            let (texture, drawable) = match &mut self.target {
                PresentTarget::Headless { ring } => {
                    let index = (usize::try_from(sequence - 1).map_err(|_| {
                        MetalError::new("presentation sequence", "sequence does not fit usize")
                    })?) % ring.len();
                    (ring[index].clone(), None)
                }
                PresentTarget::Layer { layer } => {
                    let drawable = layer.nextDrawable().ok_or_else(|| {
                        MetalError::new(
                            "nextDrawable",
                            "CAMetalLayer returned no drawable before its timeout",
                        )
                    })?;
                    (drawable.texture(), Some(drawable))
                }
            };

            Ok(PresentFrame {
                presenter: self,
                sequence,
                texture,
                drawable,
                command,
            })
        })
    }

    /// Highest contiguous frame number with both a signaled event and a
    /// successful terminal command status. A later signal alone cannot advance
    /// this value past a failed or unfinished command.
    pub fn completed_sequence(&self) -> u64 {
        let signaled = self.event.signaledValue();
        let mut completed = self.retired_sequence;
        for frame in &self.submitted {
            if frame.sequence != completed + 1
                || frame.sequence > signaled
                || frame.command.status() != MTLCommandBufferStatus::Completed
            {
                break;
            }
            completed = frame.sequence;
        }
        completed
    }

    /// Wait until every submitted frame has completed successfully on the GPU.
    /// A frame dropped before submission does not leave a sequence hole. A
    /// timeout leaves the tracked commands intact for a later retry; a command
    /// error remains visible on later waits and prevents unsafe ring reuse.
    pub fn flush(&self) -> Result<(), MetalError> {
        let submitted = self.next_sequence.saturating_sub(1);
        self.wait_for_frame(submitted)
    }

    fn retire_through(&mut self, sequence: u64) -> Result<(), MetalError> {
        self.wait_for_frame(sequence)?;
        while self
            .submitted
            .front()
            .is_some_and(|frame| frame.sequence <= sequence)
        {
            let frame = self.submitted.pop_front().expect("front checked above");
            self.retired_sequence = frame.sequence;
        }
        Ok(())
    }

    fn wait_for_frame(&self, sequence: u64) -> Result<(), MetalError> {
        if sequence <= self.retired_sequence {
            return Ok(());
        }
        let started = Instant::now();
        loop {
            let signaled = self.event.signaledValue();
            let mut completed = self.retired_sequence;
            // Check every relevant command, even if a later shared-event value
            // already signaled. The signal can precede terminal command status.
            for frame in self
                .submitted
                .iter()
                .take_while(|frame| frame.sequence <= sequence)
            {
                let status = frame.command.status();
                if status == MTLCommandBufferStatus::Error {
                    check_command_status(&frame.command, status)?;
                }
                if frame.sequence == completed + 1
                    && frame.sequence <= signaled
                    && status == MTLCommandBufferStatus::Completed
                {
                    completed = frame.sequence;
                }
            }
            if completed == sequence {
                return Ok(());
            }
            let elapsed = started.elapsed();
            if elapsed >= PRESENT_WAIT_TIMEOUT {
                return Err(MetalError::new(
                    "presentation wait",
                    format!(
                        "frame {sequence} did not complete within {PRESENT_WAIT_TIMEOUT:?} (waited {elapsed:?})"
                    ),
                ));
            }
            let remaining = PRESENT_WAIT_TIMEOUT.saturating_sub(elapsed);
            if signaled < sequence {
                // A short event wait also permits polling for an earlier
                // command error that might never signal its event value.
                let millis = u64::try_from(remaining.as_millis()).unwrap_or(0).min(10);
                if millis > 0 {
                    self.event
                        .waitUntilSignaledValue_timeoutMS(sequence, millis);
                    continue;
                }
            }
            // Once signaled, wait only for terminal command status. Keep the
            // total budget bounded and avoid an unbounded waitUntilCompleted.
            std::thread::sleep(remaining.min(Duration::from_millis(1)));
        }
    }

    /// Test support: read tightly packed RGBA8 bytes from a completed headless
    /// texture. The caller must ensure all GPU writes are complete and pass
    /// the exact extent of a shared, single-sample, non-framebuffer-only RGBA8
    /// 2D texture. A resized presenter does not reinterpret older rings.
    #[doc(hidden)]
    pub fn read_texture_rgba8(
        texture: &ProtocolObject<dyn MTLTexture>,
        width: usize,
        height: usize,
    ) -> Result<Vec<u8>, MetalError> {
        validate_present_extent(width, height)?;
        if texture.pixelFormat() != PRESENT_PIXEL_FORMAT
            || texture.textureType() != MTLTextureType::Type2D
            || texture.storageMode() != MTLStorageMode::Shared
            || texture.isFramebufferOnly()
            || texture.sampleCount() != 1
            || texture.arrayLength() != 1
            || texture.depth() != 1
            || texture.mipmapLevelCount() != 1
            || texture.width() != width
            || texture.height() != height
        {
            return Err(MetalError::new(
                "presentation readback",
                "expected a matching shared single-level, single-sample RGBA8 2D texture",
            ));
        }
        let mut output = vec![0; width * height * 4];
        let region = objc2_metal::MTLRegion {
            origin: objc2_metal::MTLOrigin { x: 0, y: 0, z: 0 },
            size: objc2_metal::MTLSize {
                width,
                height,
                depth: 1,
            },
        };
        // SAFETY: The checked format has exactly four bytes per pixel, and the
        // checked texture type and extent match this level-zero region. The
        // shared texture permits CPU readback and the allocation has exactly
        // width*height*4 bytes with tightly packed rows. The caller ensures
        // GPU writes have completed before reading.
        unsafe {
            texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::from(output.as_mut_slice()).cast(),
                width * 4,
                region,
                0,
            );
        }
        Ok(output)
    }
}

impl PresentFrame<'_> {
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// The render target for this frame. Advanced integrations may encode
    /// their own pass; the simple contract below supplies a validated clear.
    pub fn texture(&self) -> &ProtocolObject<dyn MTLTexture> {
        &self.texture
    }

    /// Encode a full-frame clear in the frame's command buffer. `color` is
    /// RGBA8 and is converted to normalized floating-point channels.
    pub fn encode_clear(&self, color: [u8; 4]) -> Result<(), MetalError> {
        autoreleasepool(|_| {
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            // SAFETY: The pass has one color attachment at slot zero.
            let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            attachment.setTexture(Some(&self.texture));
            attachment.setLoadAction(MTLLoadAction::Clear);
            attachment.setStoreAction(MTLStoreAction::Store);
            let [red, green, blue, alpha] = color.map(|component| f64::from(component) / 255.0);
            attachment.setClearColor(MTLClearColor {
                red,
                green,
                blue,
                alpha,
            });
            let encoder = self
                .command
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| {
                    MetalError::new(
                        "renderCommandEncoderWithDescriptor",
                        "presentation clear encoder creation failed",
                    )
                })?;
            encoder.endEncoding();
            Ok(())
        })
    }

    /// Finish the frame, present it when layer-backed, signal the frame
    /// sequence and commit the command buffer. This method does not wait for
    /// GPU completion; the next acquire enforces the three-frame bound.
    pub fn finish(self) -> Result<PresentedFrame, MetalError> {
        self.finish_inner(false)
    }

    /// Finish the frame and wait for its GPU completion, surfacing Metal
    /// command errors before exact readback.
    pub fn finish_and_wait(self) -> Result<PresentedFrame, MetalError> {
        self.finish_inner(true)
    }

    fn finish_inner(self, wait: bool) -> Result<PresentedFrame, MetalError> {
        autoreleasepool(|_| {
            if let Some(drawable) = &self.drawable {
                // CAMetalDrawable implements MTLDrawable. Presenting through the
                // command buffer orders presentation after the encoded render pass
                // on Metal's submission timeline.
                self.command.presentDrawable(drawable.as_ref());
            }
            self.command
                .encodeSignalEvent_value((*self.presenter.event).as_ref(), self.sequence);
            let next_sequence =
                self.presenter.next_sequence.checked_add(1).ok_or_else(|| {
                    MetalError::new("presentation sequence", "sequence overflowed")
                })?;
            debug_assert!(self.presenter.submitted.len() < MAX_PRESENT_FRAMES_IN_FLIGHT);
            self.presenter.submitted.push_back(SubmittedFrame {
                sequence: self.sequence,
                command: self.command.clone(),
            });
            self.command.commit();
            self.presenter.next_sequence = next_sequence;
            if wait {
                self.presenter.retire_through(self.sequence)?;
            }
            Ok(PresentedFrame {
                sequence: self.sequence,
                texture: self.texture.clone(),
            })
        })
    }
}

fn validate_present_extent(width: usize, height: usize) -> Result<(), MetalError> {
    validate_extent(false, width, height)
}

fn validate_resize_extent(headless: bool, width: usize, height: usize) -> Result<(), MetalError> {
    validate_extent(!headless, width, height)
}

fn validate_extent(allow_zero: bool, width: usize, height: usize) -> Result<(), MetalError> {
    let zero_invalid = !allow_zero && (width == 0 || height == 0);
    if !zero_invalid && width <= MAX_PRESENT_DIMENSION && height <= MAX_PRESENT_DIMENSION {
        return Ok(());
    }
    Err(MetalError::new(
        "presentation bounds",
        format!(
            "expected dimensions in {}..={MAX_PRESENT_DIMENSION}, got {width}x{height}",
            if allow_zero { "0" } else { "1" }
        ),
    ))
}

fn new_present_textures(
    device: &ProtocolObject<dyn MTLDevice>,
    width: usize,
    height: usize,
) -> Result<Vec<Retained<ProtocolObject<dyn MTLTexture>>>, MetalError> {
    // SAFETY: Dimensions are validated and RGBA8Unorm is renderable on Apple
    // family devices. The descriptor is temporary and fully initialized.
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            PRESENT_PIXEL_FORMAT,
            width,
            height,
            false,
        )
    };
    descriptor.setStorageMode(MTLStorageMode::Shared);
    descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
    (0..MAX_PRESENT_FRAMES_IN_FLIGHT)
        .map(|_| {
            device.newTextureWithDescriptor(&descriptor).ok_or_else(|| {
                MetalError::new(
                    "newTextureWithDescriptor",
                    "presentation texture allocation failed",
                )
            })
        })
        .collect()
}
