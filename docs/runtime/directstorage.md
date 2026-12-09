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
sequence, and publishes completed requests in FIFO order inside each queue.
The public DirectStorage overview distinguishes ordered completion
notifications from the order in which work starts.

Queue markers cover:

- signal a `StreamFence` with a caller-selected value;
- set a manual- or auto-reset `StreamEvent` shared with independent waiters;
- complete one bounded status-array entry.

A status entry cannot be reused while a queued marker owns it. A failed request records the
first failure and failure count in its queue error record and signals the queue
error event. Retrieval returns and clears that record and event. The status
entry receives the first failure since the preceding status entry in the same
queue. Cancellation uses the documented `(cancellation_tag & mask) == value`
comparison for staged or not-yet-started submitted requests. Cancelled requests
are removed without failure and do not poison later markers. Closing a queue
discards its outstanding queued work. Closing that queue or dropping its
factory releases unpublished status reservations. A discarded slot stays
incomplete and can be reserved by a later marker.

## Asynchronous host storage

Create an opt-in host factory with `StorageFactory::new_async(worker_count)`
for 1 through 4 native workers. A submission can start positioned reads and
decoding immediately. The owner calls `poll_next` to retrieve a completed
buffer or publish a status, fence, or event without waiting for worker I/O.
The opt-in factory's `process_next` performs the same nonblocking poll.

A single queue can use multiple workers for consecutive submitted requests
until the next status, fence, or event marker. Priority and submission order
select among eligible queues. The owner publishes only the earliest remaining
request in each queue. A marker waits for all preceding flights to retire,
and ready work from independent queues can still publish.

Queue capacity and factory byte charges include dispatched jobs. Cancellation
and close discard their pending results and release their charges when the
owner polls and reaps them. Factory destruction joins outstanding workers.
A blocked host file read can delay destruction.

The pending byte budgets count declared request sizes. Asynchronous worker
admission also reserves actual decoder output capacity. Each LZ4 frame or
GDeflate job reserves its decoder's full 64 MiB output limit even if the
request declares fewer bytes. The staging limit applies to the requested
output size. The workers share a 128 MiB output-buffer budget plus one extra
overflow byte per worker for DEFLATE. Codec scratch is separately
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
worker. Each active worker slot reuses one input buffer across batches
in the current drain. An exact plain read uses those bytes directly.
A zlib job still returns a separate decoded buffer. The drain releases
reusable input buffers when it returns. Entering 0 selects the default
inline path. An invalid value fails file queue creation. Memory-source
queues always use the guest executor.

The executor dispatches groups of file jobs and publishes results in queue
order, before each following status or event marker. Workers have no
guest-memory access. Guest `Submit` waits for the batch. Cancellation
removes staged copies, and closing a queue discards its unsubmitted work. Reads from the same
backing share its lock. With `XENORA_DS_REQUEST_TRACE`, the drain reports the
observed worker job and batch counts, fully read and decoded bytes, read and
decode time summed across workers, and total elapsed drain time.
`worker_input_growths` counts successful increases in input-buffer capacity.
A growth can count even if a later read, decode, or guest write fails.
The ordinary PE regression reads from an admitted native file and checks
two capacity increases across four requests on two workers. An earlier
successful write survives a later short read to the same destination.

### Guest queue inspection

The experimental guest table exposes `QueueQuery` and `QueueQuery1` at
its existing slots 11 and 13. Both return the admitted source type, capacity,
priority and original guest name pointer. The extended record also returns
the queue's auto-submit option. The name pointer remains a guest value and
the query never reads its target. The returned empty-slot count reserves one
slot as described by the public query contract. The experimental queue's
existing admission still permits entries up to its configured capacity.
For automatic queues, `RequestCountUntilAutoSubmit` counts toward the
queue's existing rounded-up half-capacity trigger. Xenora reports zero in
that field for queues with automatic submission disabled.

The ordinary authored PE verifies both record sizes and their surrounding
bytes, checks the counts after cancellation and submission, and exercises
automatic and manual queues. The slot assignments describe Xenora's
experimental table. The record layouts are derived from public declarations
and standard Win64 alignment. [Queue info](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/dstorage/structs/dstorage_queue_info) · [Extended queue info](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/dstorage/structs/dstorage_queue_info1)

### Guest Win32 event markers

The experimental queue's `QueueSetEvent` entry (slot 12 in Xenora's table)
accepts a live Win32 event handle with modify access. The queue retains the
event object until the marker retires. Closing or recycling the original
handle cannot redirect the signal. The executor publishes earlier copies
and status entries before signaling the event and waking guest waiters.
An event marker leaves the first failure available to the following status
entry. Auto-reset events are consumed by a successful wait. Manual-reset
events stay signaled until reset. Closing the queue discards unsubmitted
event markers without signaling them.

The original PE fixtures exercise `xenora run`. The memory fixture checks
zero-time waits before submission, exact payload bytes, failed zlib input,
both event reset modes, and queue closure. The file fixture runs two workers
on plain and compressed reads from a synthetic guest file. It releases the
file object and removes the path before submission, then checks the exact
bytes, status, event, and worker trace. The existing factory and queue
identity policy remains experimental. The public contract for event markers
is described in [Microsoft's EnqueueSetEvent reference](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/dstorage/interfaces/idstoragequeuex1/methods/idstoragequeuex_enqueuesetevent).

```sh
cargo test --locked -p xenora --test guest_dstorage_events
cargo test --locked -p xenora-loader --lib services::dstorage_identity::
cargo test --locked -p xenora-streaming --test dstorage
```

## Compression slice

Each request is independently decodable. The host model currently supports:

- uncompressed bytes with exact source/destination size equality;
- RFC 1950 zlib and RFC 1951 raw DEFLATE through the existing bounded decoder;
- raw LZ4 blocks through the existing bounded decoder;
- one complete LZ4 frame through the safe-Rust frame decoder;
- a tiled GDeflate stream through Xenora's existing scalar CPU decoder.

The LZ4 frame decoder validates the public frame magic, descriptor version,
reserved bits, block-size code, optional content size, header checksum,
independent or linked block history, uncompressed blocks, block checksums and
content checksum. It rejects dictionaries, concatenated frames, skippable
frames, trailing bytes, malformed blocks and truncation. Input is capped at
128 MiB and output at 64 MiB. Compressed file offsets must be 16-byte aligned,
matching the public console-facing compressed-input rule. LZ4 frame support is
a Xenora host middleware addition, not a claim that it is a built-in Xbox
DirectStorage compression format.

For `Compression::GDeflate`, a valid stream must decode to the exact
requested byte count. A valid stream with a different decoded size produces
`StorageFailure::SizeMismatch`. A malformed stream carries the decoder's
error through `StorageFailure::GDeflate`. The path works in both inline
and asynchronous host factories. The tests decode a memory request inline
and an aligned file range asynchronously, comparing every returned byte with
the original vector's plaintext.
[Public format description](https://github.com/microsoft/DirectStorage/blob/main/GDeflate/GDeflate/README.md)

Zstandard, GPU destinations, custom decompression callbacks, descriptor
arrays, and hardware decoding remain outside this host queue's contract.
Guest DirectStorage has its own decoder and request formats.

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

The host factory has a Rust API. Guest work uses a separate experimental
service with synchronous submission. Authentic Xbox interface layout, GPU
destinations, real title assets, and commercial or console compatibility
remain unverified or unsupported.
