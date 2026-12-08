# DirectStorage-style host streaming

This document describes the bounded host middleware in `xenora-streaming`.
It is an original Rust implementation informed by public Microsoft
DirectStorage documentation (class B interface evidence,
CLAIM-DSTORAGE-PUBLIC-SEMANTICS). It is not a COM implementation, has no
`IDStorageFactory`/`IDStorageQueue` vtable, does not implement the Xbox
`IDStorage*X` ABI, and cannot yet be called by guest code.

## Implemented host model

`StorageFactory` owns up to 16 queues. A queue has a file or memory source
type, a low/normal/high/realtime priority and a capacity from 1 through 256
entries. Up to 128 MiB of encoded source bytes and 128 MiB of requested output
bytes may be pending across the factory. A full queue returns an explicit
`QueueFull` refusal rather than blocking its caller.

`StorageFile` is a shared, explicitly opened regular file. File requests use
positioned reads and validate their complete byte range before enqueueing.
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
not completed retroactively.

## Asynchronous host storage

Create an opt-in host factory with `StorageFactory::new_async(worker_count)`
for 1 through 4 native workers. A submission can start positioned reads and
decoding immediately. The owner calls `poll_next` to retrieve a completed
buffer or publish a status, fence, or event without waiting for worker I/O.
The opt-in factory's `process_next` performs the same nonblocking poll.

The factory dispatches one request per queue at a time. Priority and
submission order select among eligible queue heads and completed results.
An earlier request always publishes before a later request or marker on its
own queue. Completion timing across independent queues can vary. Queue
capacity and factory byte charges include dispatched jobs. Cancellation and
close discard outstanding results and release their charges when the owner
polls and reaps them. Destroying the factory joins outstanding workers, so a
blocked host file read can delay destruction.

The pending byte budgets count declared request sizes. Asynchronous worker
admission also reserves actual decoder output capacity. Each LZ4 frame job
reserves the codec's full 64 MiB output limit even if the request declares
fewer bytes. The workers share a 128 MiB output-buffer budget, with one
extra overflow byte per worker for DEFLATE. Codec scratch is separately
bounded by the decoder. Workers return owned buffers to the host scheduler.

## Phoenix guest CPU batches

The experimental guest DirectStorage service defaults to inline CPU file and
memory transfer. An inline drain reuses one input buffer and releases it on
return. Compressed requests can also allocate a decoded buffer. Input and
output are each capped at 16 MiB per transfer.

Short reads and invalid zlib streams leave the destination unchanged. A
failure in one submit remains pending until the next status marker, whose
result covers the transfers since the previous marker. The next marker
starts a new interval. The tests exercise these boundaries with synthetic
requests on the loader service.

Set `XENORA_DS_FILE_WORKERS` to an integer from 1 to 4 to use file workers
with `XENORA_DSTORAGE_FACTORY_X=1`. The loader starts one pool per factory at
the first file queue. Each worker accepts one pinned positioned read or zlib
job at a time, with up to 16 MiB of input and 16 MiB of decoded output per
worker. A worker retains compressed-input scratch until the pool closes.
Entering 0 selects the default inline path. An invalid value fails file
queue creation. Memory-source queues always use the guest executor.

The executor dispatches groups of file jobs and publishes results in queue
order, before each following status marker. Workers have no guest-memory
access. Submit still waits for the batch, and staged cancellation and close
retain the experimental service's existing behavior. Reads from the same
backing share its lock. With `XENORA_DS_REQUEST_TRACE`, the drain reports the
observed worker job and batch counts, fully read and decoded bytes, read and
decode time summed across workers, and total elapsed drain time.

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

GDeflate, Zstandard, GPU destinations, custom decompression callbacks, batch
submission, decompression latency hiding and parallel hardware decoding are not
implemented in this slice.

## Bounds and evidence

The important host bounds are:

- 16 queues per factory;
- 256 entries per queue;
- 128 MiB pending encoded input and 128 MiB pending output per factory;
- 64 MiB maximum requested output and configurable staging-buffer bound;
- 1,024 entries per status array;
- 256 bytes of request diagnostic name.

The focused tests cover priority ordering, FIFO order, half-capacity automatic
submission, explicit submission, cancellation masks, status reuse, error-record
reset, independent event waiters, atomic validation failures, aligned compressed
file reads, unaligned plain file reads, zlib, raw DEFLATE primitives already
covered by archive tests, raw LZ4, LZ4 frames, multi-megabyte memory copies,
staging limits and output byte budgets. A focused churn suite also performs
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

Remaining unsupported contracts are guest COM/API registration, authentic
Xbox `IDStorage*X` interface layout, GPU buffer or texture destinations,
background worker scheduling, real title assets, GDeflate/Zstandard, and any
claim of compatibility with commercial software or console hardware.
