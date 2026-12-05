# DirectStorage-style host streaming

This document describes the bounded host middleware in `xenora-streaming`
and the guest COM adapter in `xenora-loader`. Both are original Rust
implementations informed by public Microsoft DirectStorage documentation and
the MIT-licensed public `dstorage.h`/`dstorageerr.h` headers (class B
interface evidence, CLAIM-DSTORAGE-PUBLIC-SEMANTICS). The adapter implements
the documented Windows memory-destination subset. It does not implement the
Xbox `IDStorage*X` ABI, and the console `xcrdapi.dll` import remains an
explicit refusal.

## Implemented host model

`StorageFactory` owns up to 16 queues. A queue has a file or memory source
type, a low/normal/high/realtime priority and a capacity from 1 through 256
entries. Up to 128 MiB of encoded source bytes and 128 MiB of requested output
bytes may be pending across the factory. A full queue returns an explicit
`QueueFull` refusal rather than blocking its caller.

`StorageFile` is a shared, explicitly opened regular file or an immutable
bounded byte snapshot supplied by a caller that already owns the bytes. Guest
`OpenFile` uses the snapshot form. File requests use positioned reads and
validate their complete byte range before enqueueing.
Memory requests use a shared immutable byte slice and validate offset and
length before enqueueing. Destinations are memory only: completion returns an
owned byte vector to the scheduler owner rather than writing through a guest or
arbitrary host pointer.

Requests are staged and then explicitly submitted. Request enqueueing also
performs automatic submission at half the queue capacity, following the public
DirectStorage queue description. The scheduler is caller-driven and
deterministic: `process_next` completes one already submitted command, chooses
the highest-priority ready queue, breaks same-priority ties by submission
sequence, and keeps FIFO order inside each queue. Real DirectStorage does not
promise cross-request completion ordering; this FIFO order is a Xenora test
model, not compatibility behavior.

Queue markers cover:

- signal a `StreamFence` with a caller-selected value;
- set a manual- or auto-reset `StreamEvent` shared with independent waiters;
- complete one bounded status-array entry.

A status entry cannot be reused while incomplete. A failed request records the
first failure and failure count in its queue error record and signals the queue
error event. Retrieval returns and clears that record and event. The status
entry receives the first failure since the preceding status entry in the same
queue. Cancellation uses the documented `(cancellation_tag & mask) == value`
comparison for staged or not-yet-started submitted requests. Cancelled requests
are removed without failure and do not poison later markers. Closing a queue
discards all its outstanding work immediately; incomplete status entries are
not completed retroactively. The optional GPU batch path additionally accepts
a shared cancellation token. That token is checked before dispatch and again
before completion is published; it cannot recall a Metal command that already
reached the GPU.

## Guest COM adapter

`xenora-loader` binds the public `dstorage.dll` exports `DStorageGetFactory`
and `DStorageSetConfiguration`, with `dstoragecore.dll` aliases. The guest
receives original COM vtables assembled from private dispatch trampolines:

- `IDStorageFactory`: `QueryInterface`, `AddRef`, `Release`, `CreateQueue`,
  `OpenFile`, `CreateStatusArray`, `SetDebugFlags` and
  `SetStagingBufferSize`.
- `IDStorageFile`: `QueryInterface`, `AddRef`, `Release`, `Close` and
  `GetFileInformation`.
- `IDStorageQueue`/`IDStorageQueue1`: `QueryInterface`, `AddRef`, `Release`,
  `EnqueueRequest`, `EnqueueStatus`, `EnqueueSignal`, `Submit`,
  `CancelRequestsWithTag`, `Close`, `GetErrorEvent`, `RetrieveErrorRecord`,
  `Query` and `EnqueueSetEvent`.
- `IDStorageStatusArray`: `QueryInterface`, `AddRef`, `Release`, `IsComplete`
  and `GetHResult`.

The public header has no `IDStorageFactory::CreateErrorEvent`; the error event
belongs to the queue and is obtained through `IDStorageQueue::GetErrorEvent`.

