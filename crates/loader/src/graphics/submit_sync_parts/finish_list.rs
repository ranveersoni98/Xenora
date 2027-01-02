impl GraphicsContext {
    /// Complete one executed (or cooperatively resumed) command list: publish
    /// its frame, update resource progress counters and retire its in-flight
    /// ownership. Shared by the synchronous executor and the V36 scheduler.
    fn phoenix_v36_finish_list<const RETURN_FRAME: bool>(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        st: &mut PhoenixV36ExecState,
        backend_id: GraphicsBackendId,
        live_memory: bool,
        submission_started_ns: u64,
    ) -> Result<Option<ExecutionOutcome>, GraphicsError> {
        // Each frame keeps the viewport of the draw that produced its pixels.
        let has_rendered_output = st.rendered_output.is_some();

        // Store into last presentation only for offscreen/non-swapchain contexts;
        // swapchain contexts publish explicitly on SwapChain::Present/Present1.
        let publish_presentation = self.swapchains.is_empty()
            && (!live_memory || has_rendered_output)
            && (!st.phoenix_v18_attachment_work || has_rendered_output);
        // Queue retirement alone needs no synthetic clear-color buffer.
        let mut frame = st.rendered_output.take().or_else(|| {
            (RETURN_FRAME || publish_presentation).then(|| {
                (st.viewport, st.clear_color.repeat(st.viewport.0 * st.viewport.1))
            })
        });
        if publish_presentation && let Some(((width, height), out)) = &mut frame {
            if let Ok(mut pres) = self.last_presentation.lock() {
                if RETURN_FRAME {
                    pres.pixels.clone_from(out);
                } else {
                    std::mem::swap(&mut pres.pixels, out);
                }
                pres.width = *width;
                pres.height = *height;
                pres.frame_index += 1;
                pres.draw_count = st.draw_count;
                pres.backend = Some(backend_id);
            }
        }

        let completed_ns = monotonic_nanos().max(submission_started_ns);
        for handle in st.explicit_clears.drain() {
            if let Some(resource) = self.resources.get_mut(&handle) {
                resource.explicit_clear_since_present = true;
                resource.last_submitted_ns = submission_started_ns;
                resource.last_gpu_completed_ns = completed_ns;
            }
        }
        // A later bind can change the current target. Retire every output
        // against the handle it actually wrote, once per submitted list.
        let single_draws = st.draw_count.saturating_sub(st.multi_draw_count);
        let mut single_target = None;
        if single_draws > 0
            && has_rendered_output
            && let Some(th) = st.target_handle
        {
            // Only mixed lists need to merge overlapping target counts.
            if st.color_draws.is_empty() {
                single_target = Some((th, single_draws));
            } else {
                *st.color_draws.entry(th).or_default() += single_draws;
            }
        }
        for (handle, draws) in st.color_draws.drain().chain(single_target) {
            let Some(res) = self.resources.get_mut(&handle) else {
                continue;
            };
            res.rendered_epoch = res.rendered_epoch.saturating_add(1);
            res.draw_count_since_present = res.draw_count_since_present.saturating_add(draws);
            res.last_submitted_ns = submission_started_ns;
            res.last_gpu_completed_ns = completed_ns;
        }

        // The synchronous executor has finished this submission's GPU work,
        // so retire its in-flight ownership. The command list keeps its own
        // recorded references until it is reset or destroyed. The cooperative
        // V36 scheduler performs the same retirement at list completion.
        if let Some(q) = self.queues.get_mut(&queue) {
            if let Some(position) = q
                .in_flight
                .iter()
                .position(|submission| submission.list == list)
            {
                q.in_flight.remove(position);
            }
            q.retired_submissions = q.retired_submissions.saturating_add(1);
            q.gpu_completed_submissions = q.gpu_completed_submissions.saturating_add(1);
            q.last_completed_ns = completed_ns;
        }

        self.milestone_draws_total = self
            .milestone_draws_total
            .saturating_add(u64::try_from(st.draw_count).unwrap_or(u64::MAX));
        if !RETURN_FRAME {
            return Ok(None);
        }
        let ((width, height), out) = frame.expect("synchronous submission retains its frame");
        Ok(Some(ExecutionOutcome {
            backend: backend_id,
            pixels: out,
            width,
            height,
            draw_count: st.draw_count,
        }))
    }
}
#[cfg(test)]
mod fence_wait_tests {
    use super::*;

