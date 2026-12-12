    struct Status { refs: u32, identity: [u8;16], values: Vec<u64> }

    // PHOENIX_STREAM_BATCH_V1: a request owns its file backing until it is
    // completed/cancelled. The destination is validated again at submission.
    enum Source {
        Memory(u64),
        File(Arc<ReadSource>, u64),
    }
    struct Transfer {
        source: Source,
        destination: u64,
        input: usize,
        output: usize,
        zlib: bool,
        // BCPack format number from options bits 1-4 (0: none).
        bcpack: u8,
        // Buffer size between a zlib stage and a following BCPack stage.
        intermediate: usize,
        tag: u64,
    }

    // Runs the decompression stages of a compressed transfer and returns
    // the bytes produced (never more than `output`). Stage order follows
    // the console: zlib inflation first, BCPack unpacking second, so a
    // zlib+BCPack request inflates into an `intermediate`-sized buffer
    // (a stream ending short of it keeps only the bytes written) and
    // then unpacks those bytes. A lone zlib stream may likewise end
    // short of `output`; the unwritten tail is left untouched.
    fn decode_transfer_bytes(
        input: &[u8],
        output: usize,
        zlib: bool,
        bcpack: u8,
        intermediate: usize,
    ) -> Result<Vec<u8>, ()> {
        if bcpack != 0 {
            let inflated;
            let stage_src: &[u8] = if zlib {
                inflated = crate::zlib::decompress_zlib_at_most(input, intermediate)
                    .map_err(|_| ())?;
                &inflated
            } else {
                input
            };
            let mut decoded = vec![0u8; output];
            decode_bcp(bcpack, stage_src, &mut decoded)?;
            Ok(decoded)
        } else if zlib {
            crate::zlib::decompress_zlib_at_most(input, output).map_err(|_| ())
        } else {
            Err(())
        }
    }

    impl Transfer {
        fn cost(&self) -> usize { PENDING_REQUEST_BYTES }
        fn execute(&self, m: &mut GuestMemory, input: &mut Vec<u8>) -> Result<(), ()> {
            reserve_input(input, self.input)?;
            match &self.source {
                Source::Memory(ptr) => m.read_bytes(*ptr, input).map_err(|_| ())?,
                Source::File(file, offset) => file.read_at(*offset, input).map_err(|_| ())?,
            }
            let decoded;
            let bytes = if self.bcpack != 0 || self.zlib {
                decoded = decode_transfer_bytes(
                    input,
                    self.output,
                    self.zlib,
                    self.bcpack,
                    self.intermediate,
                )?;
                decoded.as_slice()
            } else {
                input.as_slice()
            };
            self.write_output(m, bytes)
        }

        fn write_output(&self, memory: &mut GuestMemory, bytes: &[u8]) -> Result<(), ()> {
            // Fewer bytes than `output` is a successful short transfer:
            // the tail of the destination stays unwritten. More bytes
            // than the destination holds is the only length failure.
            if bytes.len() > self.output {
                return Err(());
            }
            if bytes.is_empty() {
                return Ok(());
            }
            memory
                .validate_access(self.destination, bytes.len(), "write")
                .map_err(|_| ())?;
            memory.write_bytes(self.destination, bytes).map_err(|_| ())
        }
    }
    enum Command {
        Copy(Transfer),
        Failed { hr: u64, tag: u64 },
        SkippedFence,
        Marker(u64, usize),
        // SignalFence(fence object, value): enqueued in queue order, so
        // drain signals only after every earlier copy on this queue has
        // run. Holds one d3d12 reference on the fence from enqueue
        // until drain (see D3dFenceHandlers in the parent module).
        SignalFence(u64, u64),
        SetEvent(Arc<Mutex<Waitable>>),
    }

    fn retain_event(service: &ServicesState, handle: u64) -> Result<Arc<Mutex<Waitable>>, ExitReason> {
        let objects = service.objects.lock().expect("guest object state");
        let Some(GuestObject::Waitable { state, access }) = objects.handles.get(&handle) else {
            return Err(LIMIT);
        };
        if access & EVENT_MODIFY_STATE == 0
            || !matches!(&*state.lock().expect("guest waitable state"), Waitable::Event { .. })
        {
            return Err(LIMIT);
        }
        Ok(Arc::clone(state))
    }
    pub(super) struct Lane {
        refs: u32, identity: [u8;16], capacity: usize, memory_source: bool,
        priority: i8, name: u64, options: u64,
        closed: bool, commands: VecDeque<Command>, bytes: usize, first_failure: u64,
    }
    impl Lane {
        // Query reporting only: commands never execute on reaching this
        // count. Execution happens at guest Submit, or at the pre-enqueue
        // full-queue gate in storage_batch_register (usable capacity is
        // capacity-1 there). Bit zero of the descriptor options word
        // selects whether Query reports a threshold at all.
        fn auto_threshold(&self) -> Option<usize> {
            (self.options & 1 == 0).then_some(self.capacity)
        }
    }

    #[derive(Default)]
    pub(super) struct State {
        statuses: BTreeMap<u64, Status>,
        pub(super) queues: BTreeMap<u64, Lane>,
        file_workers: FileWorkerConfig,
        workers: Option<FileWorkers>,
    }

    impl State {
        pub(super) fn new(file_workers: FileWorkerConfig) -> Self {
            Self {
                file_workers,
                ..Self::default()
            }
        }

        fn prepare_file_workers(&mut self) -> Result<(), u64> {
            match self.file_workers {
                FileWorkerConfig::Inline => Ok(()),
                FileWorkerConfig::Invalid => {
                    eprintln!("[DS-CONFIG] XENORA_DS_FILE_WORKERS must be between 0 and {MAX_FILE_WORKERS}");
                    Err(CIV_INVALIDARG)
                }
                FileWorkerConfig::Parallel(count) => {
                    if self.workers.is_none() {
                        self.workers = Some(FileWorkers::new(count).map_err(|error| {
                            eprintln!("[DS-WORKER] could not start a file worker: {}", error.kind());
                            E_OUTOFMEMORY
                        })?);
                    }
                    Ok(())
                }
            }
        }
    }

    fn overlaps(a:u64,n:u64,b:u64,k:u64)->bool {
        match (a.checked_add(n),b.checked_add(k)) {
            (Some(ae),Some(be)) => a<be && b<ae,
            _ => true,
        }
    }
    pub(super) fn range_free(f:&Factory, base:u64, size:u64)->bool {
        base.checked_add(size).is_some()
            && (f.address == 0 || !overlaps(base,size,f.address,f.span))
            && !f.files.keys().any(|&p| overlaps(base,size,p,CVII_FILE_SPAN as u64))
            && !f.storage_batch.statuses.keys().any(|&p| overlaps(base,size,p,STATUS_SPAN as u64))
            && !f.storage_batch.queues.keys().any(|&p| overlaps(base,size,p,QUEUE_SPAN as u64))
    }
    fn configured_id(var:&str)->Option<[u8;16]> {
        let s=std::env::var(var).ok()?;
        if s.len()!=32 || !s.is_ascii() { return None; }
        let mut b=[0u8;16];
        for (i,x) in b.iter_mut().enumerate() { *x=u8::from_str_radix(&s[i*2..i*2+2],16).ok()?; }
        Some(b)
    }
    fn admitted(id:[u8;16],var:&str)->bool {
        id==UNKNOWN || configured_id(var)==Some(id)
    }
    fn read(m:&GuestMemory,p:u64,b:&mut[u8])->Result<(),ExitReason>{m.read_bytes(p,b).map_err(ExitReason::MemoryFault)}
    fn q(b:&[u8],p:usize)->u64 { u64::from_le_bytes(b[p..p+8].try_into().unwrap()) }
    fn w(b:&[u8],p:usize)->u32 { u32::from_le_bytes(b[p..p+4].try_into().unwrap()) }
    fn publish(m:&mut GuestMemory,out:u64,entries:&[u64])->Result<Option<u64>,ExitReason>{
        let span=8+8*entries.len();
        let p=match m.map_heap_allocation(PROCESS_HEAP,span){Ok(p)=>p,Err(_)=>return Ok(None)};
        let mut b=vec![0u8;span];
        b[..8].copy_from_slice(&(p+8).to_le_bytes());
        for (dst,v) in b[8..].as_chunks_mut::<8>().0.iter_mut().zip(entries){dst.copy_from_slice(&v.to_le_bytes());}
        let result=m.write_bytes(p,&b).and_then(|_|m.write_u64(out,p));
        if let Err(e)=result {m.release_heap_allocation(PROCESS_HEAP,p);return Err(ExitReason::MemoryFault(e));}
        Ok(Some(p))
    }
    pub(super) fn create_status(shared:&Arc<Mutex<Factory>>,a:&Win64Args,m:&mut GuestMemory,entries:&[u64;5])->Result<u64,ExitReason>{
        let mut f=shared.lock().expect("storage factory"); live(&f,a.rcx)?;
        let out=a.get(4,m).map_err(ExitReason::MemoryFault)?;
        if out==0{return Ok(E_POINTER)}
        let requested=if a.r9==0 {None}else{Some(iid(m,a.r9)?)};
        output(m,out,&f)?;m.write_u64(out,0).map_err(ExitReason::MemoryFault)?;
        let Some(identity)=requested else{return Ok(E_POINTER)};
        if !admitted(identity,"XENORA_DS_STATUS_IID_BYTES") {
            eprintln!("[DS-BATCH] unverified status IID={identity:02x?}");return Ok(E_NOINTERFACE)
        }
        if !(1..=MAX_STATUS as u64).contains(&a.rdx){return Ok(CIV_INVALIDARG)}
        if f.storage_batch.statuses.len() >= MAX_LIVE_STATUS_ARRAYS {
        eprintln!(
            "[DS-LIMIT] status arrays={} limit={MAX_LIVE_STATUS_ARRAYS}",
            f.storage_batch.statuses.len()
        );
        return Ok(E_OUTOFMEMORY);
    }
        let Some(p)=publish(m,out,entries)? else{return Ok(E_OUTOFMEMORY)};
        f.storage_batch.statuses.insert(p,Status{refs:1,identity,values:vec![0;a.rdx as usize]});
        eprintln!("[DS-BATCH] status array={p:#x} capacity={}",a.rdx);Ok(0)
    }
    pub(super) fn create_queue(shared:&Arc<Mutex<Factory>>,a:&Win64Args,m:&mut GuestMemory,entries:&[u64;14],extended:bool)->Result<u64,ExitReason>{
        let mut f=shared.lock().expect("storage factory"); live(&f,a.rcx)?;
        if a.r9==0{return Ok(E_POINTER)}
        let requested=if a.r8==0{None}else{Some(iid(m,a.r8)?)};
        let mut b=[0u8;32];
        if a.rdx!=0{read(m,a.rdx,&mut b[..if extended{32}else{24}])?;}
        output(m,a.r9,&f)?;m.write_u64(a.r9,0).map_err(ExitReason::MemoryFault)?;
        let Some(identity)=requested else{return Ok(E_POINTER)};
        if a.rdx==0{return Ok(E_POINTER)}
        if !admitted(identity,"XENORA_DS_QUEUE_IID_BYTES") {
            eprintln!("[DS-BATCH] unverified queue IID={identity:02x?}");return Ok(E_NOINTERFACE)
        }
        let cap=u16::from_le_bytes(b[8..10].try_into().unwrap()) as usize;
        let priority=b[10] as i8;
        let options=q(&b,24);
        eprintln!(
            "[DS-QUEUE-DESC] source={} capacity={cap} priority={priority} options={options:#x} extended={extended}",
            q(&b,0)
        );

        if q(&b,0)>1 {
            eprintln!("[DS-QUEUE-REJECT] source type");
            return Ok(CIV_INVALIDARG);
        }

        let cap = cap.clamp(1, MAX_QUEUE);
        let priority = priority.clamp(-1, 2);
        // Preserve opaque descriptor bits for Query1. Only bit zero controls submission.
        if f.storage_batch.queues.len() >= MAX_LIVE_QUEUES {
        eprintln!(
            "[DS-LIMIT] live queues={} limit={MAX_LIVE_QUEUES}",
            f.storage_batch.queues.len()
        );
        return Ok(E_OUTOFMEMORY);
    }
        if q(&b, 0) == 0 && let Err(hr) = f.storage_batch.prepare_file_workers() {
            return Ok(hr);
        }
        let Some(p) = publish(m,a.r9,entries)? else {
        eprintln!("[DS-LIMIT] queue guest heap allocation failed");
        return Ok(E_OUTOFMEMORY);
    };
        f.storage_batch.queues.insert(p,Lane{refs:1,identity,capacity:cap,memory_source:q(&b,0)==1,priority,name:q(&b,16),options,closed:false,commands:VecDeque::new(),bytes:0,first_failure:0});
        eprintln!("[DS-BATCH] queue={p:#x} source={} cap={cap} priority={priority} options={options:#x}",q(&b,0));Ok(0)
    }