Only `DSTORAGE_REQUEST_DESTINATION_MEMORY` is accepted. `BUFFER`,
`TEXTURE_REGION`, `MULTIPLE_SUBRESOURCES` and `TILES` requests are refused
explicitly, as is a non-null `ID3D12Device` in the queue descriptor.
`DSTORAGE_COMPRESSION_FORMAT_GDEFLATE` and Zstandard are refused on this
CPU-only path.

The public Windows enum has no ZLIB or LZ4 built-in. Xenora maps zlib, raw LZ4
block and LZ4 frame to application-defined custom-format slots
(`DSTORAGE_CUSTOM_COMPRESSION_0 + 1`, `+ 2`, `+ 3`) so the existing bounded
decoders can be exercised by synthetic witnesses. Those slots are a Xenora
test extension, not a claim that the Windows runtime accepts them or that an
application-defined decompression queue exists here.

`OpenFile` reads a wide path through the same guest path grammar as the
synthetic Win32 file services, resolves it against the synthetic `C:` drive,
and copies the file into an immutable, bounded in-memory snapshot. No host
path is opened and a traversal path is clamped to the virtual drive root.
`GetFileInformation` reports the real virtual-file size in
`BY_HANDLE_FILE_INFORMATION`, with one link, a fixed synthetic volume serial
and the deterministic guest clock's timestamps.

Completion is synchronous and deterministic at `Submit`: queued requests are
decoded by `StorageFactory::process_next`, the exact decoded bytes are written
into the guest destination buffer, status entries receive the first failure
since the preceding status entry, guest event handles are set in enqueue order,
and `DSTORAGE_ERROR_RECORD` receives the first failure and its count. A full
queue is refused instead of blocking the guest, and that bounded refusal is
reported through the error record. The guest mirror counts pending requests,
status markers and event markers against the queue capacity, so a guest cannot
grow marker state without bound. `Close` stops further work and completes
pending guest status entries with `E_DSTORAGE_QUEUE_CLOSED`; the host
middleware's own `close_queue` keeps its separate rule that internal status
entries are not completed retroactively. `EnqueueSignal` records `E_NOTIMPL` because
no `ID3D12Fence` object is modelled. Released COM objects remain as bounded
guest-memory tombstones so a later method call is rejected deterministically
instead of reaching freed host state.

## Compression slice

Each request is independently decodable. The host model currently supports:

- uncompressed bytes with exact source/destination size equality;
- RFC 1950 zlib and RFC 1951 raw DEFLATE through the existing bounded decoder;
- raw LZ4 blocks through the existing bounded decoder;
- one complete LZ4 frame through the new safe-Rust frame decoder.

The LZ4 frame decoder validates the public frame magic, descriptor version,
reserved bits, block-size code, optional content size, header checksum,
independent or linked block history, uncompressed blocks, block checksums and
content checksum. It rejects dictionaries, concatenated frames, skippable
frames, trailing bytes, malformed blocks and truncation. Input is capped at
128 MiB and output at 64 MiB. Compressed file offsets must be 16-byte aligned,
matching the public console-facing compressed-input rule. LZ4 frame support is
a Xenora host middleware addition, not a claim that it is a built-in Xbox
DirectStorage compression format.

GDeflate and Zstandard decompression, LZ4-frame GPU decoding, GPU-private
buffer or texture destinations, custom decompression callbacks, background
latency hiding and recall of dispatched Metal commands are not implemented in
this slice.

## GPU batch execution

With the `metal-codecs` feature, `StorageFactory::process_next_gpu_batch` keeps
the same caller-driven priority scheduler but completes a bounded batch instead
of one request. It selects the highest-priority ready queue, takes consecutive
request entries from that queue front, and stops before the first marker,
unsupported codec or per-chunk overflow. FIFO marker behavior is therefore
unchanged. A caller can still use `process_next` for CPU execution or for a
queue whose front entry is not GPU-compatible.

