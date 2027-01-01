// Compare full blocks without branching on every covered pixel. Keep the
// scalar tail so no bytes beyond the scissor or the mask are examined.
fn coverage_is_full(mask: &[bool]) -> bool {
    let (blocks, tail) = mask.as_chunks::<64>();
    blocks.iter().all(|block| *block == [true; 64]) && tail.iter().all(|&b| b)
}

impl GraphicsContext {
    /// Compose one completed backend draw into the executing list's frame and
    /// the bound render target. Extracted from the historical `commit_draw!`
    /// macro; behavior is unchanged.
    #[allow(clippy::too_many_arguments)]
    fn phoenix_v36_commit_draw(
        resources: &mut HashMap<GraphicsHandle, GraphicsResource>,
        viewport: (usize, usize),
        scissor: Option<(i32, i32, i32, i32)>,
        clear_color: [u8; 4],
        target_handle: Option<GraphicsHandle>,
        rendered_output: &mut Option<((usize, usize), Vec<u8>)>,
        pending_clear: &mut bool,
        pixels: &[u8],
        coverage: &[bool],
    ) -> Result<(), GraphicsError> {
        Self::phoenix_v36_commit_draw_inner(
            resources,
            viewport,
            scissor,
            clear_color,
            target_handle,
            rendered_output,
            pending_clear,
            std::borrow::Cow::Borrowed(pixels),
            Some(coverage),
        )
    }