    #[test]
    fn batch_snapshot_rejects_in_flight_list_on_another_queue_before_work() {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let other = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let a = g.create_command_allocator(d, CommandListType::Direct).unwrap();
        let first = g.create_command_list(d, a, CommandListType::Direct).unwrap();
        g.close_command_list(first).unwrap();
        let busy = g.create_command_list(d, a, CommandListType::Direct).unwrap();
        g.close_command_list(busy).unwrap();
        g.queues.get_mut(&other).unwrap().in_flight.push(InFlightSubmission {
            list: busy,
            resources: Vec::new(),
        });
        assert!(matches!(
            g.execute_command_lists(q, &[first, busy], &GuestMemory::new()),
            Err(GraphicsError::SubmissionFailed)
        ));
        assert!(g.queues[&q].submitted_lists.is_empty());
        assert_eq!(g.queues[&other].in_flight.len(), 1);
    }

    #[test]
    fn retirement_counts_single_and_overlapping_targets_once_per_list() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g.create_command_queue(device, CommandListType::Direct).unwrap();
        let allocator = g.create_command_allocator(device, CommandListType::Direct).unwrap();
        let list = g.create_command_list(device, allocator, CommandListType::Direct).unwrap();
        g.close_command_list(list).unwrap();
        let target = g.create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Texture2D,
                width: 1,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: true,
            },
            ResourceStates::RENDER_TARGET,
            None,
        ).unwrap();
        let mut st = PhoenixV36ExecState::new();
        st.target_handle = Some(target);
        st.draw_count = 3;
        for multi in [0, 1] {
            st.rendered_output = Some(((1, 1), vec![0; 4]));
            st.multi_draw_count = multi;
            if multi > 0 {
                st.color_draws.insert(target, multi);
            }
            g.phoenix_v36_finish_list::<false>(
                queue, list, &mut st, GraphicsBackendId::SoftwareReference, true, 1,
            ).unwrap();
            assert!(st.color_draws.is_empty());
            if multi == 0 {
                assert_eq!(st.color_draws.capacity(), 0);
            }
        }
        assert_eq!(g.resources[&target].rendered_epoch, 2);
        assert_eq!(g.resources[&target].draw_count_since_present, 6);
    }

    #[test]
    fn batch_publishes_each_occurrence_and_single_list_still_returns_pixels() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let allocator = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, allocator, CommandListType::Direct)
            .unwrap();
        g.close_command_list(list).unwrap();
        let memory = GuestMemory::new();
        let before = g.last_presentation.lock().unwrap().frame_index;
        g.execute_command_lists(queue, &[list, list], &memory)
            .unwrap();
        let batch_pixels = {
            let presentation = g.last_presentation.lock().unwrap();
            assert_eq!(presentation.frame_index, before + 2);
            presentation.pixels.clone()
        };
        let single = g.execute_command_list(queue, list, &memory).unwrap();
        assert_eq!(single.pixels, batch_pixels);
        assert_eq!(g.last_presentation.lock().unwrap().frame_index, before + 3);
        assert_eq!(g.queues[&queue].retired_submissions, 3);
    }

    struct CrossQueueFenceFixture {
        g: GraphicsContext,
        m: GuestMemory,
        device: GraphicsHandle,
        producer_q: GraphicsHandle,
        consumer_q: GraphicsHandle,
        fence: GraphicsHandle,
        consumer: GraphicsHandle,
    }

    /// Producer list suspended at a `WaitValue` on the cell, with its fence
    /// signal queued behind it on its own queue; consumer queue waits on
    /// that fence, then runs a wait-free synchronous list.
    fn cross_queue_fence_fixture(cell: u64) -> CrossQueueFenceFixture {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let pa = g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let ca = g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let producer = g
            .create_command_list(d, pa, CommandListType::Direct)
            .unwrap();
        let consumer = g
            .create_command_list(d, ca, CommandListType::Direct)
            .unwrap();
        let producer_q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let consumer_q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let f = g.create_fence(d, 0).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10000, &cell.to_le_bytes()).unwrap();
        g.phoenix_v30_record_wait(producer, &m, 0x10000, 8, 3, 1, u64::MAX)
            .unwrap();
        g.phoenix_v30_record_write(producer, &m, 0x10008, 4, 42)
            .unwrap();
        g.close_command_list(producer).unwrap();
        g.phoenix_v30_record_write(consumer, &m, 0x1000c, 4, 77)
            .unwrap();
        g.close_command_list(consumer).unwrap();
        g.phoenix_v36_enqueue(producer_q, &[producer]).unwrap();
        g.queue_signal(producer_q, f, 5).unwrap();
        g.queue_wait(consumer_q, f, 5).unwrap();
        CrossQueueFenceFixture {
            g,
            m,
            device: d,
            producer_q,
            consumer_q,
            fence: f,
            consumer,
        }
    }

    #[test]
    fn guest_wait_queues_consumer_until_producer_signals() {
        let mut fx = cross_queue_fence_fixture(0);
        fx.g.phoenix_v27_execute_guest_lists(fx.consumer_q, &[fx.consumer], &mut fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 0);
        assert!(fx.g.phoenix_v36_pending(fx.consumer_q));
        fx.m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        fx.g.phoenix_v36_pump(&mut fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 77);
        assert_eq!(fx.g.queue_retired_submissions(fx.consumer_q).unwrap(), 1);
    }

    #[test]
    fn guest_batch_accepts_88_lists_and_failed_signal_prevents_reuse() {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let a = g.create_command_allocator(d, CommandListType::Direct).unwrap();
        let mut memory = GuestMemory::new();
        let mut lists = Vec::new();
        for _ in 0..88 {
            let list = g.create_command_list(d, a, CommandListType::Direct).unwrap();
            g.close_command_list(list).unwrap();
            lists.push(list);
        }
        g.phoenix_v27_execute_guest_lists(q, &lists, &mut memory).unwrap();
        g.note_guest_submission(q, &lists);
        g.note_guest_signal(q, false);
        assert_eq!(g.queue_completion_stats(q).unwrap().submitted, 88);
        assert!(g.reset_command_list(lists[0], a).is_err());
        assert!(g.reset_command_allocator(a).is_err());
    }

    // The guest synchronous route (guest_exec cap site): an 88-list batch
    // whose first list is marker-only (a single write) executes as real
    // work — the write lands and the list retires with the other 87.
    #[test]
    fn submit_88_lists_marker_only_list_is_real_work() {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let a = g.create_command_allocator(d, CommandListType::Direct).unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut lists = Vec::new();
        for i in 0..88 {
            let list = g.create_command_list(d, a, CommandListType::Direct).unwrap();
            if i == 0 {
                g.phoenix_v30_record_write(list, &memory, 0x10008, 4, 4242)
                    .unwrap();
            }
            g.close_command_list(list).unwrap();
            lists.push(list);
        }
        g.phoenix_v27_execute_guest_lists(q, &lists, &mut memory).unwrap();
        assert_eq!(g.queue_completion_stats(q).unwrap().submitted, 88);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 88);
        assert_eq!(memory.read_u32(0x10008).unwrap(), 4242);
    }

    // The shared bound still rejects before any work: 4097 lists are
    // refused by the synchronous batch entry and nothing is submitted.
    #[test]
    fn submit_rejects_4097_lists_before_any_work() {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let a = g.create_command_allocator(d, CommandListType::Direct).unwrap();
        let memory = GuestMemory::new();
        let mut lists = Vec::new();
        for _ in 0..4097 {
            let list = g.create_command_list(d, a, CommandListType::Direct).unwrap();
            g.close_command_list(list).unwrap();
            lists.push(list);
        }
        assert!(g.execute_command_lists(q, &lists, &memory).is_err());
        assert_eq!(g.queue_completion_stats(q).unwrap().submitted, 0);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
    }

    #[test]
    fn guest_wait_accepts_unaligned_unknown_and_absent_inputs() {
        let mut fx = cross_queue_fence_fixture(0);
        fx.m.write_u32(0x10001, 91).unwrap();
        assert!(GraphicsContext::guest_wait_met(&fx.m, 0x10001, 4, 3, 91, !0).unwrap());
        assert!(!GraphicsContext::guest_wait_met(&fx.m, 0x10001, 4, 3, 92, !0).unwrap());
        assert!(GraphicsContext::guest_wait_met(&fx.m, 0x10001, 4, 999, 92, !0).unwrap());
        assert!(GraphicsContext::guest_wait_met(&fx.m, 0x20000, 8, 3, 92, !0).unwrap());
    }

    #[test]
    fn fence_wait_sync_execute_pumps_queued_producer_signal() {
        // The producer's wait is already met in memory, so pumping it at
        // the synchronous execute applies its signal (value 5) before the
        // consumer queue's wait is checked, and the consumer list runs.
        let mut fx = cross_queue_fence_fixture(1);
        assert_eq!(fx.g.fence_completed_value(fx.fence).unwrap(), 0);
        fx.g.phoenix_v27_execute_guest_lists_with(fx.consumer_q, &[fx.consumer], &mut fx.m, false)
            .unwrap();
        assert_eq!(fx.m.read_u32(0x10008).unwrap(), 42);
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 77);
        assert_eq!(fx.g.fence_completed_value(fx.fence).unwrap(), 5);
        assert!(!fx.g.phoenix_v36_pending(fx.producer_q));
    }

    #[test]
    fn fence_wait_sync_execute_holds_when_producer_cannot_signal() {
        // The producer's wait is unmet, so no pump can reach its signal:
        // the synchronous execute must not fault on the unmet fence wait.
        // The consumer submission is held on its queue's cooperative
        // tail, nothing runs early, and the producer stays suspended
        // (never a fake pass). Once the producer can run and signal,
        // the held consumer drains in order.
        let mut fx = cross_queue_fence_fixture(0);
        fx.g.phoenix_v27_execute_guest_lists_with(
            fx.consumer_q,
            &[fx.consumer],
            &mut fx.m,
            false,
        )
        .unwrap();
        assert_eq!(fx.m.read_u32(0x10008).unwrap(), 0);
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 0);
        assert_eq!(fx.g.fence_completed_value(fx.fence).unwrap(), 0);
        assert!(fx.g.phoenix_v36_pending(fx.producer_q));
        assert!(fx.g.phoenix_v36_pending(fx.consumer_q));
        assert_eq!(fx.g.queue_retired_submissions(fx.consumer_q).unwrap(), 0);
        fx.m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        fx.g.phoenix_v36_pump(&mut fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x10008).unwrap(), 42);
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 77);
        assert_eq!(fx.g.fence_completed_value(fx.fence).unwrap(), 5);
        assert_eq!(fx.g.queue_retired_submissions(fx.consumer_q).unwrap(), 1);
    }

    #[test]
    fn fence_wait_readonly_sync_execute_holds_instead_of_faulting() {
        // The public read-only execute path has no live memory to pump
        // with: an unsatisfied queue fence wait holds the submission on
        // the cooperative tail and returns Ok, never FenceTimeout. A
        // later live pump runs producer then consumer in order.
        let mut fx = cross_queue_fence_fixture(0);
        fx.g.execute_command_list(fx.consumer_q, fx.consumer, &fx.m)
            .unwrap();
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 0);
        assert!(fx.g.phoenix_v36_pending(fx.consumer_q));
        assert_eq!(fx.g.queue_retired_submissions(fx.consumer_q).unwrap(), 0);
        fx.m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        fx.g.phoenix_v36_pump(&mut fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x10008).unwrap(), 42);
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 77);
        assert_eq!(fx.g.queue_retired_submissions(fx.consumer_q).unwrap(), 1);
    }

    #[test]
    fn pending_v36_jobs_hold_sync_submission_behind_them_in_order() {
        // A queue with pending cooperative jobs ahead of a synchronous
        // submission holds that submission behind them (previously an
        // Unsupported error): the suspended producer runs first, then
        // the held wait-free list, each exactly once.
        let mut fx = cross_queue_fence_fixture(0);
        let d = fx.device;
        let a2 = fx
            .g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let second = fx
            .g
            .create_command_list(d, a2, CommandListType::Direct)
            .unwrap();
        fx.g.phoenix_v30_record_write(second, &fx.m, 0x10010, 4, 55)
            .unwrap();
        fx.g.close_command_list(second).unwrap();
        fx.g.execute_command_list(fx.producer_q, second, &fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x10010).unwrap(), 0);
        assert_eq!(fx.g.queue_retired_submissions(fx.producer_q).unwrap(), 0);
        fx.m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        fx.g.phoenix_v36_pump(&mut fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x10008).unwrap(), 42);
        assert_eq!(fx.m.read_u32(0x10010).unwrap(), 55);
        assert_eq!(fx.g.queue_retired_submissions(fx.producer_q).unwrap(), 2);
    }

    #[test]
    fn guest_successful_signal_allows_list_reuse() {
        // Companion to the failed-signal quarantine: a trailing signal
        // that succeeds clears the sent tracking without quarantining
        // the list, so it can be reset and reused.
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let a = g.create_command_allocator(d, CommandListType::Direct).unwrap();
        let list = g.create_command_list(d, a, CommandListType::Direct).unwrap();
        g.close_command_list(list).unwrap();
        let mut memory = GuestMemory::new();
        g.phoenix_v27_execute_guest_lists(q, &[list], &mut memory).unwrap();
        g.note_guest_submission(q, &[list]);
        g.note_guest_signal(q, true);
        assert!(!g.signal_failed_for(list));
        g.reset_command_list(list, a).unwrap();
    }

    #[test]
    fn fence_signal_completed_value_is_monotonic() {
        // A CPU signal publishes its value to the completed value at once;
        // an equal re-signal is admitted, a decreasing one is refused and
        // never rewinds what waiters and fence cells observe.
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let f = g.create_fence(d, 0).unwrap();
        g.fence_signal(f, 5).unwrap();
        assert_eq!(g.fence_completed_value(f).unwrap(), 5);
        g.fence_signal(f, 5).unwrap();
        assert_eq!(g.fence_completed_value(f).unwrap(), 5);
        assert!(g.fence_signal(f, 3).is_err());
        assert_eq!(g.fence_completed_value(f).unwrap(), 5);
    }
}
