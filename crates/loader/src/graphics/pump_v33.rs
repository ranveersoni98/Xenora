impl GraphicsContext {
    /// Live COM path. Preserve original read-only APIs for authored fixtures;
    /// only this path can publish linear buffer writes to guest memory.
    // No GPU work or frame is invented for a memory-only list.
    // Virtual timestamp domain: exactly the clock used by the existing
    // QueueGetClockCalibration / 100 MHz QueueGetTimestampFrequency. It is
    // sampled at execution, NOT recording. Not a native GPU cycle counter.
    pub(crate) fn phoenix_v33b_record_timestamp(&mut self,list:GraphicsHandle,memory:&GuestMemory,address:u64)->Result<(),GraphicsError>{
        if address==0||address%8!=0||address.checked_add(8).is_none(){return Err(GraphicsError::InvalidDescriptor);}
        memory.check_write(address,8)?;
        self.recording_list(list)?.commands.push(GraphicsCommand::PhoenixV33bTimestamp{address});Ok(())
    }

    fn phoenix_v33_memory_only(&self, list: GraphicsHandle) -> bool {
        self.command_lists.get(&list).is_some_and(|l| !l.commands.is_empty() &&
            l.commands.iter().all(|c| matches!(c, GraphicsCommand::PhoenixV30WaitValue{..} | GraphicsCommand::PhoenixV30WriteValue{..} | GraphicsCommand::PhoenixV33bTimestamp{..})))
    }

    pub(crate) fn phoenix_v33_pending(&self, queue: GraphicsHandle) -> bool {
        self.queues.get(&queue).is_some_and(|q| !q.phoenix_v33_jobs.is_empty())
    }

    fn phoenix_v33_enqueue(&mut self, queue: GraphicsHandle, lists: &[GraphicsHandle]) -> Result<(),GraphicsError> {
        if lists.len()>64 || self.frame.pending_on(queue) { return Err(GraphicsError::ResourceLifetimeViolation); }
        let q=self.queues.get(&queue).ok_or(GraphicsError::InvalidQueueHandle)?;
        if q.phoenix_v33_failed || q.in_flight.iter().any(|s| !q.phoenix_v33_jobs.iter().any(|j|matches!(j,PhoenixV33Job::List{list,..} if *list==s.list))) { return Err(GraphicsError::SubmissionFailed); }
        if q.phoenix_v33_jobs.len().saturating_add(lists.len())>4096 { return Err(GraphicsError::FenceLimitExceeded); }
        for (i,&list) in lists.iter().enumerate() {
            self.preflight_command_submission(queue,list)?;
            if lists[..i].contains(&list) || !self.phoenix_v33_memory_only(list) {
                return Err(GraphicsError::Unsupported("V33 only schedules distinct memory-only lists"));
            }
        }
        let q=self.queues.get_mut(&queue).unwrap();
        for &list in lists {
            q.submitted_lists.push(list);
            q.in_flight.push(InFlightSubmission{list,resources:Vec::new()});
            q.submitted_submissions=q.submitted_submissions.saturating_add(1);
            q.phoenix_v33_jobs.push_back(PhoenixV33Job::List{list,next:0});
        }
        Ok(())
    }

    // A single cooperative step per queue per pass; the cursor only advances
    // after a successful operation. A blocked wait never replays its prefix.
    fn phoenix_v33_step(&mut self, queue:GraphicsHandle, memory:&mut GuestMemory, fence_cells:&[(GraphicsHandle,u64)]) -> Result<bool,GraphicsError> {
        let q=self.queues.get(&queue).ok_or(GraphicsError::InvalidQueueHandle)?;
        if q.phoenix_v33_failed { return Err(GraphicsError::SubmissionFailed); }
        let Some(job)=q.phoenix_v33_jobs.front().copied() else {return Ok(false);};
        match self.apply_queue_waits(queue,self.backend_id) {
            Ok(())=>{}, Err(GraphicsError::FenceTimeout{..})=>return Ok(false), Err(e)=>return Err(e),
        }
        match job {
            PhoenixV33Job::List{list,next} => {
                let l=self.command_lists.get(&list).ok_or(GraphicsError::InvalidCommandListHandle)?;
                let len=l.commands.len();
                let cmd=l.commands.get(next).ok_or(GraphicsError::SubmissionFailed)?.clone();
                match cmd {
                    GraphicsCommand::PhoenixV30WaitValue{address,width,comparison,value,mask} => {
                        let observed=match width {4=>u64::from(memory.read_u32(address)?),8=>memory.read_u64(address)?,_=>return Err(GraphicsError::InvalidDescriptor)};
                        if !phoenix_v30_compare(comparison,observed & mask,value).ok_or(GraphicsError::InvalidDescriptor)? {return Ok(false);}
                    }
                    GraphicsCommand::PhoenixV30WriteValue{address,width,value}=>Self::phoenix_v33_store(&mut self.resources,memory,address,width,value)?,
                    GraphicsCommand::PhoenixV33bTimestamp{address}=>Self::phoenix_v33_store(&mut self.resources,memory,address,8,monotonic_nanos()/10)?,
                    _=>return Err(GraphicsError::Unsupported("V33 non-memory command in pending list")),
                }
                let q=self.queues.get_mut(&queue).unwrap();
                if next+1==len {
                    q.phoenix_v33_jobs.pop_front();
                    q.in_flight.retain(|s|s.list!=list);
                    q.retired_submissions=q.retired_submissions.saturating_add(1);
                    // Host memory retirement is not evidence of GPU execution.
                    eprintln!("[PHOENIX-V33-RETIRE] queue={:#x} list={:#x} memory_only=true",queue.to_u64(),list.to_u64());
                } else {
                    *q.phoenix_v33_jobs.front_mut().unwrap()=PhoenixV33Job::List{list,next:next+1};
                }
            }
            PhoenixV33Job::Wait{fence,value}=>{
                self.check_queue_fence(queue,fence)?;
                if self.fence(fence)?.native.is_some() != (self.backend_id==GraphicsBackendId::MetalNative) {return Err(GraphicsError::Unsupported("V33 fence backend mismatch"));}
                if self.fence_completed_value(fence)?<value {return Ok(false);}
                self.queues.get_mut(&queue).unwrap().phoenix_v33_jobs.pop_front();
            }
            PhoenixV33Job::Signal{fence,value}=>{
                self.check_queue_fence(queue,fence)?;
                if self.frame.pending_on(queue) {return Err(GraphicsError::ResourceLifetimeViolation);}
                self.fence_signal(fence,value)?;
                self.queues.get_mut(&queue).unwrap().phoenix_v33_jobs.pop_front();
                // Publish mid-pass: a later step in this same pass may wait
                // (WaitValue/Wait job) on this fence's cell or value.
                self.phoenix_sync_fence_cell(memory,fence_cells,fence)?;
            }
        }
        Ok(true)
    }

    /// Poll at service boundaries; no spin, worker thread, or fake completion.
    /// A bounded budget prevents a large queue monopolizing the guest thread.
    pub(crate) fn phoenix_v33_pump(&mut self, memory:&mut GuestMemory) -> Result<(),GraphicsError> {
        self.phoenix_v33_pump_with_cells(memory,&[])
    }

    /// As `phoenix_v33_pump`, plus slot-12 cell sync: on every exit (no
    /// jobs, no progress, budget exhausted, step error) each snapshotted
    /// fence's current completed value is written into its cell, so a
    /// guest polling the cell in memory sees completions produced here,
    /// by Signal jobs, or by an asynchronous native fence without making
    /// a further fence service call. Values written are exactly
    /// `fence_completed_value`, so the cell never disagrees with
    /// FenceCompleted; it only becomes current sooner. An empty snapshot
    /// is a no-op. On a step error the sync is best-effort and the step
    /// error is returned unchanged.
    pub(crate) fn phoenix_v33_pump_with_cells(&mut self, memory:&mut GuestMemory, fence_cells:&[(GraphicsHandle,u64)]) -> Result<(),GraphicsError> {
        let mut queues:Vec<_>=self.queues.iter().filter(|(_,q)|!q.phoenix_v33_jobs.is_empty()).map(|(&h,_)|h).collect();
        queues.sort_by_key(|h|h.to_u64());
        if queues.is_empty(){return self.phoenix_sync_fence_cells(memory,fence_cells);}
        for _ in 0..4096 {
            let mut progress=false;
            for &queue in &queues {
                match self.phoenix_v33_step(queue,memory,fence_cells) {
                    Ok(v)=>progress|=v,
                    Err(e)=>{self.queues.get_mut(&queue).unwrap().phoenix_v33_failed=true;let _=self.phoenix_sync_fence_cells(memory,fence_cells);return Err(e);}
                }
            }
            if !progress {return self.phoenix_sync_fence_cells(memory,fence_cells);}
        }
        self.phoenix_sync_fence_cells(memory,fence_cells)
    }

    /// Write every snapshotted fence's completed value into its cell.
    /// No allocation; the snapshot is bounded by the live fence count.
    fn phoenix_sync_fence_cells(&self, memory:&mut GuestMemory, fence_cells:&[(GraphicsHandle,u64)]) -> Result<(),GraphicsError> {
        for &(fence,cell) in fence_cells {
            let value=self.fence_completed_value(fence)?;
            memory.write_u64(cell,value)?;
        }
        Ok(())
    }

    fn phoenix_sync_fence_cell(&self, memory:&mut GuestMemory, fence_cells:&[(GraphicsHandle,u64)], fence:GraphicsHandle) -> Result<(),GraphicsError> {
        if let Some(&(_,cell))=fence_cells.iter().find(|&&(f,_)|f==fence) {
            let value=self.fence_completed_value(fence)?;
            memory.write_u64(cell,value)?;
        }
        Ok(())
    }

}