    /// `phoenix_v36_commit_draw` for backend draws that covered the whole
    /// viewport. Taking no mask spares the caller a viewport-sized
    /// all-true `Vec<bool>` per draw; coverage is conceptually all-true,
    /// so extent validation and the scissor filter are unchanged.
    #[allow(clippy::too_many_arguments)]
    fn phoenix_v36_commit_draw_full(
        resources: &mut HashMap<GraphicsHandle, GraphicsResource>,
        viewport: (usize, usize),
        scissor: Option<(i32, i32, i32, i32)>,
        clear_color: [u8; 4],
        target_handle: Option<GraphicsHandle>,
        rendered_output: &mut Option<((usize, usize), Vec<u8>)>,
        pending_clear: &mut bool,
        pixels: Vec<u8>,
    ) -> Result<(), GraphicsError> {
        Self::phoenix_v36_commit_draw_inner(
            resources,
            viewport,
            scissor,
            clear_color,
            target_handle,
            rendered_output,
            pending_clear,
            std::borrow::Cow::Owned(pixels),
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn phoenix_v36_commit_draw_inner(
        resources: &mut HashMap<GraphicsHandle, GraphicsResource>,
        viewport: (usize, usize),
        scissor: Option<(i32, i32, i32, i32)>,
        clear_color: [u8; 4],
        target_handle: Option<GraphicsHandle>,
        rendered_output: &mut Option<((usize, usize), Vec<u8>)>,
        pending_clear: &mut bool,
        pixels: std::borrow::Cow<'_, [u8]>,
        coverage: Option<&[bool]>,
    ) -> Result<(), GraphicsError> {
        let total = viewport
            .0
            .checked_mul(viewport.1)
            .and_then(|count| count.checked_mul(4))
            .ok_or(GraphicsError::InvalidViewport)?;
        if pixels.len() < total || coverage.is_some_and(|c| c.len() != viewport.0 * viewport.1) {
            return Err(GraphicsError::BackendError(
                "backend returned a frame with the wrong extent".to_string(),
            ));
        }
        // Capped commit-source trace: the `pixels` argument is the only
        // byte source this commit copies from (the fast path copies it
        // into the reused frame buffer, the slow path blends covered
        // texels from it) — there is no token or prior-frame re-read.
        // Hashing it (and the shadow after writeback, below) on the
        // first eight targeted commits and every 120th thereafter
        // proves that seam per draw instead of inferring it from the
        // next present's sampled hash. Steady-state commits pay one
        // atomic increment when a target is bound, nothing more.
        static COMMIT_SOURCE_TRACE_SEQ: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let commit_trace_n = target_handle.map(|_| {
            COMMIT_SOURCE_TRACE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
        });
        let commit_trace = commit_trace_n.is_some_and(|n| n <= 8 || n % 120 == 0);
        let traced_coverage = commit_trace.then(|| coverage.is_none_or(coverage_is_full));
        if commit_trace {
            let (hash, varied, nonblack) = present_plane_content_stats(&pixels[..total]);
            eprintln!(
                "[PHOENIX-COMMIT-SOURCE] seq={} target={:?} hash={hash:016x} varied={varied} nonblack_texels={nonblack} first_texel={:?} pending_clear={} scissor={:?} coverage_all={} source=pixels-arg",
                commit_trace_n.unwrap_or(0),
                target_handle,
                pixels.get(..4),
                *pending_clear,
                scissor,
                traced_coverage.unwrap(),
            );
        }
        let mut target = target_handle.and_then(|handle| resources.get_mut(&handle));
        let target_extent = target.as_ref().and_then(|resource| {
            let width = resource.desc.width as usize;
            let height = resource.desc.height as usize;
            (resource.texture_format == Some(TextureFormat::Rgba8Unorm)
                && width != 0
                && height != 0)
                .then_some((width, height))
        });
        let target_width = target_extent.map(|(width, _)| width);
        // Fast path: when the effective scissor admits the whole viewport
        // and every texel is covered, the seeded frame contents are dead
        // — every texel is overwritten by `pixels` — so skip the seed
        // copy/fill and the per-texel loop. A pending clear with a live
        // target must keep the seed only when texels outside the
        // writeback intersection still have to become the clear color:
        // when the viewport extent equals the target extent there are
        // no such texels (the scissor admits the whole viewport and
        // coverage is all/none), so the fast path is safe there too.
        let scissor_covers_viewport = match scissor {
            None => true,
            Some((left, top, right, bottom)) => {
                left <= 0
                    && top <= 0
                    && i64::from(right) >= viewport.0 as i64
                    && i64::from(bottom) >= viewport.1 as i64
            }
        };
        let all_covered = scissor_covers_viewport
            && (!*pending_clear || target.is_none() || target_extent == Some(viewport))
            && traced_coverage.unwrap_or_else(|| coverage.is_none_or(coverage_is_full));
        if all_covered {
            // Native draws return an owned framebuffer. Move it into the
            // result instead of copying a full 4K frame before writeback.
            // Masked draws borrow their pixels, so reuse the previous frame.
            let frame = match pixels {
                std::borrow::Cow::Owned(mut frame) => {
                    frame.truncate(total);
                    frame
                }
                std::borrow::Cow::Borrowed(bytes) => match rendered_output.take() {
                    Some((_, mut frame)) if frame.capacity() >= total => {
                        frame.clear();
                        frame.extend_from_slice(&bytes[..total]);
                        frame
                    }
                    _ => bytes[..total].to_vec(),
                },
            };
            *pending_clear = false;
            if let Some(resource) = target {
                if let Some(width) = target_width {
                    if width == viewport.0 && resource.shadow_len == total as u64 {
                        // Repeated full-plane draws can leave the shadow
                        // identical. Compare every byte, including alpha;
                        // a dropped shadow also fails the length check.
                        let changed = resource.data != frame;
                        if commit_trace {
                            // Compare the CPU shadow before writeback. It may
                            // differ from the attachment loaded by the backend.
                            let prior = if resource.data.len() != total {
                                "unavailable"
                            } else if changed {
                                "different"
                            } else {
                                "identical"
                            };
                            eprintln!(
                                "[PHOENIX-COMMIT-PRIOR] seq={} target={target_handle:?} base={:x?} viewport={viewport:?} extent={target_extent:?} shadow_bytes={} source_vs_shadow={}",
                                commit_trace_n.unwrap_or(0),
                                resource.guest_backing_addr,
                                resource.data.len(),
                                prior,
                            );
                        }
                        if changed {
                            resource.data.clone_from(&frame);
                        }
                    } else {
                        resource.materialize_shadow();
                        if width == viewport.0 && resource.data.len() >= total {
                            resource.data[..total].copy_from_slice(&frame[..total]);
                        } else {
                            Self::copy_rgba_rows(&frame, viewport.0, &mut resource.data, width);
                        }
                    }
                } else if resource.data.len() >= total {
                    resource.data[..total].copy_from_slice(&frame);
                }
                if commit_trace {
                    let written = total.min(resource.data.len());
                    let (hash, varied, nonblack) =
                        present_plane_content_stats(&resource.data[..written]);
                    eprintln!(
                        "[PHOENIX-COMMIT-WRITEBACK] seq={} target={:?} hash={hash:016x} varied={varied} nonblack_texels={nonblack} first_texel={:?} data_len={} shadow_len={} bytes_hashed={written} path=fast",
                        commit_trace_n.unwrap_or(0),
                        target_handle,
                        resource.data.get(..4),
                        resource.data.len(),
                        resource.shadow_len,
                    );
                }
            }
            *rendered_output = Some((viewport, frame));
            return Ok(());
        }
        let mut frame = match rendered_output.take() {
            Some((extent, frame)) if !*pending_clear && extent == viewport => frame,
            // Salvage the discarded frame allocation instead of dropping it
            // and allocating a fresh full-frame clear buffer: refill it with
            // the clear color, byte-identical to `clear_color.repeat(total)`.
            Some((_, mut frame)) if frame.capacity() >= total => {
                frame.resize(total, 0);
                for texel in frame.chunks_exact_mut(4) {
                    texel.copy_from_slice(&clear_color);
                }
                frame
            }
            _ => clear_color.repeat(viewport.0 * viewport.1),
        };
        if let Some(resource) = &mut target {
            if let Some(width) = target_width {
                // Dropped-shadow re-materialization as in the fast-path
                // writeback: the seed read/fill below must see the
                // plane's logical previous contents (zero-fill).
                if resource.data.len() as u64 != resource.shadow_len {
                    resource.materialize_shadow();
                }
                if *pending_clear {
                    for texel in resource.data.chunks_exact_mut(4) {
                        texel.copy_from_slice(&clear_color);
                    }
                } else if width == viewport.0 && resource.data.len() >= total {
                    frame[..total].copy_from_slice(&resource.data[..total]);
                } else {
                    Self::copy_rgba_rows(&resource.data, width, &mut frame, viewport.0);
                }
            } else if !*pending_clear && resource.data.len() >= total {
                frame.copy_from_slice(&resource.data[..total]);
            }
        }
        *pending_clear = false;
        // Row-range form of the historical per-texel walk: intersect the
        // scissor with each viewport row, then copy each contiguous
        // covered run within that intersection in one `copy_from_slice`.
        // The same texels are selected (covered and in-scissor, when the
        // list set a scissor); seed texels outside a run stay untouched.
        for y in 0..viewport.1 {
            let (mut x_start, mut x_end) = (0usize, viewport.0);
            if let Some((left, top, right, bottom)) = scissor {
                let y = y as i64;
                if y < i64::from(top) || y >= i64::from(bottom) {
                    continue;
                }
                x_start = i64::from(left).clamp(0, viewport.0 as i64) as usize;
                x_end = i64::from(right).clamp(0, viewport.0 as i64) as usize;
                if x_start >= x_end {
                    continue;
                }
            }
            let row_offset = y * viewport.0 * 4;
            match coverage {
                None => {
                    let start = row_offset + x_start * 4;
                    let end = row_offset + x_end * 4;
                    frame[start..end].copy_from_slice(&pixels[start..end]);
                }
                Some(covered) => {
                    let row = y * viewport.0;
                    let mask = &covered[row + x_start..row + x_end];
                    if mask.len() >= 64 && coverage_is_full(mask) {
                        let start = row_offset + x_start * 4;
                        let end = row_offset + x_end * 4;
                        frame[start..end].copy_from_slice(&pixels[start..end]);
                        continue;
                    }
                    let mut run_start: Option<usize> = None;
                    for x in x_start..=x_end {
                        let is_covered = x < x_end && covered[y * viewport.0 + x];
                        match (run_start, is_covered) {
                            (None, true) => run_start = Some(x),
                            (Some(start), false) => {
                                let byte_start = row_offset + start * 4;
                                let byte_end = row_offset + x * 4;
                                frame[byte_start..byte_end]
                                    .copy_from_slice(&pixels[byte_start..byte_end]);
                                run_start = None;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if let Some(resource) = target {
            if let Some(width) = target_width {
                // As at the fast-path writeback (no-op when the seed
                // site above already re-materialized).
                if resource.data.len() as u64 != resource.shadow_len {
                    resource.materialize_shadow();
                }
                if width == viewport.0 && resource.data.len() >= total {
                    resource.data[..total].copy_from_slice(&frame[..total]);
                } else {
                    Self::copy_rgba_rows(&frame, viewport.0, &mut resource.data, width);
                }
            } else if resource.data.len() >= total {
                resource.data[..total].copy_from_slice(&frame);
            }
            if commit_trace {
                let written = total.min(resource.data.len());
                let (hash, varied, nonblack) =
                    present_plane_content_stats(&resource.data[..written]);
                eprintln!(
                    "[PHOENIX-COMMIT-WRITEBACK] seq={} target={:?} hash={hash:016x} varied={varied} nonblack_texels={nonblack} first_texel={:?} data_len={} shadow_len={} bytes_hashed={written} path=slow",
                    commit_trace_n.unwrap_or(0),
                    target_handle,
                    resource.data.get(..4),
                    resource.data.len(),
                    resource.shadow_len,
                );
            }
        }
        *rendered_output = Some((viewport, frame));
        Ok(())
    }
}
#[cfg(test)]
mod draw_commit_dropped_shadow_tests {
    use super::*;

    #[test]
    fn commit_draw_mask_checks_each_lane_and_clipped_rows() {
        for len in [0, 1, 63, 64, 65, 127, 128, 129, 257] {
            let mut mask = vec![true; len];
            assert!(coverage_is_full(&mask));
            for i in 0..len {
                mask[i] = false;
                assert!(!coverage_is_full(&mask));
                mask[i] = true;
            }
        }
        let mut mask = vec![true; 260];
        mask[130 + 64] = false;
        mask[130 + 128] = false;
        let mut output = Some(((130, 2), vec![3; 1040]));
        GraphicsContext::phoenix_v36_commit_draw(
            &mut HashMap::new(), (130, 2), Some((1, 0, 129, 2)), [0; 4], None,
            &mut output, &mut false, &[7; 1040], &mask,
        ).unwrap();
        for (i, pixel) in output.unwrap().1.chunks_exact(4).enumerate() {
            let painted = (1..129).contains(&(i % 130)) && mask[i];
            assert_eq!(pixel, &[if painted { 7 } else { 3 }; 4]);
        }
    }

    #[test]
    fn commit_draw_full_moves_pixels_only_for_unclipped_output() {
        let mut resources = HashMap::new();
        let mut output = None;
        let mut clear = false;
        let pixels = vec![1, 2, 3, 4, 5, 6, 7, 8];
        let source = pixels.as_ptr();
        GraphicsContext::phoenix_v36_commit_draw_full(
            &mut resources,
            (2, 1),
            None,
            [0; 4],
            None,
            &mut output,
            &mut clear,
            pixels,
        )
        .unwrap();
        assert_eq!(output.as_ref().unwrap().1.as_ptr(), source);
        GraphicsContext::phoenix_v36_commit_draw_full(
            &mut resources,
            (2, 1),
            Some((1, 0, 2, 1)),
            [0; 4],
            None,
            &mut output,
            &mut clear,
            vec![9; 8],
        )
        .unwrap();
        assert_eq!(output.unwrap().1, [1, 2, 3, 4, 9, 9, 9, 9]);
    }

    /// Draw-commit writeback into a bind-dropped shadow (CLXVI display
    /// plane shape): `data` cleared at bind with `shadow_len` retained,
    /// as in wr105 handle 1037 scaled down to 2x2.
    #[test]
    fn commit_draw_materializes_dropped_shadow_before_writeback() {
        // Hand-derived 2x2 RGBA8 frame: red, green / blue, white.
        const QUAD: [u8; 16] = [
            255, 0, 0, 255, //
            0, 255, 0, 255, //
            0, 0, 255, 255, //
            255, 255, 255, 255,
        ];
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let handle = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 2,
                    height: 2,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::UNORDERED_ACCESS,
                None,
            )
            .unwrap();
        g.clxvi_bind_guest_backing(handle, 0x10000).unwrap();
        {
            let r = &g.resources[&handle];
            assert_eq!(r.shadow_len, 16);
            assert!(r.data.is_empty(), "bind drops the shadow");
            assert_eq!(r.dxgi_format, 28);
        }
        let mut rendered_output = None;
        let mut pending_clear = false;
        GraphicsContext::phoenix_v36_commit_draw(
            &mut g.resources,
            (2, 2),
            None,
            [0, 0, 0, 0],
            Some(handle),
            &mut rendered_output,
            &mut pending_clear,
            &QUAD,
            &[true; 4],
        )
        .unwrap();
        // The commit itself re-materialized the shadow and landed the
        // frame there; no present-time recovery is needed afterwards.
        {
            let r = &g.resources[&handle];
            assert_eq!(r.data.len() as u64, r.shadow_len);
            assert_eq!(r.data.as_slice(), QUAD.as_slice());
        }
        assert_eq!(rendered_output, Some(((2, 2), QUAD.to_vec())));
        // `phoenix_v36_finish_list` stamps these fields at list
        // completion; set them as it would, then present: the shadow
        // path must deliver the committed bytes and advance
        // `presented_epoch` as before.
        {
            let r = g.resources.get_mut(&handle).unwrap();
            r.rendered_epoch = 1;
            r.draw_count_since_present = 1;
            r.last_submitted_ns = 1;
            r.last_gpu_completed_ns = 1;
        }
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = std::sync::Arc::clone(&seen);
        g.set_native_presenter(move |pixels, width, height, sequence| {
            captured
                .lock()
                .unwrap()
                .push((pixels.to_vec(), width, height, sequence));
            Ok(())
        });
        let planes = [PresentPlane {
            guest_index: 0,
            token: 2,
            count: 1,
            resources_null: false,
            resource: handle,
            colour_space: 0,
        }];
        g.present_display_planes(queue, &planes).unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![(QUAD.to_vec(), 2, 2, 1)]);
        assert_eq!(g.resources[&handle].presented_epoch, 1);
        assert_eq!(g.resources[&handle].data.as_slice(), QUAD.as_slice());

        // Repeated transparent frames still reach the observer. A change
        // in only the last alpha byte must replace the previous shadow.
        for epoch in 2..=4 {
            let mut pixels = vec![0; 16];
            if epoch == 4 {
                pixels[15] = 255;
            }
            GraphicsContext::phoenix_v36_commit_draw_full(
                &mut g.resources,
                (2, 2),
                None,
                [0; 4],
                Some(handle),
                &mut rendered_output,
                &mut pending_clear,
                pixels.clone(),
            )
            .unwrap();
            assert_eq!(rendered_output.as_ref().unwrap().1, pixels);
            let r = g.resources.get_mut(&handle).unwrap();
            assert_eq!(r.data, pixels);
            r.rendered_epoch = epoch;
            r.draw_count_since_present = 1;
            g.present_display_planes(queue, &planes).unwrap();
            assert_eq!(g.resources[&handle].presented_epoch, epoch);
            let frames = seen.lock().unwrap();
            assert_eq!(frames.len(), epoch as usize);
            assert_eq!(frames.last(), Some(&(pixels, 2, 2, epoch)));
        }
    }

    /// Slow path (scissor admits only the top-left texel): the seed
    /// read must see the dropped plane's logical previous contents
    /// (zero-fill), so uncovered texels stay zero rather than taking
    /// the clear colour, and the writeback still lands full-length.
    #[test]
    fn commit_draw_scissored_materializes_dropped_shadow_seed() {
        const QUAD: [u8; 16] = [
            255, 0, 0, 255, //
            0, 255, 0, 255, //
            0, 0, 255, 255, //
            255, 255, 255, 255,
        ];
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let handle = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 2,
                    height: 2,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::UNORDERED_ACCESS,
                None,
            )
            .unwrap();
        g.clxvi_bind_guest_backing(handle, 0x10000).unwrap();
        assert!(g.resources[&handle].data.is_empty());
        let mut rendered_output = None;
        let mut pending_clear = false;
        GraphicsContext::phoenix_v36_commit_draw(
            &mut g.resources,
            (2, 2),
            Some((0, 0, 1, 1)),
            [9, 9, 9, 9],
            Some(handle),
            &mut rendered_output,
            &mut pending_clear,
            &QUAD,
            &[true; 4],
        )
        .unwrap();
        let r = &g.resources[&handle];
        assert_eq!(r.data.len() as u64, r.shadow_len);
        // Only (0,0) is inside the scissor; the rest keep the plane's
        // previous (zero) contents.
        assert_eq!(
            r.data.as_slice(),
            [255, 0, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0].as_slice()
        );
    }
}