The GPU path validates before reading sources or allocating batch memory. One
batch contains at most 64 requests, 16 MiB of aggregate encoded payload and
16 MiB of aggregate decoded payload; each request additionally retains the
existing per-chunk Metal codec bounds. Validated file or memory bytes are copied
into a page-aligned zero-copy shared input allocation. One Metal compute
invocation decodes one independent request into a disjoint word-aligned range
of one zero-copy shared output allocation. Stored bytes, RFC 1950 zlib, RFC
1951 raw DEFLATE and raw LZ4 blocks are supported. LZ4 frames remain CPU-only
because the Metal kernel is a block codec, not a frame parser.

Successful results are byte ranges owned by the caller in the batch output
allocation. A malformed stream fails only its own request, records the normal
queue error information and has its disjoint output range zeroed before the
allocation is exposed. Unknown GPU status words or native Metal execution
failure are batch errors and leave the source queue unchanged.

The dispatch is synchronous at this host boundary. `GpuBatchCancellation` is a
logical in-flight cancellation mechanism: another thread can set the shared
token while the owner is blocked in the synchronous call, and completion is
then suppressed even though the bounded GPU work runs to completion. This is
not command recall, preemption, background worker scheduling or latency hiding.

## Bounds and evidence

The important host bounds are:

- 16 queues per factory;
- 256 entries per queue;
- 128 MiB pending encoded input and 128 MiB pending output per factory;
- 64 MiB maximum requested output and configurable staging-buffer bound;
- 1,024 entries per status array;
- 256 bytes of request diagnostic name;
- 64 requests, 16 MiB encoded input and 16 MiB decoded output per GPU batch.

The focused host tests cover priority ordering, FIFO order, half-capacity
automatic submission, explicit submission, cancellation masks, status reuse,
error-record reset, independent event waiters, atomic validation failures,
aligned compressed file reads, unaligned plain file reads, zlib, raw DEFLATE
primitives already covered by archive tests, raw LZ4, LZ4 frames, multi-megabyte
memory copies, staging limits and output byte budgets. The guest COM witness is
an original freestanding PE32+ image that runs the same scenarios on both the
ARM64 DBT and the x86-64 interpreter: factory and queue creation, memory and
file sources, uncompressed/zlib/LZ4 transfers, status and event completion,
cancellation, corrupt-stream and full-queue errors, queue close, error records,
file information, path confinement and a released-object call. Rebuild the
checked-in image with `sh fixtures/pe/build-dstorage-com.sh`; `--check` proves
that the source still reproduces the committed bytes. Native Metal batch tests cover
multi-megabyte mixed-codec bit equality, comparison with independently computed
CPU queue output, priority selection, malformed-stream isolation, cancellation,
atomic aggregate-input backpressure and FIFO marker boundaries. A focused churn suite also performs
10,000 queue create/close cycles and 10,000 submit/process memory-request
cycles, then verifies that no queue entry, pending source byte or pending output
byte remains. LZ4 frame hardening checks every strict truncation prefix and one
systematic byte mutation at every byte position of the independent reference
frame, requiring that any mutation which still parses decodes exactly the same
plaintext. A deterministic 1,024-case malformed corpus mutates, truncates,
inserts into and extends a small valid frame while exercising the bounded
decoder without panics. Zlib request validation checks every strict truncation
prefix and one systematic byte mutation at every byte position of an
independently framed stored stream; any accepted mutation must decode exactly
the same plaintext. Raw DEFLATE strict prefixes, damaged LEN/NLEN structure and
trailing bytes are rejected without inventing checksum protection that the
format does not provide. A focused churn suite also performs 10,000 alternating
zlib, raw DEFLATE, raw LZ4-block and LZ4-frame compressed request cycles with
no pending byte budget left behind. Independent LZ4 frame vectors were produced
by the reference `lz4` command-line program, while their plaintext is recreated
arithmetically in the tests. Local execution evidence is recorded in
CLAIM-DSTORAGE-HOST-M1.

Remaining unsupported contracts are authentic Xbox `IDStorage*X` interface
layout, GPU-private buffer or texture destinations, GPU decoding of LZ4
frames/GDeflate/Zstandard, application-defined custom decompression queues,
background worker scheduling, recall of dispatched GPU commands, real title
assets, and any claim of compatibility with commercial software or console
hardware. The guest COM path is local DBT and interpreter evidence only;
independent acceptance remains pending.
