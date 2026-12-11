impl GraphicsContext {
    // PHOENIX_V36_MIXED_QUEUE: the cooperative scheduler extended to full
    // graphics lists. A list suspends on an unmet WaitValue and resumes from
    // its persistent cursor with every binding preserved; completed commands
    // are never replayed and an unmet wait never retires a fence.
    pub(crate) fn phoenix_v36_pending(&self, queue: GraphicsHandle) -> bool {
        self.queues.get(&queue).is_some_and(|q| !q.phoenix_v36_jobs.is_empty())
    }

    /// A list that a suspended cooperative job still owns. Such a list cannot
    /// be reset or destroyed until the job retires it.
    fn phoenix_v36_references_list(&self, list: GraphicsHandle) -> bool {
        self.queues.values().any(|q| {
            q.phoenix_v36_jobs.iter().any(|job| {
                matches!(job, PhoenixV36Job::List { list: queued, .. } if *queued == list)
            })
        })
    }

    fn phoenix_v36_enqueue(&mut self, queue: GraphicsHandle, lists: &[GraphicsHandle]) -> Result<(),GraphicsError> {
        if lists.len()>64 || self.frame.pending_on(queue) { return Err(GraphicsError::ResourceLifetimeViolation); }
        let q=self.queues.get(&queue).ok_or(GraphicsError::InvalidQueueHandle)?;
        if q.phoenix_v33_failed||q.phoenix_v36_failed { return Err(GraphicsError::SubmissionFailed); }
        if self.phoenix_v33_pending(queue) { return Err(GraphicsError::Unsupported("V36 list cannot queue behind a suspended V33 memory queue")); }
        if q.phoenix_v36_jobs.len().saturating_add(lists.len())>4096 { return Err(GraphicsError::FenceLimitExceeded); }
        for (i,&list) in lists.iter().enumerate() {
            self.preflight_command_submission(queue,list)?;
            if lists[..i].contains(&list) { return Err(GraphicsError::Unsupported("duplicate command list")); }
        }
        let q=self.queues.get_mut(&queue).unwrap();
        for &list in lists {
            let mut resources=Vec::new();
            for cmd in &self.command_lists[&list].commands { Self::collect_command_resources(cmd,&mut resources); }
            resources.sort_by_key(|h| h.id);
            resources.dedup();
            q.submitted_lists.push(list);
            q.in_flight.push(InFlightSubmission{list,resources});
            q.submitted_submissions=q.submitted_submissions.saturating_add(1);
            q.phoenix_v36_jobs.push_back(PhoenixV36Job::List{list,next:0,state:Some(PhoenixV36ExecState::new())});
        }
        Ok(())
    }

    // One cooperative step per queue per pass. A list job applies exactly one
    // recorded command per step; the cursor only advances after the command
    // fully applied, so a blocked wait never replays its prefix.
    fn phoenix_v36_step(&mut self, queue:GraphicsHandle, memory:&mut GuestMemory, fence_cells:&[(GraphicsHandle,u64)]) -> Result<bool,GraphicsError> {
        let q=self.queues.get(&queue).ok_or(GraphicsError::InvalidQueueHandle)?;
        if q.phoenix_v36_failed { return Err(GraphicsError::SubmissionFailed); }
        let Some(job)=q.phoenix_v36_jobs.front().cloned() else {return Ok(false);};
        match self.apply_queue_waits(queue,self.backend_id) {
            Ok(())=>{}, Err(GraphicsError::FenceTimeout{..})=>return Ok(false), Err(e)=>return Err(e),
        }
        match job {
            PhoenixV36Job::List{list,next,state} => {
                let len=self.command_lists.get(&list).ok_or(GraphicsError::InvalidCommandListHandle)?.commands.len();
                if next>=len && len==0 {
                    // Closed empty list: retire immediately with no draws
                    // instead of poisoning the queue (see preflight).
                    let mut st=state.unwrap_or_else(PhoenixV36ExecState::new);
                    let backend_id=self.backend_id;
                    self.phoenix_v36_finish_list(queue,list,&mut st,backend_id,true,monotonic_nanos())?;
                    let q=self.queues.get_mut(&queue).unwrap();
                    q.phoenix_v36_jobs.pop_front();
                    q.in_flight.retain(|s|s.list!=list);
                    eprintln!("[PHOENIX-V36-RETIRE] queue={:#x} list={:#x} draws={} empty=true",queue.to_u64(),list.to_u64(),st.draw_count);
                    return Ok(true);
                }
                if next>=len { self.queues.get_mut(&queue).unwrap().phoenix_v36_failed=true; return Err(GraphicsError::SubmissionFailed); }
                let mut st=state.unwrap_or_else(PhoenixV36ExecState::new);
                let cmd=self.command_lists.get(&list).unwrap().commands[next].clone();
                // Rebuild the borrowed execution context for this one command;
                // nothing between steps holds a borrow of guest memory.
                let textured_backend=self.textured_backend.clone();
                let closure=self.backend.clone();
                let backend_renderer: Option<&BackendRenderer<'_>>=match &closure {
                    Some(r)=>{let renderer:&BackendRenderer<'_>=r.as_ref();Some(renderer)},
                    None=>None,
                };
                let mut ctx=PhoenixV36ExecCtx{
                    queue,list,
                    device:self.command_lists.get(&list).unwrap().device,
                    list_type:self.command_lists.get(&list).unwrap().list_type,
                    memory_access:PhoenixV27Memory::Live(memory),
                    backend_renderer,
                    textured_renderer: match &textured_backend { Some(arc)=>Some(arc.as_ref()), None=>None },
                    backend_id:self.backend_id,
                    rdna2_backend:self.rdna2_renderer.clone(),
                    rdna2_geometry_backend:self.rdna2_geometry_renderer.clone(),
                    rdna2_pipelines_snapshot:self.rdna2_pipelines.clone(),
                };
                let applied=self.phoenix_v36_apply_command(&mut ctx,&mut st,&cmd,next);
                drop(ctx);
                let mut advanced=true;
                match applied {
                    Ok(true)=>{
                        if next+1==len {
                            let backend_id=self.backend_id;
                            self.phoenix_v36_finish_list(queue,list,&mut st,backend_id,true,monotonic_nanos())?;
                            let q=self.queues.get_mut(&queue).unwrap();
                            q.phoenix_v36_jobs.pop_front();
                            q.in_flight.retain(|s|s.list!=list);
                            eprintln!("[PHOENIX-V36-RETIRE] queue={:#x} list={:#x} draws={}",queue.to_u64(),list.to_u64(),st.draw_count);
                        } else {
                            if let Some(front)=self.queues.get_mut(&queue).unwrap().phoenix_v36_jobs.front_mut() {
                                if let PhoenixV36Job::List{next:cursor,state:kept,..}=front {
                                    *cursor=next+1;
                                    *kept=Some(st);
                                }
                            }
                        }
                    }
                    Ok(false)=>{
                        // Blocked on an unmet wait. Keep the job at the front
                        // with its cursor and bound state; nothing retired and
                        // no progress for this pass.
                        advanced=false;
                        if let Some(front)=self.queues.get_mut(&queue).unwrap().phoenix_v36_jobs.front_mut() {
                            if let PhoenixV36Job::List{state:kept,..}=front { *kept=Some(st); }
                        }
                    }
                    Err(e)=>{
                        let detail=format!("{cmd:?}");
                        let brief:String=detail.chars().take(320).collect();
                        eprintln!("[PHOENIX-V36.4-COMMAND-FAULT] queue={queue:?} list={list:?} cursor={next}/{len} command={brief} error={e:?}");
                        self.queues.get_mut(&queue).unwrap().phoenix_v36_failed=true;
                        return Err(e);
                    }
                }
                Ok(advanced)
            }
            PhoenixV36Job::Wait{fence,value}=>{
                self.check_queue_fence(queue,fence)?;
                if self.fence(fence)?.native.is_some() != (self.backend_id==GraphicsBackendId::MetalNative) {return Err(GraphicsError::Unsupported("V36 fence backend mismatch"));}
                if self.fence_completed_value(fence)?<value {return Ok(false);}
                self.queues.get_mut(&queue).unwrap().phoenix_v36_jobs.pop_front();
                Ok(true)
            }
            PhoenixV36Job::Signal{fence,value}=>{
                self.check_queue_fence(queue,fence)?;
                if self.frame.pending_on(queue) {return Err(GraphicsError::ResourceLifetimeViolation);}
                self.fence_signal(fence,value)?;
                self.queues.get_mut(&queue).unwrap().phoenix_v36_jobs.pop_front();
                // Publish mid-pass: a later step in this same pass may wait
                // (WaitValue/Wait job) on this fence's cell or value.
                self.phoenix_sync_fence_cell(memory,fence_cells,fence)?;
                Ok(true)
            }
        }
    }

    /// Poll at service boundaries; no spin, worker thread, or fake completion.
    /// A bounded budget prevents a large queue monopolizing the guest thread.
    pub(crate) fn phoenix_v36_pump(&mut self, memory:&mut GuestMemory) -> Result<(),GraphicsError> {
        self.phoenix_v36_pump_with_cells(memory,&[])
    }

    /// As `phoenix_v36_pump`, plus slot-12 cell sync: on every exit (no
    /// jobs, no progress, budget exhausted, step error) each snapshotted
    /// fence's current completed value is written into its cell, so a
    /// guest polling the cell in memory sees completions produced here,
    /// by Signal jobs, or by an asynchronous native fence without making
    /// a further fence service call. Values written are exactly
    /// `fence_completed_value`, so the cell never disagrees with
    /// FenceCompleted; it only becomes current sooner. An empty snapshot
    /// is a no-op. On a step error the sync is best-effort and the step
    /// error is returned unchanged.
    pub(crate) fn phoenix_v36_pump_with_cells(&mut self, memory:&mut GuestMemory, fence_cells:&[(GraphicsHandle,u64)]) -> Result<(),GraphicsError> {
        let mut queues:Vec<_>=self.queues.iter().filter(|(_,q)|!q.phoenix_v36_jobs.is_empty()).map(|(&h,_)|h).collect();
        queues.sort_by_key(|h|h.to_u64());
        if queues.is_empty(){return self.phoenix_sync_fence_cells(memory,fence_cells);}
        for _ in 0..4096 {
            let mut progress=false;
            for &queue in &queues {
                match self.phoenix_v36_step(queue,memory,fence_cells) {
                    Ok(v)=>progress|=v,
                    Err(e)=>{self.queues.get_mut(&queue).unwrap().phoenix_v36_failed=true;let _=self.phoenix_sync_fence_cells(memory,fence_cells);return Err(e);}
                }
            }
            if !progress {return self.phoenix_sync_fence_cells(memory,fence_cells);}
        }
        self.phoenix_sync_fence_cells(memory,fence_cells)
    }

    fn phoenix_v33_store(resources:&mut HashMap<GraphicsHandle,GraphicsResource>, m:&mut GuestMemory, address:u64,width:u8,value:u64)->Result<(),GraphicsError>{
        if !matches!(width,4|8)||address==0||address%u64::from(width)!=0||(width==4&&value>u64::from(u32::MAX)){return Err(GraphicsError::InvalidDescriptor);}
        let bytes=value.to_le_bytes();let bytes=&bytes[..usize::from(width)];
        let end=address.checked_add(bytes.len() as u64).ok_or(GraphicsError::CopyOutOfRange)?;
        for res in resources.values() {
            let Some(base)=res.guest_backing_addr else {continue;};
            let limit=base.checked_add(res.data.len() as u64).ok_or(GraphicsError::CopyOutOfRange)?;
            if address<limit && end>base && (res.desc.dimension!=ResourceDimension::Buffer||address<base||end>limit){return Err(GraphicsError::Unsupported("V33 immediate write crosses resource or texture boundary"));}
        }
        m.check_write(address,bytes.len())?;
        m.write_bytes(address,bytes)?;
        for res in resources.values_mut(){
            let Some(base)=res.guest_backing_addr else {continue;};
            if res.desc.dimension==ResourceDimension::Buffer && address>=base {
                if let Ok(offset)=usize::try_from(address-base){
                    if let Some(limit)=offset.checked_add(bytes.len()){
                        if let Some(dst)=res.data.get_mut(offset..limit){dst.copy_from_slice(bytes);}
                    }
                }
            }
        }
        Ok(())
    }

}
