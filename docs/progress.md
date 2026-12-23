# Engineering progress

Xenora is an experimental research project. Verified work is restricted to
independently authored synthetic programs and shaders; commercial game
execution and authentic Xbox startup are unsupported. Progress is measured by
reproducible tests, not by estimated game compatibility percentages.

## Reading the progress graphic

- **Decoded forms** counts rows marked decoded in the [status registry](status.toml), out of all rows in that reviewed gfx1030 instruction inventory.
- **Accepted Metal forms** counts rows with accepted native fixture readback, over the same inventory. See the [form-by-form results](shaders/instruction-coverage.md) and [implementation checkpoint](testing/phase-02-baseline.md#implementation-checkpoint) for class A evidence from Apple M5.

## Feature status

<!-- status:features:start -->
| Feature | Target | Implementation | Correctness | Hardware | Evidence | Limits |
| --- | --- | --- | --- | --- | --- | --- |
| native-compute | arm64 macOS | implemented | initial-native-suite-passed | verified on Apple M5 | A | Trusted MSL with bounded word buffers and an original native offscreen rendering test on Apple M5. |
| synthetic-gfx1030 | gfx1030 Wave32 | three-fixture-demo-implemented | three-way-output-passed | verified on Apple M5 | A, B | Synthetic memory contract, statically resolved forward control flow, exact positive normal FP32 only. |
| guest-graphics-path | arm64 macOS | implemented | guest-frame-readback-passed | verified on Apple M4 | A | One instance per textured or indexed draw (a flat non-indexed draw of any positive instance count draws the image of one instance; zero instances draw nothing), a float4 position per vertex at the bound stride plus an optional float4 texture coordinate for a textured draw, R8G8B8A8 render targets and textures of at most 64 by 64 pixels, a point sampler with clamp addressing, and synchronous draw execution and readback. Flat, textured and indexed draws are triangle lists. Constant buffers, upload and readback heaps, render target views and depth views are not yet exposed to the guest. |
| guest-cpp-path | arm64 macOS | implemented | guest-cpp-program-passed | not-applicable | A | The hosted program uses the Itanium C++ ABI guard services for thread-safe function-local statics. C++ exceptions and stack unwinding are not implemented and are not exercised; the program is built with -fno-exceptions and -fno-rtti. One worker thread, one guest at a time under the deterministic cooperative scheduler, and a bounded command-line and file environment. |
| guest-audio-path | arm64 macOS | implemented | native-guest-audio-suite-passed | verified on Apple M1 Max | A | Bounded Windows audio interfaces and codecs; no effects, capture, XMA decoding, physical waveform measurement or Xbox execution. Independent acceptance remains pending. |
| xbox-execution | Xbox Series X\|S | unsupported | untested | unverified | U | Game execution, proprietary guest containers and full guest execution-mask divergence are unsupported. The console launch ABI is unknown. |
<!-- status:features:end -->

## Reproduce

Run on native Apple Silicon with Rust 1.100.0, Xcode 27.2, Python 3.11 or later and LLVM 23.1.6. The verified host was Apple M5 with macOS 27.3. Metal's safe and precise compile options must be available. Use up to four Cargo jobs total across at most two builds, one GPU workload and one fuzz or mutation campaign at a time. The final checkpoint used two Cargo jobs.

```sh
export CARGO_BUILD_JOBS=2
scripts/bootstrap.sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace
scripts/assemble-fixture.sh --check
LLVM_BIN="$(brew --prefix llvm)/bin" cargo test --locked -p xenora-decoder --test gfx1030 -- --include-ignored --nocapture
scripts/test-gpu.sh
scripts/demo.sh
scripts/audit/native.sh
scripts/audit/claims.sh
scripts/audit/dependencies.sh
```

The independent CPU validation tests are part of the workspace. The native suite and optional LLVM oracle run separately so CPU-only CI can report them accurately. Final local logs are under ignored `artifacts/`. Keep the historical lab and candidate logs separate.

## Known live-run blocker: guest graph freeze (123 outstanding)

Live title runs still stall at startup with the guest graph owner's
outstanding count (+0xb0) stuck at 123 and the milestone draw counter
at 0: main submits an empty graph before the builder thread fills the
node list, then parks on the graph latch. Present frames do advance
on other threads, so a moving picture is not evidence the graph
dispatched. The releaser no-repeat fix (wr58) did not change that
ordering; an env-gated transitive-tier pick cap
(`XENORA_TRANSITIVE_CAP`, default off) is under A/B test (wr59
pending). Static analysis (2026-12-14) shows the main-init gate byte
is a lifecycle-state resting value, not a builder-completion flag,
and the empty submit is by construction on a freshly created object;
real dispatches come from other submit callers whose fill never
lands in Xenora. The stall-breaker that fabricated semaphore tokens
is default-off and inert for object waits by design — fabricated
wakes caused empty-slot faults (wr26/wr35) — pending a lost-post
root fix. No fix is claimed; synthetic-fixture passes are not
evidence against this blocker. Re-measure at HEAD before quoting
these numbers.

Prevention invariants for this class: forced tokens never default-on,
never into timed or object waits, never into ring-ticket waits; a
nonzero-but-plateaued outstanding count must alarm (the existing
latch-stall detector only fires at zero); modeled graph edges must
never be silently zero-filled; changelog "fixed" wording for this
freeze requires a live A/B at HEAD showing outstanding below 123
with presents advancing from dispatched work.

### Splash pump gate trace (2026-12-16, diagnostic evidence)

The splash driver (`0x14081b270`) runs its pump (`0x142237ba0`) only
while the skip byte at guest `0x14684841e` reads 0. Pump gate 1
(`0x14293f1e0`) requires key `0xdf7b0ec5` to be present in the hash
table held at `[mgr+0x2b0]` (cap 2, bucket stride `0x110`); gate 2
additionally requires the `[mgr+0x2a0]` object's state query to be
nonzero. Live EA watches (deterministic heap addresses under the
windowed DBT config: mgr `0x1c0156f290`, table holder
`0x1c011c6a30`) show the table receives exactly four payload inserts
at init (keys `9f62d512`, `aee74b7d`, `a137ced5`, `c1fa30c2`) and
`df7b0ec5` is never stored, so gate 1 fails every frame and the pump
body never runs. The manager holder is built once by
`0x14293ee20`/`0x14293efb0` from the name `packcache:/install`
(→ `packcache:/install.dat`) held in the string global at guest
`0x147bb4f48`; the audio mount chain in the driver tail
(`0x142237d50` → `0x141df7a90`, decoded path
`audio:/Core.Metadata.rpf`, then `audio:/config/packlist_rel.txt`)
does run and the audio singleton is created, but its registrations
do not insert `df7b0ec5` into this holder. The per-key activation
triples for the sibling keys in the static array at guest
`0x1463011c8` all gate on the same presence check, and the
`df7b0ec5` activator (`0x141d77d90` → `0x14292d220`) additionally
requires the key to already be present in the holder. Forcing the
skip byte to 0 (`XENORA_FORCE_INTRO_SPLASH=1`) does not change the
insert count; neither does leaving it natural. Root cause of the
missing fifth registration is still open (evidence class L:
repeated live traces, no fix claimed). Next steps: trace which
registration adapter should insert the fifth entry and why its
found-object resolution or caller never fires, and confirm the
`packcache:/install.dat` contents Xenora delivers match the
archive bytes. Follow-up same night: the driver helper's phase
sync (`0x1423ca960`) is *not* early-exited — the activation
registry global (`0x149c3b740`) is populated once at startup and
its state word leaves `-1` — but its phases poll phase semaphore
handle `0x774` (global `[0x14a210cf8]`, created by `0x145ca7b50`
alongside siblings) with zero-timeout waits thousands of times
without a single release in any traced run. The blocking-wait
stub for that handle is `0x1423ceeb0`; its only direct caller is
the phase-completion path at `0x1423cf730` (fn `0x1423cf6a0`,
called from the splash-driver caller at `0x1408126a2` and from
`0x1421b7570`). The five phase semaphores are created by
`0x145ca7b50` via `CreateSemaphoreExW` (`0x141662430`); guest
`ReleaseSemaphore` call sites exist only inside generic CRT lock
wrappers (`0x1455e8xxx`), so the cf8 release must come through a
vtable/CRT-mediated caller that has not been identified. Which
producer should release the semaphore (and which Xenora service
return it hinges on) is the next trace target; it is likely the
same dispatch supply break as the graph freeze above, seen from
the other side.

Later the same night (evidence class L): the release side was
identified and the preceding paragraph's "never released" claim is
superseded. The sync-step function `0x1423cefe0` releases
`[ctx+0x30]` through the `ReleaseSemaphore` thunk `0x144daa220`;
its TLS-guard branch at `0x1423cf1e6` is an init path (sets the
guard byte at TLS `+0x1440`, allocates the per-thread object at
`+0x1438`, resumes the body), not an early exit, and live traces
show it executing on the pool thread (`0x613f…`) and releasing the
phase semaphore (handle `0x774`): the `XENORA_WATCH_RIP_RCX=0x774`
filter caught four releases from that thread. The factory gate
sequence in `0x142236c90` was also decoded in full: gate 1 failure
writes skip byte 1, gate 2 failure writes 0, and the
`0x141d4f770`/`0x141cfae80` pair result becomes the byte. On the
registration side, the holder fill source object
(`0x1c014d0200`) carries six entries; the register loop
(`0x1400f2280`) resolves each entry key in the source slot array
(`0x144da2640`), gates on the resolved slot's byte `+8`
(`0x144da25d0`, whose mode bit is a constant in the static table
at `0x1465a0f60`), and calls the typed insert
(`0x140294130`). Interpreter PC-watch traces then showed the
resolver predicate never skips an entry (no unresolved-default
hits, every iteration reaches the insert call). The six entries
are five of type 16 and one of type 12 (type byte at subobject
`+0x1c`); their resolved slot tags are all in the accepted
ranges (type-16 slots `0x75`, type-12 slot `0x07`), so the typed
insert's tag checks pass for all six as well. Only four of the
six produce holder payload inserts, which localizes the drop
inside the type-16 worker (`0x14407d310`): it enumerates child
objects through vtable calls and recursively registers them,
gated by a predicate on the holder descriptor fields
(`0x145223cb0`). Whether the missing `df7b0ec5` payload is a
child that enumeration never yields, or belongs to a silent
registration adapter outside this fill, is the open trace.
Follow-ups the same night narrowed it further (evidence class
L): interpreter PC-watch shows the worker's child enumeration
(`[obj]+0x18`) returns null on every iteration, so the four
payloads come from the cursor builder (`0x14037bd30`) itself;
its internal second lookup (`0x14037bf5e`) fires exactly four
times against the C entries — matching the four payloads. The
first type-16 entry never reaches that lookup: its child-table
header count reads `<= 0` (slot-offset ladder
`0x00,0x10,0x20,0x30,0x40,0x50` over descriptor base
`0x1c015b5490`, count at `[child+4]`), while entries 2–5 read
positive. The type-12 entry's resolved slot (index 15) carries
tag byte `0x05`, which its block accepts; its wrapper
(`0x144f83540`) then takes the mode-0 fallthrough (subobject
byte `+0x1d` = 0, no mode bits in the static table at
`0x14659e6f0`) into a recursive register call against
`holder+0x50`, which produces no payload at the outer bucket
array in Xenora. A DBT RCX-filtered trace (w49) confirms the
type-12 wrapper entry itself fires with the C holder as
argument, and no payload store follows it — all four bucket
payloads precede it in log order — so the recursion either
registers nothing or registers only into the inner holder,
whose bucket array receives no store-helper payloads either
(w47).
The silent adapters (`0x14289edf0`, `0x14407db10`,
`0x14407df50`) and the `df7b` activator chain execute zero
times under the interpreter, so they are not the missing path.
Open: why entry 1's child header has a non-positive count in
Xenora (source construction from the delivered `install.dat`
bytes is the prime suspect; child-header stores are being
watched next). Child-header stores show the builder
(`0x142157654`) compacting 0x28-byte records in place; the
count dword at `0x1c015b5494` is last written by a copy of a
zeroed source record, and the builder's source buffer is
static PE `.data` (guest `0x1468f6a52`, length `0x1262` in the
relevant call), not a guest-file delivery — so entry 1's zero
count may be faithful to the image, which would put the
`df7b0ec5` registration after factory time rather than in this
fill. A source-range watch (w50) confirms the only stores to
that buffer before the relevant builder call are the builder's
own record-copy stores (cumulative offsets at record `+0x1c`);
no host or guest service writes the source first, and the
builder's copy loop is what zeroes child 0's count field from
the transformed record. Entry 1's zero count is therefore
faithful to the static transform, and the missing payload
belongs to the type-12 recursion or to a later phase-path
registration (the sync-step worker enumeration, which returns
null on every iteration in Xenora). The type-16 worker's enumerator (case 3,
`0x144ff08a0`; next-method `0x14074c9c0` → `0x14074c9e0`)
keys its child availability on a count dword at an
`[entry+0x10]`-derived holder offset, which reads zero for
the C entries in Xenora; whether that count is populated by
a service Xenora answers differently is the next trace.
Inner-holder watches (w46/w47) then showed the `holder+0x50`
inner object's slots are written by host memcpy during the
builder pass (no guest stores precede their first reads), and
the array at inner `+0x18` (`0x1c0153a0d0`) is builder output
records (stride `0x30`, hash-like dwords), not a bucket array:
no store-helper payloads and no `df7b0ec5` bytes land there
during the fill. So the type-12 recursion's missing payload
is not simply filed under a different bucket base. On the graph
side, linker (`0x141903010`) callers census to the builder
flag-walk cluster at `0x141ecb4c2`…`0x141ecbe0d` plus thunks at
`0x140146e3a`…, and owner-global (`0x149844898`) references are
submit/init calls only; no writer of the owner
dependency-source fields was found in that census, consistent
with the earlier finding that the dep-append path never fires
for coupled nodes.
Decoding the enumerator (`0x1409305d0` case 3 →
`0x144ff08a0`, next-method `0x14074c9c0` →
`0x14074c9e0`) shows it searches a holder hash table by
bucket/tag derived from a murmur-style classifier
(`0x145493220`) over the entry object's header bytes, and
returns null when no bucket matches — which is every
iteration in Xenora. Watching the enumerator target objects
directly (w51) shows entry 2's enumerator does run its search
(count dword `0x17b0` at `[entry+0x10]`, classifier byte loads
fire), so the null comes from the bucket/tag comparison
inside `next()` itself, not from an empty count gate. Bucket-tag
watches (w52) show the classifier bytes are `0x0b`/`0x07` and
its table is the outer C bucket array itself (tag bytes `0x80`
empty, `0x12`/`0x55` occupied), so the search runs but matches
no bucket slot for the C entries. The bucket computation
(`0x144da9e60`) is a plain `base + stride*index` with no
masking, and the only bucket loads observed in Xenora land on
outer buckets 0/1, so the C entries' computed buckets either
probe the outer table at indices holding other entries' tags
or fall through the probe loop without a match. The register
holder enumeration (`0x14553b9c0`) walks a source linked list
(`+0x8` next, `+0x6c` holder offset), so the type-12 recursion
against `holder+0x50` registers into offset-derived holders
whose bucket bases are never initialized in Xenora (inner
`+0x38` reads `0xd840`, not a bucket pointer), consistent
with no payload landing anywhere watched. Interpreter watches
(w54) then showed the recursion register call itself is not
dropped: its head predicate passes (`source+0x74` word 0 equals
the descriptor word), its holder enumeration yields the single
recursion-source object (`+0x6c`=0, `+0x8`=0), and all five
entries go through insert and return — but with zero payload
stores. The five entries' sub-objects are static records
(keys `d4c31b22`/`faefc11d`/`a0555ca9`/`4b621302`/`b0a4da95`,
types 6/6/0/15/13; w55/w56): none carries `0xdf7b0ec5`, and no
such dword exists in that descriptor page. The wrapper's
descriptor lookup (`0x144f83720` → `0x144e95640` over the table
at `*cursor[+8]`) in fact hits in Xenora (w57: found-record
store at `0x154e95675`), and the recursion resolver
(`0x144da2640`) finds a record for every entry, in entry order.
Their inserts nevertheless store nothing into the outer
buckets: their holder is the inner object at `C+0x50`, not the
outer table gate 1 searches, so the recursion cannot supply
the missing outer `0xdf7b0ec5` payload regardless of its
record tags (still unobserved). Decoding the enumerator
completion path (`0x14074c9e0`) shows the four payloads are
its sign/tombstone insert stores (tag bytes `0x12`/`0x7d`/
`0x55`/`0x42` = the four observed keys masked to 7 bits; w52),
one per entry 2–5, after which that call returns the slot
object to the worker (`0x14407d310`). Xenora's `memcpy` service
bounce-buffers through a host buffer (overlap-safe), ruling
out copy-overlap corruption of the builder output. A paired
PC-watch comparison of the cursor builder
(`0x14037bd30`) under both engines (w60 interpreter,
w61 DBT) then showed identical branch behaviour: 26 builder
calls in each (insert type-16 entries 26/26, tag-0x75 path 5,
tag-0x73 path 21, tag-0x71 path 0), and entry 1's tag-0x75
count load (`0x14037be6a`) executes in both engines reading
0 — the earlier interpreter EA-watch absence (w59) was a
watch-range artifact (the child object sits at a different
EA under the interpreter), not a divergence. Entry 1's zero
count is therefore guest-faithful static data produced by
the builder in both engines, not a mistranslation. The
df7b activator chain is likewise circular as decoded
(`0x141d77d90` → `0x14292d0b0` requires the key in C with
`record+0x24 != 0`; `0x14292d220` inserts into A2 table 1
only after re-checking membership in C), so no later
activation path can create the first outer payload either.
The four payloads therefore come from the cursor builder's
own resolved-object path, one per type-16 entry 2–5, and
the factory-time absence of `0xdf7b0ec5` is by design in
the guest data: the registering path (worker child
recursive inserts are inside the same 26 builder calls and
produce no fifth outer payload in minutes-long watches) is
still unidentified, as is why gate 1 fails on this build
while the splash presumably proceeds on console. A
three-minute DBT watch (w62) then verified the holder
identity live: the mgr global is stored once
(`0x152236dda` → `0x1c0156f290`), gate 1's holder
(`rcx=0x1c011c6a30`) is byte-identical to the factory
register holder (hit 2 `r8=0x1c011c6a30`), and over the
whole run the outer buckets receive exactly the four
factory payloads (sign-insert tag stores ×4 at
`0x15074cb5c`, payload-pointer stores ×4 at
`0x154f836a0`, EAs `...ab8/ac8/bc8/bd8`) and nothing later —
no deferred path inserts into C within three minutes. A
caller census of the payload store helper
(`0x144f836a0`: wrapper mode-5 sites plus eight generic
registration-idiom sites) shows no phase-specific inserter,
and the phase consumer (`0x1423cf6a0`) itself contains no
insert calls (it resolves and waits on the phase semaphore;
its helper decodes the service name "GPU Loc Sig"). The
worker loop predicate (`0x145223cb0`) is signed
(`edx > ecx` signed, or `ecx == 0`): with the builder's
`[cursor+0x38] = -1` default it exits exactly when the
child count is 0, which is entry 1's case in both engines.
The pump itself (`0x142237ba0`) was then decoded in full:
gate 1 → gate-2 wait loop (callback + `0x1407dd440` + sleep
100) → `d4f770` → `cfae80` (A.v+0x58, state∈{8,9}) → state
pair `cf50` (A.v+0xb8 query) and `f1b0` (tail to A.v+0x30,
A-table state lookup returning entry+0x34 or default 1 when
the key is absent), with terminal success at state==8, a
wait loop while `(state & -4) == 4`, and `0x1422367a0(state)`
otherwise. Every A-state query sits behind a C-membership
gate (`d4f770` searches C first and only then tail-calls
A.v+0x50; the activator's `d0b0` likewise), so in Xenora the
A-state band is unreachable: a live trace (w63) with the
verified identities (mgr `0x1c0156f290`, A `0x1c015ad090`,
C `0x1c011c6a30`, key `&0x1563011e4`) shows `d4f770` firing
once with exactly those arguments and failing at the C
search, while `c620`/`f1b0`/`cf50` record zero executions
in over two minutes. The A-state premise therefore cannot
be the first-order cause here: it is downstream of the same
missing `0xdf7b0ec5` outer payload, and the registering
path remains the open question. The A table itself is
initialised live (cap=2, base=0x1c015b1e60 via
`0x141ce7390`), and its insert/search helper
(`0x14293d970`) fires exactly four times during factory
fill (w64), each time with one of the four C payload keys
read directly from its C bucket slot (`...ab0/ac0/bc0/bd0`)
— i.e. a C→A sync driven by A.v+0xb8 (`0x14293d040`, the
`cf50` target) registers each factory payload into A. The
static `0xdf7b0ec5` key cell is loaded exactly once in the
whole run (by `d4f770`'s own C search), so no A-side path
ever sees the df7b key either. `cf90` (the C search behind
`d0b0`) returns the validated slot payload pointer
(payload vfunc-0 predicate with magic `0xa5b5ecb4`), whose
`+0x14`/`+0x24` fields the activator then checks. The
missing fifth payload therefore remains missing at every
stage: C fill, C→A sync, activator, and pump. Enumerating
every builder invocation live (w66; `0x142157654` fires
over 100,000 times across all subsystems, first calls
dst `0x300380000` len `0x1e8`, the C-relevant dst
`0x300390000` len `0x1262` from the same static source,
then `0x300460000`/`0x300470000`/`0x3004a0000` and
pool-stack buffers) shows the pass that writes entry 1's
child header ends with the count dword zeroed by an
8-byte store spanning it (`0x152157eb8` at `...5490`),
the cursor builder then reads 0 there, and no later
builder pass writes a nonzero count to that address —
the second-pass rescue hypothesis is dead. The builder
callers are the thunk at `0x14025d6c1` (forwards
registers, prepares stack args) and `0x1421587fa`. The
splash driver itself (`0x14081b270`) was then decoded in
full: it stores its context, calls `0x1421b7a40` and
`0x14222d390(2)`, then reads the skip byte via
`0x141c1ace0` (a one-instruction getter for
`0x14684841e`); when set it skips the pump block entirely
and runs only the tail — activator/audio mount
(`0x142237d50`), `0x1421b8960`, and `0x140813660` which
stores state 3 at `[ctx+0x12]`. Live (w67): the skip byte
is stored once at factory (`0x152236d72` → 1) and loaded
every frame, the pump entry never fires, apply/lookup run
at registration (≥8 hits each), and node eb0's body thunk
never enters — while arm/dispatch-node DBT zeros are
inconclusive (tail-chained block entries are missed by
DBT watch-rip; interpreter counts from earlier segments
stand: arm once at init, dispatch-node decrementing
`cb` from 0). Arm (`0x14500a0f0`) copies
`cb=[node+0xc9]` per node; lookup (`0x14258d750`) zeroes
`[node+0xc9]` at alloc; no writer of a nonzero value has
been found in the linker or stamp paths, and the owner
dep-source fields (`+0xc`/`+0x10`) feeding submit classify
have no identified writer either (owner-global rip-ref
sites are per-node registration thunks). A disp32 census
for `+0xc9` stores (176 candidates, filtered to the graph
cluster) then found the two writers: cb-init
(`0x140056c50`, sole caller validator `0x144e898cf`:
`[node+0xa8]=[node+0xb0]=[[node+0x10]+0x18]`,
`[node+0xc9]=byte[dep_source+1]`, `[0xc8]=[0xca]=0`) and
the refill helper (`0x144e7f7f0`, sole caller the
completion-propagation loop at `0x144e7f69b`: increments
`[node+0xca]`, and at threshold copies
`[node+0xb0]` to `[node+0xa8]` and sets
`[node+0xc9]=byte[dep_source+1]`). Both therefore depend
on dep-source state (`[node+0x10]` descriptor /
`[node+0xb0]`) that the apply fn (`0x14183e4d0`) only
populates when `desc[0] != 0`; eb0's descriptor has
`desc[0]==0` in Xenora (its `fn50` is the default stub),
so neither writer can ever set its `c9`, dispatch-node
wraps `cb` `0→0xFF` forever, and the activation chain
downstream of eb0 (handler → init → registrar/validator →
cb-init) never runs. The divergence to chase is now
eb0's descriptor at apply time, not the counters. Apply
(`0x14183e4d0`) was then decoded in full: with
`desc[0] != 0` it calls `desc[2]` as a function on the
aligned node and copies fnA/fnB/fnC to
`[node+0x50/+0x58/+0x60]`; with `desc[0] == 0` and
`fnA != 0` it stores fnA at `align16(node+0xf)`, the
default stub `0x14095eb60` at `[node+0x50]`,
`0x145220e00` at `[node+0x58]`, and zeroes `[node+0x60]`.
The eb0 thunk (`0x145b465d0`) builds desc[0] as a nonzero
stack pointer with fnA=`0x1421b8eb0`, so the zero must
arise in builder `0x141c86590`'s handling (it ymm-copies
the 32-byte descriptor to a stack local, calls lookup,
inlines dep-append, copies readiness masks, and calls
apply further down — that call site is not yet decoded).
An interpreter confirmation run (w68) stalled before
registration (presents=1, driver called once) and is
inconclusive for arm/dispatch counts; earlier interpreter
counts stand. Builder `0x141c86590` never calls apply: it
ymm-copies the thunk descriptor to a stack local, calls
lookup, inlines dep-append, copies readiness masks, and
returns the node. Apply's only two direct callers are
lookup (`0x14258da96`, desc = its own 32-byte ymm copy of
the builder local, `desc[0]` preserved) and the flag-walk
(`0x14183e3f0` call at `0x14183e471`, stride `0x7d0` over
the table at `[owner+0x428]`, desc[0] = &stack struct,
also nonzero). Both therefore pass nonzero `desc[0]`, so
the defaults path that eb0's stub fn50 implies cannot be
reached from either caller as decoded — either dump
node 87 is not the eb0 thunk's node (registration order
≠ address order), or a third apply path (indirect/tail)
exists. That identification needs a live apply-args trace
keyed on hash `0x8512cc92` before any fix is attempted. A
live DBT trace (w69) then showed the eb0 thunk firing
exactly once (owner `0x1c086766a0` in rsi) and apply's
first eight hits walking indices 0–7 with a constant
descriptor stack address (`0x20000fc40`) but varying
owner arrays in rcx — sequential registration across
graphs, so eb0's apply is far past the printed cap. A
follow-up stack-descriptor watch (w70) flooded the VA
cap on CRT lock-frame traffic at the same stack depth
before any apply desc load was captured, and its RCX
filter targeted the wrong graph's array. The eb0 node
identity and its apply desc[0] therefore remain
unobserved; the discriminator that will work is a
filter on the splash owner's nodes-array base
(`[owner+0x40]`, value still to be captured in-run)
combined with a narrow desc-cell watch. Capturing
`[owner+0x40]` in-run (w71) then showed lookup reallocs
the nodes array on every insertion (stores at
`0x15258d8ac`: `0x1c0145bfe8` → `0x1c075b4fa0` →
`0x1c01551230` → …), so no single RCX filter value can
isolate splash applies; the final array is
`0x1c07c23180` with count `0xf9` at `[owner+0x3c]`.
Stack-cell VA watches for desc[0] (w72/w73) both flooded
the 100k cap on CRT lock-frame traffic at the same stack
depth within seconds, before any apply desc load — the
stack-address approach is unusable at this depth. The
viable discriminator is interpreter per-instruction
PC-watch at the apply desc[0] load (`0x15183e4e8`),
correlated in log order with the eb0 thunk entry
(`0x155b465d0`, fires once), which has no flood problem.
Both follow-ups were inconclusive (w74/w75): the
interpreter run stalled before registration (pool
builder-transform threads still stepping at bucket 192,
presents=1 — interpreter scheduling variance, earlier
interpreter counts stand), and the DBT run with a 3M VA
cap on the desc[0] cell flooded on lock-frame traffic
enough to slow the guest itself (only bucket 2 of [fps]
telemetry by kill time, zero apply desc loads captured;
its inherited RCX filter also suppressed all apply/thunk
register lines). The eb0 apply desc[0] remains unobserved;
the viable discriminator is now interpreter PC-watch on a
run base that reliably reaches registration (w60-class,
which reached cursor-builder calls by bucket 49) with the
thunk/apply/desc0 PC set, accepting interp variance by
retrying until registration PCs fire.
Follow-up the same night (w76/w77, evidence class L)
resolved the eb0 identity question with a new keyed
diagnostic: watch-rip register printing gained an RSI
filter (`XENORA_WATCH_RIP_RSI`, the apply entry carries
the node hash in RSI) and an env-gated R8 dereference
(`XENORA_WATCH_RIP_DEREF_R8=1` prints the four descriptor
qwords at each printed hit), plus an env regs cap. Live:
the eb0 thunk fires once; its apply is hit 180 with
index `0xb3`, hash in RSI, node `0x1c0872cf10`, and
descriptor words `[0x20000fd57, 0x1521b8eb0, stub, stub]`
— `desc[0]` is nonzero, so the earlier inference that
eb0's descriptor zeroes in Xenora (and with it the
cb-init/refill dep-source dependence for eb0) is
superseded. A VA watch on the node's fn50/fn58/fn60
cells then showed apply storing the correct values at
`0x15183e4ff/507/50f` and no later store overwriting
fn50 in the observed window. Dump node 87 is a different
node (`0x1c08720930`, `ce=0x71`, stub fn50); the eb0 node
is present in the owner hash table (slot 18) but absent
from the 115-node submit vector at `[owner+0x88]`, and
14 vector nodes carry the stub fn50 by design. The open
question moves to dispatch supply for the hash-table
node: how its body is reached when submit/classify walk
the vector, given `cb`/`c9` read zero, arm ran once at
init, and the dump's node fields (`ca/cb/cc/cd`) are all
zero. Next trace: VA-watch the eb0 node's c8..f8 field
range together with arm/classify/dispatch-node counts
on a run that reliably reaches fill.
A field-range VA watch on the eb0 node (`+0xc0..+0x100`,
w78) then showed post-apply stores only to `+0xdc`
(hash), `+0xd8` (builder flags), `+0xf6` (linker,
×2 at `0x1519030aa`), `+0xc8`, `+0xe1/+0xe2` (stamp),
and `+0xce` — and no load or store of `+0xc9/+0xcb/
+0xcc/+0xcd/+0xf0` after lookup's zeroing: in the DBT
window arm never visits the eb0 node (it would load
`c9` and store `cb/cc/cd/f5`), dispatch-node never
decrements its `cb`, and classify never reads its
readiness fields. Watch-rip counts for arm/classify/
dispatch-node/executor/eb0-body are all zero under DBT,
but dispatcher-entry zeros are inconclusive for chained
entries, so the next discriminator is DBT block-entry
PC-watch at those entries (fires on chained entries
too; w61 matched interpreter counts with it). That
DBT PC-watch run (w79) then reproduced the interpreter
map: arm 3×, submit body 1× (after fill, followed by
the classify burst), classify visit 115×, dispatch
127×, executor 120×, dispatch-node 44× — and eb0 body
thunk still 0×. So the vector machinery runs once on
the filled graph while the hash-table eb0 node (absent
from the 115-node vector) is never dispatched; its
body is the root dispatch that never happens. The
arm hits in w79 land after the w78 field-watch window,
so the w78 "arm never visits" reading is
window-limited. Next trace: PC-watch the activation
chain entries (handler/init/registrar/scan/validator/
cb-init) under DBT to confirm they stay at zero, then
identify which pool-slot enqueue should carry the eb0
body. The activation chain is now confirmed zero under
DBT PC-watch as well (w80: handler, tail initiator,
init, ctor, registrar wrapper/insert, scan thunk/scan,
validator, cb-init all 0 hits past the submit burst,
eb0 body control also 0). The submit-vector writer was
then identified live (w81): vector base stores at pc
`0x150143d3c` (×8 grow), cap at `0x150143d35`, count at
`0x150143f97` (×115, final `0x73`), all inside finalize
fn `0x140143bb0` (no direct callers; indirect entry),
which iterates `[owner+0x40]` (count `[owner+0x3c]`) in
dep-source groups (`[owner+0xc]` count, `[owner+0x10]`
array, per-group word at dep object `+0xa0`) and appends
a node to `[owner+0x88]` only when its slot dep count
(`[slot+0xf08]`) is zero, its dep-source object is null,
and `[node+0xe0]` is zero; otherwise it takes the dep
path (`incb [node+0xc9]` sites at `0x140143d6e`/`df5`)
and never appends. Eb0's exclusion gate is the remaining
question. A first field-watch attempt (w82) is invalid
evidence and is discarded: that run's heap shifted
(owner `0x1c086761a0`, eb0 node `0x1c0872cad0` vs the
w76-w81 lineage `0x1c086766a0`/`0x1c0872cf10`), so its
baked VA ranges watched the wrong addresses — apply-line
node addresses must be re-verified in every run before
trusting a field watch. The rerun (w83) keeps the w81
config shape (no PC-watch) with the eb0 field range and
owner dep cells. That rerun (w83, lineage addresses
verified from the apply line) caught the finalize burst
processing the eb0 node live: `[owner+0xc]` reads 0 and
`[owner+0x10]` is null throughout (×249 loop-top loads),
the node's `+0xd8` bit7 reads 0 and `+0xe0` reads 0, and
the dep-loop increment at `0x150143df5` fires twice on
`+0xc9` (0→1→2, matching eb0's two linked deps
`0x9384e45e`/`0x2f4335a5` from its thunk); arm then reads
`c9=2` and sets `cb=2, cc=2`. After arm, no dispatch-node
decrement ever touches eb0's `+0xcb`. Neither dep node is
in the 115-node submit vector either (verified against
the dump segment), so eb0 sits at the end of a dep chain
whose roots are vector nodes; the break is in completion
propagation from those roots down the chain. Next trace
(w84): field watches on both dep nodes plus eb0, looking
for their `c9` increments, arm `cb` sets, and dispatch-node
decrement pcs. That trace (w84) showed finalize giving
dep A (`0x9384e45e`) `c9=1` and dep B (`0x2f4335a5`)
`c9=4`, arm setting their `cb` accordingly, and exactly
one dispatch-node decrement in the whole window — on B
(`cb 4→3` at `0x154e53893`, line 31237) — with none on A
or eb0. Completion propagation (`0x144e53c30`) appends
the completed node to owner-ctx queues and, when its
flag arg is set, walks `[node+0x78]` dependents
decrementing each dependent slot's pending word at
`+0x8`; the chain stalls between the vector roots'
completions and the A/B/eb0 pool slots. Next trace
(w85): propagation/executor/dispatch-node entry
registers with the raised regs cap, alongside the same
field watches. That run (w85) showed propagation
firing 126× from executor completions of vector nodes,
but with its dependent-walk flag (`r8b`, set from
`[rsp+0x30] != node+0x68` in the executor) set in only
8 of 126 calls; executor entry `rcx` values are vector
nodes only. Its baked VA ranges again missed the shifted
heap layout of that run (eb0 node `0x1c0872d020`, dep A
`0x1c086ed1f0`), so w85 field sections are discarded as
node-specific evidence — the register-level propagation
statistics stand. Heap layout shifts between otherwise
identical launches (w82, w85) mean every field watch
must re-verify the apply-line node address before its
data is trusted. A verbatim-config long run (w86) checks
whether the dep chain completes given more wall time.
It does not (w86, lineage verified): ~6 minutes past
the burst the counters are frozen exactly as in w84 —
B `cb=3` after its single decrement, A `cb=1`, eb0
`cb=2`, no further dispatch-node touches, eb0 body
still zero. The stall is therefore not a timing wait:
the remaining dep completions never propagate to the
A/B/eb0 pool slots in this layout. Next trace target:
the pool-slot objects themselves (slot pending word at
`+0x8`, dependent list at `+0x78`, count at `+0x72`)
for the flag=1 propagation calls, to see which
dependent slots their walks decrement and why the
A/B/eb0 slots are not among them.

The next run (w87) resolved the executor's own decision points
from static decode instead of another field watch. The completion
path of the executor (`0x140063cd0`) compares its fourth argument
against the address of the completing node's `+0x68` field, and
only when the two agree — the direct-dispatch call site
`0x144eaa040`, which passes `node+0x68` — does it test `+0xd8`
bit 3 and, when set, walk the `+0x72`-entry list at `+0x78`
issuing `lock inc word [entry+0x8]`. The two other call sites
pass zero (`0x14256fe07`, the wake path) or a pointer to a
returned word (`0x1425703aa`), so they can never take that
branch. The propagation call (`0x144e53c30`) decrements the
same `+0x8` word only when its own flag argument is set. This
explains the 8-of-126 flag statistic measured in w85 without
invoking a mistranslation: most completions arrive through the
wake path by design.

w87 also produced the first end-state picture of a stalled run
that reaches the job graph. The job-graph table dump
(`ctx=0x1c08671620`, 70 occupied slots) reports every node with
a zero remaining-dependency count and state `+0xf0 = 2`
(armed): `total=70 ready=70 stuck=0`. The pool object at
`owner+0xb8` simultaneously reports an unallocated work queue
(`qcap=0 qcnt=0`) with `st1850=1` and `claimed_cnt=0`, and the
frame counters show black presents (`presents=2685`,
`draws=8050`, `bink_open_calls=0`, `splash_ptr=0x0`) on the
present-resolve texture route with `genuine_draw=true`. So at
this point no node is dependency-starved; the armed nodes are
never enqueued into the pool queue. The only writers of that
queue are the three enqueue call sites in the batch submitter
(`0x144e53470`, reached from `0x1400560b0`, which the executor
itself calls on completion), so the next measurement is whether
that submitter and the pool slot run (`0x144e53ef0`) are
entered at all, and with what batch content.

The followed-up run (w88) answers that measurement and finds the
admission gate. The submitter (`0x144e53470`) and the pool slot run
(`0x144e53ef0`) are entered, but every batch entry is skipped at

```
144e53610: cmpb $0x0, 0xf4(%r12)   ; node +0xf4
144e53619: je   0x144e536a3        ; 0 -> (with +0xf8 == 0) enqueue
144e5361f: incq %rbp               ; nonzero -> skip entry
```

and the guest's own node dump reports `+0xf4 = 3` for every dumped
node, so no entry is admitted and the pool queue stays unallocated.
The only guest site that moves a node to the admissible state
`+0xf4 = 0` is `0x140149f59`, which stores zero immediately before
dispatching the hash-addressed call `0x12c8a67a` through
`0x141c86590`; that dispatch happens on the arm path, and a node it
never reaches stays at 3. Two demotion sites bracket the states:
`0x1401470b4` rewrites `3 -> 2` for entries whose dependency
predicate (`0x140145400`) matches, and `0x14258d847` stores 3 from
the wake path. w88 also shows the worker threads parked rather than
spinning: three `[phoenix-cix-thread]` samples sit in
`Blocked(...) wait=objects` on semaphores with count 0 and one on a
signalled-false event, while `graph_outstanding=0x7b` (123) and the
slot table reports `total=70 ready=70 stuck=0`. So the stall is
"armed nodes are never admitted to the pool queue", not
dependency starvation, and the admission flag is only cleared by an
arm-path hash dispatch the run performs once.

w88 frame evidence: `presents=3996`, `draws=11983`,
`bink_open_calls=0`, `splash_ptr=0x0`, last frame buckets around
`presented=21` per bucket with `max_gap_ms=66.7`, Metal HUD ~19.7 fps,
and the captured window (`w88-late-071408.png`) is fully black apart
from the HUD. No splash, loading, legal, brightness, subtitle,
navigation, Bink or character-loading phase was reached; no phase
meets the 30 presented-fps requirement.

The node-field trace produced no output in w88 for an arithmetic
reason worth recording: the traced address was written as
`0x15063cd0`, one hex digit short of the executor's live address
`0x150063cd0` (RVA `0x140063cd0` + `0x10000000`), a difference of
`0x13b000000`. w89 corrects the address and the trace fires: 123
executor entries, each a distinct pool slot (`+0xce` 0x0..0x7a),
each with `+0x8 = 0`, `+0xd8 = 0`, `+0x72 = 0`, `+0xc9..+0xcc = 0`,
`+0xf0 = 2` at entry, and `r9 = node + 0x68` on every entry. So the
direct-dispatch branch that gates the dependent walk is always
taken, but no executed node carries `+0xd8` bit 3 and no executed
node has a dependent list at all: this run's executable job set is
flat. Sixteen of the 123 bodies are the shared stub `0x15095eb60`,
the rest are distinct real functions.

The job-graph table gives the complementary half. Across the whole
w89 run the splash node `0x8512cc92` appears 63 times in state
`0x1000300000000` (idle) and 34 times in `0x1000300000002` (armed),
never in `...04` (completed); its dependency `0x2f4335a5` follows the
same idle→armed sequence and `0x9384e45e` is only ever seen idle.
Its `dep` field is zero in every sample, so it is not waiting on a
dependency count. Completed states do occur elsewhere in the same
table (32 samples of `...04`), so completion is observable and the
table is live. The splash job is therefore armed and dependency-free
and still never dispatched, which matches the pool admission gate
above (`+0xf4` must be 0, all dumped nodes read 3).

Where the armed nodes should land is also measured: the pool object
hanging off the graph owner (`0x1c08676cf0`) reports
`qcap=0 qcnt=0` in all 107 samples of the w89 run. Its work queue was
never allocated, so there is no queue to enqueue into, and the
`[phoenix-cix-thread]` worker samples sit in `Blocked(...)`
`wait=objects` on semaphores whose count stays 0. The next question is
which guest init allocates that queue and why it is never entered —
the same shape as the earlier lazy-init global that was never
dispatched.

### How the job graph actually starts (w90)

Reading the executor's callers settles what "dispatch" means here. The
executor body `0x140063cd0` is not a top-level entry. It is reached
through the run thunk `0x144eaa040`:

```
144eaa040: mov %rcx, %r9        ; r9 = item
144eaa047: add $-0x68, %rcx     ; node = item - 0x68
144eaa04b: movzbl 0xb(%r9), %r8d
144eaa050: movzbl 0xc(%r9), %edx
144eaa055: call 0x140063cd0     ; executor(node, [node+0xc], [node+0xb])
```

So the queue holds `node + 0x68`, and `[node+0x68]` is the run pointer.
The wake-path builder (`0x14258d750`) writes exactly that: `node+0x68 =
0x144eaa040`, `node+0xdc = key`, `node+0x74 = 0x1005`, `node+0xc8 = 5`.
This also explains the earlier "dependent walk only when `r9 ==
node+0x68`" observation: the executor is handed `node+0x68` by
construction, never `node`.

Work therefore enters the graph through one funnel. `0x144e53470`
(the batch submitter) has exactly two direct call sites, both inside
the graph-run entry `0x1400560b0` (`0x140056184`, `0x140056496`). That
entry takes the ctx spinlock at `[ctx+0xa90]+0x308`, settles through
`0x14256fe30`, submits, and has thirteen callers: the executor itself
twice, the pool slot run `0x144e53ef0` near its tail, and ten task-system
entry points.

The splash node is armed and skipped, not starved. In both w90 and w91
the graph table holds `0x8512cc92@0x1c0872cf10#0x1521b8eb0`, i.e. the
right body (`0x1521b8eb0`) and publish key (`0x8512cc92`), `pend=0`,
`dep=0`, `f4=3`, and its state moves `0 -> 2` (idle to armed: 65 idle
samples, 26 armed in w91) and never reaches 4 (completed). The executor
does run real work in the same window — 120 traced entries in w91, 123
in w89, 15 of them on the shared stub `0x15095eb60` — but not one of
them is this node (`0` traces with `fn50=0x1521b8eb0`, `0` traces on
node `0x1c0872cf10`). A dependency count of zero rules out counter
starvation, so the skip is a decision, not a wait.

The decision input is the dependency registry entry. The splash thunk
links the node to `0x9384e45e` and `0x2f4335a5` through
`0x141549b40` + `0x1413ec8b0`, and in w89 `0x2f4335a5` reached armed
while `0x9384e45e` never left idle. That unresolved dependency is the
current candidate for the skip, and it is where a live trace of
`0x1413ec8b0` should start.

Two corrections to earlier notes. First, run depth is not the
nondeterministic variable it looked like: w91 sampled at 30 s and 60 s
showed `graph_outstanding=0` and zero trace hits, then the same run at
roughly 3.5 minutes showed `graph_outstanding=0x7b` and 120 executor
entries. The boot is slow, not racy; early samples must not be read as
a stall. Second, `+0xf4 = 3` is not an admission gate — every node in
the table carries it, including nodes that ran.

The main thread is alive throughout. Its sampled RIPs walk real code
(`0x150069de9`, `0x1500877cc`, `0x150143596`, `0x150148558`) rather than
spinning in one place, and it is the thread that creates the task
semaphores `0x768`/`0x770` (count 0, max 32767) at wake generation 445.
Task worker `16724` polls those two with zero-timeout
`WaitForSingleObject` and finds count 0: 695,805 polls in 30 s, which
is what the `[fence-stall] events-poll` line reports. No fault lines
and no file-open errors appear in the run.

The unsigned typed SRV path is also visible and may matter for the
black window rather than for the boot gate: guest formats 28, 29, 30,
41, 42, 43, 87 and 91 take the `PHOENIX_NATIVE_BATCH_V9` branch in
`d3d12_device/views.rs` and are reported as `execution=unsupported`;
w91 logs twenty-one such views. No causal link to the splash skip is
established.

### The dependency wiring is sound (w92)

The candidate that the previous note left open — an `add_dep` call
silently dropping an edge because the thread-local node stack was empty
— is **falsified by measurement**. A new trace (`[dep-trace]`,
`XENORA_DEP_TRACE_RIP`) samples the same chain the guest walks:

```
1412ec210: mov %gs:0x58, %rax     ; per-thread root
1412ec219: mov (%rax), %rax
1412ec21c: mov 0x128(%rax), %rax  ; container (the graph owner object)
1413ec8c0: mov 0x3c(%rax), %ecx   ; node count
1413ec8c3: mov 0x40(%rax), %rax   ; node table
1413ec8cd: dec %ecx
1413ec8cf: mov (%rax,%rcx,8), %rcx; node being built
1413ec8d9: jmp 0x141903010        ; append the dependency to it
```

201 hits in one run: the container was always the graph owner object
`0x1c086766a0`, its count ran from 70 to 249 as nodes were created, and
**not one hit had `count == 0`**. The underflow case (`dec` indexing
`table[-1]`) does not occur on this path.

The insert itself was decoded and adds a second, automatic wiring rule.
`0x141903010(list, value, flag)` resolves the node described by
`list+0x80`/`list+0x88`, appends `value` to that node's dependency array
at `+0xf00` (u16 count `+0xf08`, capacity `+0xf0a`), marks the node
dirty at `+0xf6` bit 0, and — when `flag == 1` — records a reverse edge
`{u16 index, u8 flag}` in the array at `+0xf18` counted by `+0xf10`.
Node creation (`0x141c86590`) performs the same append, so a node
created inside another becomes its dependency without any explicit
call. Both rules ran with a valid stack.

### Why an armed node does not run (w92)

The scheduler pass at `0x14500a192` decides the state, and it is
counter-driven:

```
for each node in owner->nodes[0x40], count owner->[0x3c]:
    n[0xcb] = n[0xc9]            ; remaining
    n[0xcc] = n[0xc9] - n[0xca]  ; unsatisfied
    n[0xcd] = 0; n[0xf5] = 0
    if n[0xc9] != 0: n[0xf0] = 2 ; armed, has dependencies
    else:            n[0xf0] = 1 ; ready, no dependencies
    n[0x70] (+= 1 or 2)          ; per-pass score
```

So state 2 does not mean "waiting to be dispatched"; it means "has
dependencies". States 1, 2, 3 and 4 are "ready", "armed", "refused" and
"completed": the executor's apply path `0x140063cd0` writes 3 when its
requirement mask fails (`node+0xe4 & graph+0x5e == 0`) and 4 on
completion. A node therefore leaves 2 through `+0xca` catching `+0xc9`.

The splash chain was then reconstructed from the binary. Each node is
built by a small thunk of a fixed shape, and the decoded edges are:

```
0x8512cc92  splash   body 0x1521b8eb0  deps 0x9384e45e, 0x2f4335a5
0x9384e45e           body 0x142247710  dep  0xb198ec07     (thunk 0x145b44e50)
0xb198ec07           body 0x15220f4c0
```

Live, the chain behaves uniformly: in w92 the splash node is idle
(state 0) in 67 samples and armed (state 2) in 59, the same split
applies to `0xb198ec07`, and **no node in the table ever reached state
4**. In the first 90 s of a run every one of the 70 nodes reads
`+0xc9 = +0xca = +0xcc = 0`, so the counters are populated later, when
arming happens. The open question is now exactly one field: whether
`+0xca` ever reaches `+0xc9` for these nodes, which the dump reports as
`dc<total>/<done>/<unsatisfied>` together with the dependency array
count `da<count>/<capacity>` and the reverse-edge count `rv<count>`.

Correction to the earlier note: `+0x72` is **not** the dependency
counter. The real counters are `+0xc9` (total), `+0xca` (satisfied),
`+0xcb` (remaining) and `+0xcc` (unsatisfied), and the dependency array
count is `+0xf08`.

### Readiness propagation and the pool queue (w94)

The w92 dependency-container trace (`[dep-trace]`,
`XENORA_DEP_TRACE_RIP=0x1513ec8b0`) falsified the dropped-edge
hypothesis directly: 201 hits, container always the graph owner
object, node count 70→249, and **zero** hits with `count == 0`. The
`table[-1]` underflow in `add_dep` never occurs on this path.

The submitter chain was then decoded statically. `0x144e53470`
processes the owner's pending list (count `+0x4`, table `+0x8`, kind
bytes `+0x3d8`): kind 2 goes to `0x144e53880` directly; other kinds go
through `0x144e53760`, which walks the completed node's dependents
array at `+0x90` (count u16 `+0x98`, done-bits `+0xa0`, per-dependent
kind bytes `+0xc0`) and calls `0x144e53880(ctx, dependent, flag)` for
each. That notification decrements the dependent's `+0xcb` remaining
(and `+0xcc` unsatisfied when the flag is zero); at zero it applies
the requirement gates (`+0xe4`/`+0xe1`/`+0xe2` against the environment
object at `+0x80`, plus the optional `+0xe8` callback), claims the
node in the pool bitmap (`pool+0x1870`, range `+0x1a90..+0x1a92`), and
returns 1 so the submitter runs the pool batch (`0x144e53ef0`), which
executes items through the run thunk into the executor.

Live state at armed depth (w94, ~3 min in): the splash node reads
`dc2/0/2` (`+0xc9=2, +0xca=0, +0xcc=2`), state 2, and stays there; 48
of 70 nodes are stuck in the same posture while 22 read ready. The
pool object at `[owner+0xb8]` reports its work queue as never
allocated in all 91 samples (`qcap=0 qcnt=0`, queue pointer `+0x1868`
zero) even though its state byte `+0x1850` is 1 and the claimed range
advanced to 77..226. Which of these is cause and which effect — the
notifications never arriving, or the pool drain never consuming
claimed nodes so their dependents never advance — is what the
`[notify-trace]` instrument (`XENORA_NOTIFY_TRACE_RIP`, sampling
`0x144e53880` entry) was added to answer: it prints the notified
node's key and counters per hit, so propagation (or its absence) is
visible node by node. Static scan places the guest writes that
allocate the pool queue near `0x142e63c40`, `0x142e63e40` and
`0x1453187a0`; tracing which host service those call, and what Xenora
returns for it, is the parallel line of investigation (reference
clones under `~/Developer/clones-vi/` included).

Result so far, stated plainly: in w94 the run reached
`presents=2250`, best `[fps]` bucket `presented=30` in a single
bucket, `bink_open_calls=0`, `splash_ptr=0x0`. The window is held at
the black front-end; no phase of splash → loading → legal →
brightness → subtitle → navigation → Bink → character loading →
in-game has been reached, and no settings have been written.

### The stall point, measured node by node (w95)

A `[notify-trace]` run (entry `0x144e53880`, the dependency-satisfied
notification) plus the extended `[job-graph]` dump pins the stall to
one missing notification. The decoded chain, all live-confirmed:

```
0xb8d56eb    COMPLETED (state 4)   deps satisfied, ran stub body
   │  ✗ notification never delivered (cb stays 1, notify hits 0)
0x260f14aa   dc1/0/1 cb=1          dep: 0xb8d56eb (thunk 0x145b47440 family)
   │
0xb198ec07   dc3/0/1 cb=1          deps 0x23b78c15, 0x2dbcca75, 0x260f14aa
   │
0x9384e45e   dc1/0/1 cb=1          dep 0xb198ec07
   │
0x8512cc92   dc2/0/2 cb=2          deps 0x9384e45e, 0x2f4335a5 (splash)
```

In w95 the executor ran 120 entries and the notification fired
exactly 21 times, then both stopped while presents kept climbing
(7330 by last sample, all black frames). `0xb198ec07` was notified
twice (its `cb` went 3→1; only one of those entries was seen by the
block-entry hook, so the hook can miss entries reached by tail jumps
or block chaining — counts from it are lower bounds).

Object layout settled by decoding the builder `0x14258d750`: per node
there is a 0x100 wrapper (key `+0xdc`, body slots `+0x50..+0x60` filled
from the thunk descriptor by `0x14183e4d0`, run thunk at `+0x68`,
owner `+0x80`, index `+0x88`, counters `+0xc9..+0xcc`, dependents
`+0x90/+0x98`, state `+0xf0`, class `+0xf4`=3) paired with a 0xf30
task object (dependency array `+0xf00`, reverse edges `+0xf18`).
Creation appends the wrapper to the owner table at `+0x40` and the
task object to `+0x20`/`+0x30`.

Three questions were posed and worked:

1. **Who populates the executor's dependent array (`+0x78`, count
   `+0x72`)?** Not the builder (zeroes `+0x70`), not the descriptor
   apply (`+0x50/+0x58/+0x60` only), not insert (writes task-object
   reverse edges at `+0xf18`). A disp32 scan found zero writes to
   `+0x72` in the whole image; disp8-form writes exist but none in
   the graph functions examined. Every executor entry sampled
   `dep72=0`, so the executor's post-completion walk iterates zero
   dependents for this node class.
2. **Who enqueues completed nodes onto the owner pending list**
   (count `+0x4`, table `+0x8`, kind bytes `+0x3d8`) that the
   submitter walks via `0x144e53760`? Unresolved. The submitter and
   graph-run entry (`0x1400560b0`, decoded in full: fast path
   spinlock `[pool+0x308]` + submitter; contended path copies the
   context to the stack, pushes it on the lock-free ring at
   `0x1455ad990`, pops via `0x1455ad9d0`, submits) only consume it.
   `0x144e546d0` is a separate propagation for the `f4==0` class
   using the satisfied counter at `+0xcd`; our nodes are class 3.
3. **Is the tick gated on a host service?** The arming pass at
   `0x14500a0f0` (reached without a direct call site) recomputes
   `cb/cc/state` per node and ends with a `lock xaddl` on `[owner+0x48]`
   that only continues when the old latch reads `0x80000001`. No
   immediate-write producer for that latch was found in the image
   (the one `lock xaddl $0x80000000` site at `0x145098975` belongs to
   a different context shape). The main thread samples inside the
   same large tick function and in zero-timeout semaphore polls
   whose counts never rise.

Pool-queue allocation was independently traced and is **not** a host
service failure: the guest grow path (`0x14003f850 → 0x141b9b280`)
stores capacity unconditionally and faults rather than silently
skipping on allocation failure, and XMemAlloc demonstrably succeeds
in the same runs. The queue is never allocated because enqueue's
callers gate on readiness that never arrives — `qcap=0` is a symptom.

Next experiment: the identical run under the interpreter
(`XENORA_ENGINE=interpreter`, w96). If the chain progresses further
there, the fault is a DBT translation error in the notification
path; if it stalls at the same node, the missing piece is a host
tick/service the guest's own propagation waits on.

### Producer chain decoded; XMem hook re-entry fallback (2026-12-16)

Static decode (llvm-objdump, image addresses) closes the three open
questions from w95. **Enqueue/submit**: the executor
(`0x140063cd0`) sets state 4 *before* running the body
(`0x140063e3a`), then on a nonzero body return enqueues the node
onto its stack-local pending context via `0x144e53c30` at
`0x140063f23` (kind byte 1) and immediately submits via
`0x1400560b0` at `0x140063f34`; a zero body return takes the
`0x140063f9d` leg, which enqueues nothing. `0x1400560b0` fast-path
spinlocks `[pool+0x308]` (`lock cmpxchg` at `0x140056136`) and calls
the submitter `0x144e53470`; the contended/recursive leg copies the
whole context into the global ring at `[0x14764a8e8]`
(`0x1400561a7`…), which later `0x1400560b0` calls pop and submit
(`0x140056471`). **Dependents array (`+0x90`/`+0x98`)**: built by
the finalize walk `0x140143bb0`, which appends each dependent node
to its dependency's `+0x90` array at `0x140143e45` (kind bytes to
`+0xc0`, flag 0 also sets `+0xd8` bit 1), counting `+0xc9`/`+0xca`
per edge at `0x140143df5`/`0x140143e06`, gated by a signed
dep-index-vs-parent-`+0xa0` compare at `0x140143dea` (`jl` skips
both the count and the append) and an owner compare at
`0x140143dd6`. **Tick (`+0x72`/`+0x78`)**: `0x14509b3e0` populates
`+0x72`/`+0x78` from the `[owner+0x10]` segment lists at
`0x14509b6ac`–`0x14509b6c0` and submits ready nodes via
`0x1400560b0` at `0x14509b55b`; it is latch-gated on `[owner+0x48]`
(0 free, 1 holder, `0x80000001` holder+waiter): a contender adds
`0x80000000` (`lock xadd` at `0x14509b6ea`) and parks INFINITE in
`WaitForSingleObject([owner+0x50])` through thunk `0x1401784d0`
(IAT `0x146793b20`); wakes come from `SetEvent([owner+0x50])`
through thunk `0x140005930` (IAT `0x146793b18`) in the arming tail
(`0x14500a24f`, only when the `lock xadd -1` at `0x14500a238`
returns old `0x80000001`) and in the completion latch
`0x144e53a50` when `[owner+0xb0]` outstanding reaches zero. There
is no separate host tick: every leg above is guest code reached
from executor completions, tick callers `0x1403234cc`,
`0x1406edc76`, `0x142097ae3`, `0x1429e0986`, and the wake path
`0x14256fe07`.

Live w97 fields narrow the break further: node `0xb8d56eb` reaches
state 4 with `dc2/0/0`, `cb=0`, `dn=2` (dependents `0x260f14aa`
and `0x8b2d60ef` present, confirmed by its `[notify-trace]` line),
body slot the shared stub `0x14095eb60` (by design for its
descriptor: the stub tail-jumps `[node+0]`, which descriptor-apply
`0x14183e536` set to the real body `0x1421b8f70`, and that body
returns 1 unconditionally at `0x1421b9160`). No executor entry for
`ce=0x5a` appears in the 122 traced entries, and no notification
for `0x260f14aa` fires, so the divergence is after the body call
begins: either the body never returns on its Xenora thread, the
executor's post-body leg (`0x140063e92` test, `0x140063f23`
enqueue) is mistranslated, or the `0x1400560b0` spin/ring leg
loses the context. Xenora's side of the tick latch was re-read:
`SetEvent` signals and bumps the wake generation
(`wake_object_waiters`), INFINITE event waits park and resume
through the tested machinery, and the w97 log contains no CLXIV
alloc failure (two clean 32 MiB-class hook allocations).

Service fix landed in this directory: the
`__XMemAllocationHooks__` dispatch no longer returns null for a
re-entrant alloc from inside a pending title-hook callback (or a
full live table / poisoned lock); it falls back to the default
allocator, matching the reference clones, and a busy re-entrant
free drops its tracking entry instead of leaving a stale overlap
reject. Verified by `cargo test -p xenora-loader --lib
phoenix_clxiv -j2` (14 passed, including two new tests); rustfmt
clean on the file. This does **not** by itself prove the
`0xb8d56eb` link: the w97 log shows the busy path never fired
there, so the live A/B expectation for this change alone is an
unchanged 21-notification stall. Next discriminator (one run):
trace executor-entry-adjacent PCs for `ce=0x5a` — body return at
`0x140063e92`, enqueue call `0x140063f23`, spinlock cmpxchg
`0x140056136`, and `bt` done-bit test `0x144e537aa` — which splits
body-park (service) from post-body translation (DBT) from
ring-loss (scheduler); patch sites for the latter two are
`crates/loader/src/dbt_parts/emitter.rs` (locked-RMW/BT lowering)
and `crates/loader/src/scheduler.rs` (settle/idle resume of the
tick waiter), both outside this change's file scope. No splash or
Bink reachability is claimed.

### The submitter lost post, narrowed (2026-12-17, diagnostic evidence)

All of this is evidence class L (live traces plus static decode); no fix is claimed.

Run matrix with the breaker on (`XENORA_STALL_BREAKER=1`): a run that
force-woke the graphics submitter (thread shape carrying the submit
caller chain `0x140a1c2d7`/`0x140006380`) crashed in
`QueueExecuteX` with `CommandListNotRecording` after submitting two
lists, one still recording; with the submitter excluded outright the
graph froze at the w95 plateau (splash `dc2/0/2 cb2`, no notification
for `0x260f14aa`); with the breaker off it freezes at the same
plateau. So the forced wake is the only lever that has ever moved
that chain, and the honest exclusion set is what decides between
"advance" and "AV".

The futex word itself was then read live from the submitter's saved
stack (slot 5 -> futex object, word at `+8`): it reads `0x2`
("locked with waiters") and never returns to `0`, so the serving
advance that would release the waiter never completes, even though
`[event-trace]` shows real `ReleaseSemaphore` posts on its semaphore
early in the run and then none. The wake helper
(`0x1400062d0`) only posts when the manager state byte is positive;
in the waiting state it stamps the state and returns without posting,
relying on the waiter's recheck on another core - which cooperative
scheduling cannot provide.

DBT was checked for the CAS legs by new differential tests, all
native and interpreter-identical at every budget: the wake helper's
`cmp`/`sbb`/`orb` slot pick, `lock cmpxchgq` aftermath (register and
RIP-relative forms, hit and miss), a CAS retry loop, and an inline
CASAL loop shape. The lock semantics in isolation are therefore not
the defect; the outstanding question is cross-thread progress of the
manager word under the cooperative scheduler.

### The futex handoff does complete; the presenter re-parks on an unfinished item (2026-12-18, diagnostic evidence)

Decoded from the title image (addresses are image-relative; runtime
addresses subtract `0x10000000`), evidence class L - live traces plus
static decode:

- The packed futex word is one qword. Bits 0-6 are a slot index into the
  futex manager's semaphore array (`0x7f` = no slot), bits 7-31 are a
  preserved tag, and the high 32 bits are a signed waiter/permit count. A
  waiter subtracts one (or its wait count) with `lock cmpxchg` before it
  waits; a releaser adds one before it posts the slot semaphore.
- Wait entry `0x140006180`: if the low 7 bits are `0x7f` it allocates a
  slot (`0x1455aa340`, `lock cmpxchgw` on the ring word at manager
  `+0x478`, then a plain `movb $1` at `+0x3f8`), CASes the high half down
  by the wait count, and calls the kernel wait `0x1400569f0`
  (`WaitForSingleObject(slot handle, INFINITE)` repeated `count - high`
  times). If a slot is already assigned it first bumps the slot refcount
  (`0x1455aa3b0`, `lock cmpxchgb`) and CASes the high half down. On CAS
  failure it refreshes the caller's cached word and returns retry.
- Wake helper `0x1400062d0` (called by LeaveCS `0x144d9dab0` through
  `0x140019c50`): it re-reads the cached word, computes the slot and
  `-high`, and `lock cmpxchg`s the word: when `-high > amount` it adds
  `amount` to the high half and wakes `amount` waiters; otherwise it adds
  `amount`, marks the slot free (`0x7f`), and wakes the old `-high`. Only
  after a successful CAS does it call `0x144daa210` ->
  `0x140007330` -> `ReleaseSemaphore(slot handle)`.
- The leave path also has a positive-word branch: with no negative
  waiters it just adds one to the high half without posting, so a later
  waiter consumes that permit by waiting fewer times.

The prior reading that the handoff never completes is not supported by
the handle trace. `[handle-trace]` on handle `0x4c0` (slot 0) shows
matched pairs: seven releases from TEBs `0x602f`-`0x608f` followed by
waits, and later `release ... teb=0x613f00000 count_now=1` /
`wait ... teb=0x614f00000` twice in a row - the presenter (`0x614f`) is
woken by every post. Its parked word reads `0x7f` because that is the
word it loaded *before* its own decrement; the four-to-five queued
waiters are pool workers whose high-half values reflect the number
currently queued, not a post that was dropped. The presenter re-parks
after each wake because the work item it waits for is never completed:
the chain moves to `0x613f` (thread 16724), which is itself parked on
another slot semaphore. That is the same job-graph supply break already
recorded above (the splash node holding `dc2/0/2` with no notification),
not a defect in the futex handoff.

A regression test now pins the handoff primitive under real overlap:
`shared_futex_word_handoffs_are_never_lost` in
`crates/loader/src/dbt_parts/shared_tests.rs` runs the packed-word
decrement/increment CAS protocol on two simultaneous shared DBT slices,
witnesses a two-waiter queue and requires the word to drain to zero
(1 passed, 0 failed, 2520 filtered out).

the Wine reference launcher reference for the same title: it reaches the account page,
plays Bink, and shows the setup pages (verified by screenshots and
its logs). Its bridge ABI must match its exe; a stale bridge makes
the title abort in Game Init with an intentional null store.

### The arm pass is reached later when paired, not diverted (2026-12-18, diagnostic evidence)

Evidence class L (live traces plus static decode); no code change.

Question: in paired runs the job-graph owner appears but
`graph_outstanding` reads 0 and the arm pass (`0x14500a0f0`) gets no
watch hits, while the unpaired run arms at qpc `9.12e9`. The caller
chain was watched in both: the arm wrapper `0x140142e90` (vtable
`+0x30` of the owner), the graph driver `0x140144b50` it tail-jumps
into, and the pump `0x140142f00` that decides the jump on
`[owner+0xc0]`. Image addresses; runtime adds the run's
`0x10000000` placement.

Runs compared, same launch flags except pairing: v23 (unpaired,
`XENORA_CONCURRENT_PAIR=0`, `XENORA_THREADS=cooperative`) against v25
(paired, `=1`/`concurrent`), both with `XENORA_FORCE_INTRO_SPLASH=1`.
Every milestone appears in both, in the same order and with the same
values, shifted later in the paired run:

| milestone (first occurrence)            | v23 unpaired | v25 paired | shift |
|-----------------------------------------|-------------:|-----------:|------:|
| first present (`presents>1`)            | `0.730e9`    | `6.396e9`  | `+5.67e9` |
| builder/lookup watch (`0x151c86590`)     | `2.758e9`    | `8.727e9`  | `+5.97e9` |
| graph owner first readable              | `2.769e9`    | `8.737e9`  | `+5.97e9` |
| `hash_used=70`                          | `3.020e9`    | `8.991e9`  | `+5.97e9` |
| arm effect: first nonzero `graph_outstanding` (value `f9` in both) | `9.128e9` | `15.877e9` | `+6.75e9` |

The paired shift tracks the delayed first present: all three paired
logs keep `presents=1`, `draws=0` for billions of ticks (v19 `4.06e9`,
v18 `4.44e9`, v25 `6.40e9`), while v23 presents from `0.73e9`. After the
first present the milestones catch up in the same sequence; the shift
grows only slightly through the graph phase (`+6.75e9` at the arm,
`+6.78e9` for the next distinct value, `+6.80e9` after that). The paired
run also ends on the same last `graph_outstanding` value (`7b`) as the
unpaired run.

No branch was seen to differ. In v25 the pump `0x150142f00` was entered,
took the `[owner+0xc0] != 0` branch (`0x150142f59` -> `0x150142f6a`) and
tail-jumped into the driver `0x150144b50`. The arm's entry effect is
present even though its watch counter is not: the arm entry copies
`[owner+0x3c]` into `graph_outstanding`, the owner dump at the unpaired
arm reads `0x3c = 0xf9`, and `f9` is exactly the first armed value in
both runs.

Watch caveat: `0x150142e90` itself recorded 0 hits in v25 while the arm
demonstrably ran. Block-entry watches are lower bounds - entries reached
through chained/linked blocks never re-enter the dispatcher - and paired
sibling engines share the block cache and link arena, which makes a
linked entry more likely there. The earlier "0 watch hits" in the v19
family was therefore not evidence that the arm never ran.

Conclusion: slower, not diverted. The arm pass is reached at qpc
`~15.88e9` in paired execution (first nonzero `graph_outstanding`),
versus `9.13e9` unpaired. The cause of the shift is upstream of the arm
path - the delayed first present and the long splash window under
pairing - and is not fixed here.

### The b8d56eb release is deferred by a blocked body, not by a waiter (2026-12-19, diagnostic evidence)

Evidence class L (live traces plus static decode); no fix is claimed.

The earlier reading that a waiter held an extra reference on node
`0xb8d56eb` at completion is not supported by four fresh traced runs
(v6-v9, 20-30 minutes each, unpaired cooperative DBT). The wait
registration at `0x140054c06` - the `lock incl 0xf0(%rax)` that takes the
owner reference on `[TEB+0xfe8]` - executed **zero** times in every run,
and so did the waiter release/handoff `0x14006aed0` and the wait-block
runner `0x14256fa70`. The node trace had to become link-aware first: a
block-entry watch is only a lower bound once blocks are chained, so the
trace hook is now emitted into the translated instruction stream at the
traced RIP (`Emitter::wait_trace`, installed for a comma-separated list of
single RIPs or `lo:hi` ranges). A DBT test pins the difference: a
mid-block RIP executed three times yields exactly three in-block hits and
zero block-entry hits.

What the runs show, exactly:

- At the executor's body call (`0x140063e75`) node `0xb8d56eb` reads
  `+0xf0 = 4` - the executor's pre-body completion state - with no waiter
  reference. The executor's release is `lock xadd -1` at `0x140063ea1`,
  which enqueues only when the old value is at most 4.
- v7: 131 executor entries reached the body call, 126 reached the
  post-body test (`0x140063e78`) and the release decision
  (`0x140063e9b`): five bodies never returned. The body trace ended at
  `0x1521b913c` (`call 0x142746960`) after 830 sampled body instructions.
- v8: the body trace ended at `0x1521b9015` (`call 0x14275b000`) after 290
  sampled body instructions. The blocking callee varies between runs,
  which fits a shared resource inside the worker path rather than one
  fixed call.
- The thread running the body ends parked on its thread-pool event (the
  per-worker events at a `0x60` stride; v8: TEB `0x605f00000` parked on
  `event@0x7ae7e543d0`, `sig=false`). Its park stacks are the pool idle
  loop (`0x15221c3c2`, 292 records) and the futex manager loop
  (`0x150056a0d`, 8 records).
- The wait-manager class table at guest `0x1571bfd00` (new
  `XENORA_WAIT_MGR_DUMP`) shows class 0 active: in v9 its last line reads
  `c0:pending=96,threads=8` with four worker slots at state 1 and four
  parked, while classes 1-3 read `pending=0`. Pending is a byte count
  (`0x144da4200` rounds it up to 16-byte entries), so 96 is six entries
  and includes work in flight on the busy slots; it is not by itself proof
  of a lost signal.

The node still ends at `dc2/0/0 cb0 dn2 st0x1000300000004 db0/0/0` and
`0x260f14aa` at `dc1/0/1 cb1`. The missing dependent walk is downstream
of the body never returning: the only paths that can finish the deferred
completion (`0x14006aed0`, then the enqueue with the dependent walk) run
after the executor or the wait runner releases the node, and neither
happens while the body call is outstanding.

Open question: which shared resource the body's call chain blocks on.
Next discriminators: dump the queue object at class `+0x30` in addition to
the worker array at `+0x0`, and follow `0x142746960`/`0x14275b000` into
`0x1403c9020`.

Follow-up runs (v13/v14, same configuration; the body is shared by many
nodes, so each run was kept only until an invocation whose node key was
`0xb8d56eb` appeared): the body blocks at a different call each time. In
v13 it stopped at `0x1521b8ff1` (`call 0x142746960`), followed the callee
into `0x142747600` - a string-keyed lookup over the graph owner's
`0x210`-stride table, which in turn calls `0x145984260` - and never
returned to `0x1521b8ff6`. In v14 the same first call did return (its
epilogue at `0x152746db5` was traced and the body resumed at
`0x1521b8ff6`), and the body then blocked at `0x1521b9015`
(`call 0x14275b000`). Both callees take the same allocator/hash-table
path, so the block is a shared resource inside it, not one fixed call.
The executor's release (`0x150063e9b`) was never reached with this
node's RBX in any run, and no waiter registration at `0x150054c06` was
ever observed. A dump of `[class+0x30]` as the pool queue was also tried,
but that word points back at the class table itself, so its tail/head
values are not evidence of pending entries and the dump was not kept.

### The b8d56eb body recurses through the descriptor graph (2026-12-19, live stack chains)

Evidence class L (live frame chains from one run, cross-checked with static
decode); the root cause is not yet named.

Stack heuristics are replaced by the real unwind chain: the `stack_walk`
instrument (`XENORA_STACK_WALK_RIP`, see the changelog) walks each parked
thread's saved context with the SEH dispatcher's own `RtlLookupFunctionEntry`
+ `RtlVirtualUnwind` implementation and dumps after a bounded threshold. A
run with the splash stall reproduced (`0xb8d56eb` at `st0x1000300000004`,
`0x8512cc92` at `dc2/0/2`) captured eight chains of the body thread (TEB
`0x608f00000`); every one still contained the body return address
`0x1521b8ff6`, so the body call was outstanding across the whole window.
One chain, innermost first (guest VAs, main image):

```
0x154dd1930 (leaf, no .pdata) <- 0x155059f40 <- 0x155059eeb <- 0x155059b4f
<- 0x150788818 <- 0x150788411 <- 0x150787e7d <- 0x1553c3e72
<- 0x15047bc86 <- 0x15047bc14 <- 0x1509dfd4d <- 0x1509dfac9
<- 0x151621ca0 <- 0x151621abe <- 0x1559842af <- 0x15274841b
<- 0x152746acc <- 0x1521b8ff6 <- 0x150063e78 <- 0x154eaa05a
<- 0x15221c29c <- 0x152215eca <- 0x7efffff90
```

Later samples of the same thread repeat one four-function motif at growing
depth: the variant dispatcher `0x294130` (D), the container walk `0x4f83540`
(B), `0x5161050` (C) and `0xf2280` (A, which iterates a child array at
`[r13+0x20]`, count `+0x28`, and calls D per element). The same motif also
recurses inside the CRT file-open path (`0x9dfaf6`/`0x9dfee6` in
`0x9df9d0`) reached from `0x145984260`. D dispatches on the byte at
`[[rcx+8]+0x1c]` (a variant type id, jump table at `0x146763b84`), and A
looks element types up in the global registry at `0x14abcd240` by a 32-bit
id (`0x40862b7e` compared in its binary search). The thread keeps executing
in this path rather than parking: its saved context is `Ready`, and the
leaf RIP differs in every sample.

Open question: whether the recursion is a cycle in the descriptor data or a
large shared-type tree. The next run traces D's descriptor pointer (and its
type id) together with the recursive call and return points per TEB, so
re-entry of a pointer already on the stack is distinguishable from forward
progress.

### Reference-port sweep: descriptor walk, graph bodies, CRC paths (2026-12-19)

All Apple Silicon ports of the title under `~/Developer/clones-vi` were swept
(the native Metal reference, the native reference port, larp, the city reference port, the GDK reference,
the GDK reference-neonframes, native-victory-macos, the Rust reference port, the Metal reference port, vodka,
the Wine reference launcher) for recursive descriptor traversal, descriptor caching, node
re-entry, long-running graph bodies, worker-pool behaviour and the
`platformcrc:`/`commoncrc:` path schemes. Evidence table:

| Port | What it documents or implements for this class | file:line |
|---|---|---|
| the Wine reference launcher | Live Wine run of the same title: the guest's own mount-prefix table includes `platformcrc:/`, `commoncrc:/`, `platform:/`, `common:/`, `packroot:/`, `packcache:/`; CRC schemes are resolved inside the guest onto `G:/...` archive paths before any host call. Nothing on the descriptor walk. | `bench-logs/filtered.log:2967947`, `:2968705`, `:2969518`, `:2970274` |
| the Metal reference port | Guest `G:\...` drive paths translate onto the package root (same drive model Xenora implements). Host thread pool is a thin host-backed wrapper; no guest wait-manager model. Descriptor mirror cache is content-keyed and bounded; heap syncs revisit slots each submission (`VICTORY_MIRROR_CACHE=0` disables it). | `crates/victory-hle/src/modules/files.rs:873`, `:895`; `docs/native-host.md:47`, `:86`, `:127`, `:644`; `crates/victory-gpu/src/descriptor/host.rs:721` |
| the Rust reference port | Same platform notes as the Metal reference port; `NATIVE_MIRROR_CACHE_KEEP` is the kill switch for cached descriptor snapshots; handoff note limits revisiting to matched evidence. | `docs/native-host-platform.md:94`, `:133`, `:178`; `docs/switches.md:219`; `HANDOFF-BUGA.md:2996` |
| the native Metal reference | Same engine family docs; descriptor host slot revisit note. | `engine/docs/native-host-platform.md:94`, `:133`, `:178`; `engine/crates/baremetal-gpu/src/descriptor/host.rs:721` |
| native-victory-macos | Same platform doc, and the one directly transferable lesson: a recursive search to a fixed depth went exponential (9 s to minutes per program); replacing it with a greatest fixpoint plus memoized `(block, pred, succ)` reachability takes well under a second. | `docs/native-host.md:47`, `:84`, `:125`, `:546` |
| the native reference port | Same platform doc; shader-side memoized OBDD checks with cycle-safe recursion capped at 32 phis. | `docs/native-host-platform.md:94`, `:132`, `:177`; `docs/native-host-shaders.md:1601`, `:1662-1663` |
| the GDK reference | Placed-texture descriptor-cache sweep amortization only. | `docs/macos.md:113`; `README.md:294` |
| the GDK reference-neonframes | Same descriptor-cache amortization. | `docs/macos.md:64`; `crates/gdk-gpu/src/descriptor/host.rs:1284` |
| larp | Hooks document the title's per-frame job graph (the settings node's condition at `vt+0x20`; the tick runs the graph) but not the resource graph. Troubleshooting documents RPF mount failures (exe must sit beside the archives) and truncated/zero-filled RPF files. | `crates/larp-game/src/hooks.rs:724`, `:1340`; `docs/troubleshooting-and-crashes.md:191-196` |
| the city reference port | Same hooks and notes as larp. | `crates/larp-game/src/hooks.rs:724`, `:1348`; `docs/environment-variables.md:238` |
| vodka | Same hooks; descriptor-cache poisoning fix (never cache fallbacks/refused views); "revisit only with matched clean runs" lesson. | `crates/larp-game/src/hooks.rs:718`, `:1232`; `CHANGELOG.md:131`; `docs/engineering/lessons.md:9` |

What transfers, and what does not:

- No port documents the RAGE descriptor/container walk itself, its caching
  or its re-entry guard; the only live evidence of the CRC schemes is the
  Wine log above, where the guest resolves them itself. Xenora's drive
  therefore needs no `platformcrc:` scheme of its own (it anchors
  `platform:` and `xg:` only), and this sweep does not change that.
- The transferable pattern is the documented cost lesson: recursion over a
  shared/cyclic structure without memoization is exponential, and a visited
  or fixpoint set is the remedy (`native-victory-macos/docs/native-host.md:546`,
  `the native reference port/docs/native-host-shaders.md:1601`). That matches the live
  observation below - the same descriptor object is re-entered at
  increasing depth - and says the walk in the title is paying repeated work,
  not that Xenora hands it different bytes.
- The per-TEB trace decides re-entry from progress directly: in the main
  thread's boot parse, descriptor object `0x1c015893e0` (type `0xc`) was
  pushed 26 times and appeared 12 times consecutively on the final stack at
  depth 140, while the same thread later returned to its frame loop. So
  re-entrant edges exist (not a pure tree) but the walk is guarded and does
  unwind; it is repeated work over a shared/cyclic type graph, not an
  unguarded endless loop. Whether the title's own guard is a depth limit or
  a per-type flag is not yet decoded.

### The b8d56eb body is bounded, and main drains the graph gate (2026-12-19, live traces and static decode)

Evidence class L (live traces) with static decode of the title image. No fix is
claimed.

The main thread's park is the job graph's drain barrier, not a bare latch
event. Its unwound chain is `0x15258dba6 <- 0x1521b8be4 <- 0x1521b8a75`: the
drain calls `0x14258db70`, a generic "wait for the count at `[obj+0x68]` to
drain" helper, on `graph+0x5a0`, so the count is `graph+0x608` and the event
`graph+0x610`. `0x1421b8b20` increments that count (`lock incl 0x608`), and
`0x1421c3b60` releases it (`lock xadd -1`; when the old value is
`0x80000001` it signals `[obj+0x70]`). Main therefore waits for outstanding
graph work, and the work is outstanding because node `0xb8d56eb` stays in
executor state 4 (`dc2/0/0`), leaving dependent `0x260f14aa` at `dc1/0/1`.

The body thread was caught under the executor's body call (`0x21b901a`) in the
mount path `0x14275b000 -> 0x142a89a70 -> 0x1428c8ec0` (the mount-table walk)
and then a handler's yield-poll loop at `0x141def267`: it reads a state word at
`[rsp+0x210]`, and while it is not `0xd` it yields and retries. Across 64
samples over 70 s the unwound chain went from 20 frames to 9 and never grew; the
leaf stayed in that poll loop. The peer summaries of the same 64 snapshots show
a static wait set: the pool workers parked on their per-thread events, main on
the drain event, and no thread changing its wait object. Wait-manager class 0
reads `pending=80` with four claimed slots whose threads are parked on their
slot events - the shape the class-table comment calls a lost signal, not proof
of one.

The executor wrapper (`fn 0x1421b8f70`) resolves four obfuscated mount literals,
recovered statically from `.rdata` constants: `platformcrc:/data/startup`,
`commoncrc:/data/contentpatch.xml`, `commoncrc:/data/contentpatch` and
`platformcrc:/data/default`. `0x142746960` saves a per-thread context at
`TEB+0x1258` with no depth limit (save/restore only), the pointer-keyed cache in
`0x142a89a70` inserts its entry only after resolution returns, and the
mount-table lock taken at `0x1428c8edd` is recursive per thread and held across
the handler call. Those are the structural conditions for repeated work on
re-entry; whether the observed poll is a lost load completion or a long
dependency chain is not yet decided. Next discriminators: trace the cache key
compare/insert (`0x142a89cc2`/`0x142a8a025`) and the writer of the polled state
word.

Follow-up (v24, live): a stack-walk dump of the body thread while it was
parked shows the body call outstanding at `0x21b9141` (the third mount
resolve, `0x142746960` for `commoncrc:/data/contentpatch`) and, below it,
`0x274841b` (inside `0x142747600`, returning from the `0x145984260` read) ->
`0x59842af` -> ... -> `0x314008` -> `0x4bd6` -> `0xa7c3f3` -> futex manager
`0x56a0d`. The leaf is the global lock taken at `0x140314003` on
`0x1478f5e00` (runtime `0x1578f5e00`) inside the file-read path, and six
threads appear queued on that same lock in every one of the 16 snapshots. The
graph drain gate was traced in the same run: main's `lock xadd 0x80000000` on
`graph+0x608` read old value `1`, so another holder of the graph count never
released it. A run watching the lock's owner word (owner thread id in the
high dword) is in flight to name the holder.

Method note for future traces: guest addresses in Xenora logs are runtime
addresses (image base `0x150000000`), while `llvm-objdump` on the PE uses the
file's preferred base `0x140000000`; convert with `runtime - 0x10000000`.

The force-free A/B was negative and is recorded as rejected: a diagnostic
that writes the free word once to the mapping lock when observed held
(`XENORA_FORCE_FREE_LOCK`, off by default) fired on `0x1578f5e00` with the word
`0x410400000001` (owner = main, hold count 1), and the guest died with
`0xC0000005` within 36 s (a deliberate null-write trap at runtime
`0x152215c35` reached from the exit path) while the same binary without the
switch ran past that point in a control run. Externally freeing a recursive
lock is not a workaround; the remaining question is why the owner parks
holding it.

The first live park sweep (`[park-holding-lock]`, v37) matched fourteen
candidates and every one was a false positive: stack addresses
(`stack+0x78`) whose qword carried the thread's own id in its high half -
wait-block registrations, not locks - with the "depth" field reading another
thread's id. The probe now accepts only candidates inside the main image,
where the title's global locks live (heap critical sections are out of its
scope by design). The mapping lock is at image RVA `0x78f5e00`, so a
reproducing run has an unambiguous target.

### Preemptive host parks and where the boot core goes (2026-12-20)

Evidence class L (live sample plus a real-PE run); no picker reachability is claimed.

The first release-driven host park is implemented behind
`XENORA_PREEMPTIVE_WAITS=1` (concurrent executor only). A wave worker whose
guest slice blocks in an object wait hands its completion back and parks on a
generation-counted host park instead of returning to the scheduler for
turn-based retries; every wake site bumps the generation before re-checking,
so a release in the check/park window is observed, and a 1 s backstop re-probes.
A futex-manager waiter also arms a Mach ULW watch on its futex word, so the
guest's own release store triggers the recheck rather than a semaphore post the
title deliberately omits. Section/SRW/condition/init-once shapes are behind a
second switch, `XENORA_PREEMPTIVE_GUEST_LOCKS=1` (default off): an earlier run
with section parking hung on an owner cycle and no run has shown it resolved.
The heartbeat appends `host_parked`/`parked_ids`/`word_armed` only under the
first switch. Suites: scheduler 102, threads 20, host parks 23, events 41,
synch 28, concurrent witness 1 (switch off and on at width 2).

The first real-PE run with the switch on (v50) was stopped after 28 minutes:
0 presents, the guest-progress marker count frozen at 108, about one core of
CPU used continuously, and no log field proving whether any slice parked. A
one-shot sample of that run (pid 71204, `artifacts/sample-perf-audit.txt`) shows
the busy thread was scheduler plumbing, not guest execution: clock reads about
43% (`mach_absolute_time` and wrappers), `next_ready` about 21% (a BTreeMap
snapshot clone per pick plus leaf mutexes), idle park/wake about 19%, threadpool
deadline about 11%, GDK queue deadline about 7%, `ThreadTable::next_deadline`
about 6%. The `XENORA_RECORDING_OWNER_BOOST` `getenv` that dominated the earlier
sample is gone (0 `getenv` frames). The boot is latency-bound, not
compute-bound: the title parks most of its threads on waits, so a wave executor
has nothing to overlap until the dependency that blocks them is released.
Next: implement the low-risk scheduler clock/deadline wins, re-sample a run,
and use the heartbeat park fields to tell whether the preemptive path engaged.

### Wait/lock mechanisms in the reference ports (2026-12-20)

Read-only comparison of the 11 `clones-vi` ports against Xenora's wait
machinery. Evidence class R (documented reference code), no run claimed.

What the references do that matters here: a guest thread is its own OS
thread, a blocking wait sleeps only that thread, recursive lock ownership
lives in guest memory, the lock word carries a WAITERS bit, each address
wait has a private woken word with handoff, condition-variable waits use a
sleeper count plus a generation, and multi-object waits broadcast an epoch
with wait-all give-back. Xenora matches or exceeds the object/CV/
multi-object semantics (it holds every object lock across check-and-consume,
so a failed wait-all consumes nothing), but it is behind on the thread
model: cooperative by default, preemptive host parks opt-in, wave width
capped, and parked slices still holding slots unless the switch is on.

Ranked next steps from that comparison:
1. Act on a park that holds a lock, not just log it: on the 1 s backstop,
   force-dispatch the owner or a cycle member instead of re-probing.
2. Make release-driven parking the default for guest-lock parks, with an
   owner-cycle resolution path (section parking previously hung on one).
3. Do not count parked threads against the wave width.
4. Owner-aware rescue for section/SRW waits: prioritize the owner the
   scheduler already identifies, instead of only answering ready/not-ready.
5. Add long-running lost-wake stress tests (a two-thread futex ping-pong,
   a four-consumer CV pass, and a bounded-exit handshake that distinguishes
   a prompt wake from a timeout).

No clone implements keyed events; there is nothing to mine there yet.

### Wait/set ledger: the class-0 backlog is matched, not a proven lost wake (2026-12-20)

Evidence class L (streamed live logs). The per-handle ledger from
`artifacts/phoenix-wait-v39.log` (cross-checked with v37/v38) shows the
wait-manager and futex-slot waitables with resumes close to their wait
counts: the shared `Semaphore(max=32767)` slot array (`0x4c0/0x4c4/0x4c8/
0x4cc`), the title events (`0x47c`, `0x480`, `0x6bc`), and the bounded
`0x7c8`/`0xb04` polls (all finite timeouts, no sets) are matched or healthy
polls. `pending` in the class table is a byte count of 16-byte entries that
includes in-flight work, so `c0:pending=96` with parked slots is a backlog,
not proof of a lost signal. The only mid-run cell with zero sets and zero
resumes is handle `0xa80` on the main TEB (`0x300010000`, `v39:707601`), which
recurs in v38; a later run with a thread-state dump after the park would prove
whether it is a real lost wake or a crash tail. Second candidate: `0x470`
(max=1 semaphore) parked at `v39:1636237` while its sibling `0x474` resumes
one line later - a cross-wired handoff would explain it.

Consequence: the mapping-lock owner being parked is not by itself evidence
of a Xenora wake bug. The job-graph node that never returns remains the
primary blocker, and the next run should carry the preemptive/alertable
changes plus a post-park thread-state dump rather than another broad trace.

### The boot spin is a MONITORX/MWAITX lock loop (2026-12-20)

Evidence class L (live RIP histogram on the PE, plus static decode). With
`XENORA_GUEST_RIP_HIST=1` the sampled guest RIPs collapse to two addresses:
the title spin loop at RVA `0x4fb0c27` (~55% of samples across 14.6M) and the
service trampoline `0x7f0002fd0` (`IMPORT_TRAMPOLINE_BASE_VA + 765 * 16`,
~44%). The loop is a MONITORX/MWAITX spinlock: `monitorx` on the lock word in
RDI, load and compare against `-1`, `mwaitx` with ECX=2/EAX=0, then retry.
The wait trace shows the mapping-lock acquire/release balanced (30,155 vs
30,159) and 160k futex-manager wait iterations on shared slot semaphores, so
the spin is waiting on a word its owner never releases, not leaking a lock.

`MWAITX` used to lower without any host hint (only `PAUSE` emitted ARM64
YIELD). It now emits YIELD like PAUSE, but the histogram is unchanged
(8.03M of 14.63M at the same RIP after the change): the hint is not the
problem. The real fix in progress is to lower MONITORX/MWAITX faithfully -
record the monitored address per thread, park on it through the shared-safe
word-watch path until the word is written or the timeout fires - so the
spinner stops burning the core and the owner can run. A parked spinner
still does not unblock a deadlocked owner, so the owner's wait remains the
next target if the park does not release it.

### Wait-manager slot protocol decoded (2026-12-21)

Evidence class L (live RIP/RDI/return histogram plus static decode of the
title image); no fix claimed.

The hottest guest sample is the wait-manager slot callback `0x14221c1f0`
(entered from `0x142215ea0` as `callback([waitctx+8])`, registered per slot by
`0x141ad0d60`/`0x141ad0ef0`), not a lock acquire. Decoded layouts:

- Manager `M` (0x40 bytes): `+0x00` slot array, `+0x08` queue array,
  `+0x10` class index, `+0x14` slot count, `+0x18` queue count,
  `+0x1c` waiter counter, `+0x20` running flag, `+0x28`/`+0x30`
  previous/next class.
- Slot `S` (0x40 bytes): `+0x00` registered callback token, `+0x08` manager,
  `+0x10` claim word (1 = a worker is dispatching, 0 = parked),
  `+0x18` event handle, `+0x20` slot index.
- Queue `Q` (0x6008 bytes): ring of 0x800 entries, consumer index at `+0x04`,
  sequence words at `+0x08+4*i`, entry pointers at `+0x2008+8*i`; entry `i`
  is takeable exactly when its sequence word is `i+1` (`0x144d9da60`).

The callback claims `S+0x10` with `xchg`, dequeues from `M+0x30` then `M`,
restores the claim and dispatches if it found work; otherwise it calls
`WaitForSingleObject(S+0x18, INFINITE)` and loops while `[M+0x20] != 0`. At the
sampled park the worker has already cleared its claim, so the parked waiter
owns nothing - this protocol has no owner-TID field to read. The separate
recursive lock (`0x140004b40` acquire, `0x144d9dab0` release) keeps
`{high32 owner TID, low32 bit0 held | waiter count<<1}` at `+0x00`, recursion
at `+0x10` and the spin count at `+0x1c`; release clears the owner and calls
the wake helper only when the old low half had waiter bits.

Reference divergence: Wine's `RtlWaitOnAddress` removes waiters and alerts
each TID explicitly, and the native reference port marks waiters before sleeping, while the
title's wake helper (`0x1400062d0`) can stamp the waiting state without posting
and expect a parallel recheck - the shape Xenora's cooperative default parks.

The `[wait-mgr]` dump now prints exact ring occupancy (`q=`, `ready=`,
per-queue `qN:h=,r=`) and the owner thread ids waiting on each waitable
(`t=[...]`); the rescue counts delivered ring entries when the manager
counter is readable. The discriminator for the next run: `ready>0` with every
slot parked proves a lost signal (the exact rescue applies), while `ready=0`
proves idle workers and leaves the stuck job body as the blocker.

### Wait-manager discriminator resolved: idle workers, no lost signal (2026-12-21)

Evidence class L (live dump with `XENORA_CIX_SCHED_TRACE=1` and
`XENORA_WAIT_MGR_DUMP=0x1571bfd00`). The last dump of the v73 run reads
`c0:pending=0,threads=8,q=6,ready=0`, every one of the eight slots parked
(`st=0`) with no waiting owner ids (`t=[]`), and the same shape in classes
1 and 3. Under the recorded discriminator that is the *idle-workers* case,
not a lost signal: the class rings hold no takeable entry, so the rescue
path has nothing to deliver. The blocker is the stuck job body that the
workers are not running, not a dropped wake in the wait manager.

The body is parked in the futex acquire wait (see the MONITORX/MWAITX
section): the slot callback claims a slot, finds no work, waits on the slot
event, and the busy thread spins in `WaitForSingleObject` from the futex
acquire helper. The recursive lock keeps `{high32 owner TID, low32 held |
waiters<<1}`, so the remaining question is which thread owns the word at the
stall; the wait-manager protocol itself has no owner field to read.

Consequence: stop spending runs on wait-manager rescue. The next useful
evidence is either a full host-thread executor that lets every owner run, or
a live owner dump of the recursive lock word.

### Splash to movie to BinkOpen: the first false gate (2026-12-21)

Evidence class L (static decode plus the v73 live log); no fix claimed. The
game share was unmounted, so this is from the cached PE sections and the log.

- The splash driver `0x14081b270` reads the skip byte `0x14684841e`; v73
  forced it to zero, so that gate is open. It then calls the pump
  `0x142237ba0`, which calls gate `0x14293f1e0` at `0x142237bbb` and returns
  before the callback `0x1421b8940` can run when the gate is false.
- Gate 1 needs key `0xdf7b0ec5` in the hash table at `[mgr+0x2b0]`. Live
  traces insert only four keys (`9f62d512`, `aee74b7d`, `a137ced5`,
  `c1fa30c2`); `df7b0ec5` is never inserted. That is the first measured
  false condition.
- The movie side is downstream: per-frame `0x142257700` calls
  `0x143a1aeb0`, which walks 2368-byte records and only calls
  `0x143a18620` when two record fields are nonzero under enable byte
  `0x1491874b1 == 1`. That leads to `BinkOpenWithOptions` (IAT
  `0x146794210`, index 10 of the Bink2Scarlett descriptor); the EXE does not
  import a plain `BinkOpen`. The movie state machine requires state 9 (pool
  init writes 8, a setter writes 9 only when `[movie+560]==1`, and the
  manager tick requires 9).
- The job-graph chain is the same one already recorded:
  `0x8512cc92 <- 0x9384e45e <- 0xb198ec07 <- 0x260f14aa <- 0xb8d56eb`, with
  `0xb8d56eb` completing but its notification never delivered.

So the chain is: missing packcache registration of `0xdf7b0ec5` -> splash
pump gate false -> movie callback never runs -> no BinkOpen -> no movie ->
no picker. The causal link from the splash gate to the movie is inferred, not
proven, because the movie record flags were not observable in v73.

### Watch-address base and v76 measurement (2026-12-21, evidence class L)

The `XENORA_WATCH_RIPS` list above was stated in PE file addresses.
Xenora maps the image at `0x150000000` (the PE preferred base is
`0x140000000`), so guest RIP watches need runtime addresses, i.e. file
address `+ 0x10000000`. The v75 run watched the file addresses and reported
zero hits for all ten; that was a wrong-base artifact, not evidence of
absence. The log itself shows the relocation (`cleared skip byte at
0x15684841e before the splash driver at 0x15081b270`). Corrected runtime
addresses are `0x15081b270` (driver), `0x151c1ace0` (skip-byte getter,
`mov al,[0x14684841e]`, i.e. runtime `0x15684841e`), `0x15293f1e0` (gate 1),
`0x152237ba0` (pump), `0x1521b8940` (callback), and the movie chain at
`0x153a1af27`, `0x15442ebe6`, `0x15442f056`, `0x155536e00`.

v76 (the first run with the corrected addresses, ~11 minutes before a stale
watchdog killed it) reached `splash_open=true`, 23 threads,
`storage_completed=4199`, `pipelines_created=4`, `bink_open_calls=0`. Watches
fired at `0x15293f1e0` (hits=1, `rcx=rdi=0x1c01196a30`, the packcache holder)
and `0x15081b270` (hits=1); `0x152237ba0`, `0x1521b8940`, `0x15442ebe6` and
`0x155536e00` were zero. So the driver executes and gate 1 executes, while
the pump body and the callback do not. The driver decodes as: getter
`0x141c1ace0`, `test al,al`, `jne 0x14081b2de` (skip pump; that path calls
`0x142237d50` and `0x1421b8960`); the fall-through calls `0x142258cc0` and
`0x142257e00`, builds the callback record at `rsp+0x30` and calls the pump
`0x142237ba0` at `0x14081b2cf`. v77 watches those branch and call sites to
decide whether the skip-byte branch is taken or the pump call is blocked by
the preceding calls. No fix yet; the missing fifth packcache registration is
still the open cause.

### PSO warmup size, shared-memory lowering and overlap attempts (2026-12-21, evidence class L)

Host profile of the busy core (`sample` of the worker process during a
single-slice run) put ~42% of its samples under
`Scheduler::run_thread` -> `DbtEngine::run_bounded` -> `execute` and ~37%
in guest memory resolution (`resolve_stacked` 364, `search_ending_after`
174, `SharedMemory` read/write 96+76, `RegionData::read` 79, memmove 48
of 2247 samples). The DBT was lowered to the region-locked `SharedMemory`
path for every guest load/store because `XENORA_THREADS=concurrent` alone
set the concurrent latch, even though the cooperative dispatch runs one
guest slice at a time. `guest_overlap_possible()` (concurrent mode AND
effective parallel width above one) now gates that lowering and the
inline CASAL; `concurrent_execution()` still governs executor-wide
decisions such as shared JIT capacity. Committed as `143945bf7`. Verified
by the DBT suite (278 passed), the scheduler suite (118 passed), the
loader lib suite (2606 passed, 3 pre-existing failures) and a
guest-clock-matched A/B on the title: at the same QPC the fixed build
executed 1.36x-1.45x more guest instructions (1.37e9 vs 1.01e9 steps at
qpc 3.0e8; 3.13e9 vs 2.15e9 at qpc 6.0e8).

Real overlap is not a shortcut yet. With `XENORA_CONCURRENT_PAIR=1` the
guest stops making progress at qpc ~2.2e9 with an empty ready queue (every
thread blocked, no presents), far behind the single-slice run at the same
clock. This matches the recorded simultaneous-execution concern rather
than resolving it.

Pooling COM vtable objects into shared dense arena chunks was tried and
reverted: it removed the per-object region (fewer table entries, cheaper
lookups) but made writes past a descriptor heap's CPU handle range
succeed, breaking the deliberate bounds assertion in
`phoenix_cxxxi_five_observed_heap_descriptors`. No measured speed win
justified weakening that fault detection.

The PSO burst is a genuine large warmup, not a retry loop. `[SLOT86-LIVE]`
(which had no call site on the deferral path until now) at the default
4096-entry early-memo cap and at a 262,144-entry cap (new
`XENORA_SLOT86_EARLY_MEMO_MAX` override, plus a `unique_early_keys`
counter) read requests=47,912, early-memo hits=2,490 and 45,421 distinct
keys ever stored: 95% of attempts are distinct streams, so memo capacity
cannot collapse them. Native pipeline compiles stayed at 7; every other
attempt is recorded as a deferred `DxilPipeline` COM object the guest
never releases (addresses advance monotonically).

Leaving `XENORA_FORCE_INTRO_SPLASH` unset sends the guest down its own
skip branch, where it exits at RVA `0x2237178` (an `int3` after
`test al,al` on `[rsi+0xc]`): the SEH filter returns `EXECUTE_HANDLER`,
the crash-reporter path runs, and the guest status is `0x80000003` at
qpc ~0.056e9. Forcing the splash instead keeps the guest alive in the
splash flow, where the warmup above never ends within a bounded run. The
packcache-registration chain from the previous section is unchanged and
still the recorded cause of the never-opened movie.

The packcache key discriminator was then attempted (v88): both the file
addresses and the runtime forms (`+0x10000000`) of the key compare
`0x144da2685` and the caller `0x1400f23a1` were added to `XENORA_WATCH_RIPS`.
None of the four ever executed in a bounded forced-splash run, while the
splash driver `0x15081b270` did run (the force logged clearing the skip
byte) and the movie per-frame `0x152257e00` ran once, with main ending in a
10 ms sleep-poll loop. The pump body `0x152237ba0` and gate 1
`0x15293f1e0` never ran at all, so the hash lookup that would reveal which
key the fifth registration resolves is unreachable until the driver path
returns from the splash create/movie call and reaches the pump. The only
regularly executed watchpoints were `0x1523cb280` and `0x155441be0` (tens
of thousands of hits). No fix claimed.

A stack walk of every parked thread (v89: `XENORA_STACK_WALK_RIP` over the
image, `XENORA_STACK_WALK_ALL=1`, 5 s threshold, real `.pdata` unwinding)
then named where main blocks. Its chain is
`0x1556a1e5a -> 0x155a91c0d -> 0x151d109c9 -> 0x1500661f0 -> 0x1553ebf3a -> 0x1553ec04f -> 0x15081b253 -> 0x142240da0 -> 0x1423cef51 -> Sleep`
(innermost last): the splash initialization at `0x142240da0` (called from
the function at `0x14081b24e`, before the pump driver) alternates between
allocating and sleeping inside the phase wait stub `0x1423ceeb0` at
`0x1423cef51`, i.e. it polls phase-semaphore handle `0x774`. That is the
same supply break the earlier traces recorded, now seen directly from
main's unwound stack: the stub never observes a release, the splash init
never returns, and the pump/gate never run. Meanwhile the seven pipeline
workers are parked on one semaphore (`count=0/32767`) whose futex is what
the remaining ready thread spins on. No fix claimed.

The phase-semaphore handoff was then traced (v90: `ReleaseSemaphore`
thunk `0x154daa220` watched, `XENORA_EVENT_TRACE_HANDLE=0x774`). Main polls
handle `0x774` with a zero timeout 33,902 times and **never** observes it
released; the sampled release records cover handles `0x4c0`, `0x4c4`,
`0x700`, `0x76c` (once), `0x770` and `0x7bc` only. The sync-step
`0x1423cefe0` ran exactly once (teb `0x613f00000`, the thread that later
spins in the futex), and handle `0x76c` - the first wait main does - was
posted once and consumed, after which main moved on to the `0x774` wait
that never completes. So the stall is not a lost wake on `0x774`: the
producer of its post (the sync-step, run on the pool thread) simply never
runs again. No fix claimed; next target is what job should re-enter the
sync-step and why the pool thread pops no work for it.

Also decoded in the same session: the `int3` at guest `0x152237178` is the
title's own `assert(!vector_A.empty())` inside PE `0x142236e00`. Vector A is
filled only after a per-thread VFS resolver (`[[gs:0x58]+0x7f0]`, entries at
`+0x300` with stride `0x100`, count at `+0xc04`, special index `+0xc08`, flag
`+0xc0c`) successfully opens `appdata0.rpf`; when that open fails the count is
0 and the assert fires before any append. Xenora has opened `appdata0.rpf` in
other runs, so this is an ordering or visibility problem in the per-thread
mount state, not a missing host file. The exact reason the lookup fails is
unresolved (evidence class U).

### Startup phase protocol and the circular permit wait (2026-12-21, evidence class S)

Static decode of the startup sync block at `0x14a210cb8` (PE VAs, class S):
it owns semaphores A-D (guest handles `0x768/0x76c/0x770/0x774`) and mutex M
(`0x778`). Boot `0x1423ceed0` creates them and starts the sync thread
`0x1423cefb0`; the thread posts B (`0x76c`) once, then loops: poll A, run
`0x1423cf210`, which consumes C (`0x770`) and posts D (`0x774`). The boot
driver `0x1423ca960` posts C and waits D per stage, and releases allocator
permits on word `0x147528488` only at the end of stage 5. Stage 2 sets flag
byte `0x147528484 = 1`; the sync step's `xchg` reads it and then tries to
acquire a permit on `0x147528488`, blocking at `0x1400062d0` when the word is
contended. A later static decode refuted the circular-wait link: `0x140006180` is the
acquire/wait helper and `0x1400062d0` is the release/wake helper, so the sync
step grants a permit rather than waiting for one. The remaining lead is a
slot-table livelock: a hybrid word wake can complete a parked object wait
without consuming the semaphore token, after which the guest frees the slot
while the futex word still names it.

### Skip path re-run without the forced splash (2026-12-21, evidence class L)

v95 ran the title with `XENORA_FILE_PATH_TRACE=1` and without
`XENORA_FORCE_INTRO_SPLASH`. This time the skip-path `int3` at guest
`0x152237178` did not fire: `appdata0.rpf` was admitted and opened
(`[phoenix-cvii] OpenFile ... handle=0x6f8`, log line 907), the run passed
qpc ~90M (the earlier skip-path run died at ~56M) and reached qpc ~7.7e9
with 23 live threads, 6 native pipelines and `presents=0` before it was
stopped. It still spends its time in the same guest futex spin. So the
forced-splash flag is not required, and the per-thread mount-state theory
gained no support from this run; the wait wedge remains the blocker.

### Release codegen profile experiment (2026-12-22, evidence class L)

Seven variants of LTO (fat/thin/none) x codegen-units (1/16) x target-cpu
(generic/apple-m1/apple-m5) were built from a frozen HEAD archive and benchmarked
on `dbt_bench` with rotated interleaved rounds (69 per variant, 483 runs, all
passing the in-process guest-output checks). Keep fat LTO + CGU 1: every
alternative was within +-10% on cold DBT and ~4% on warm DBT, none was consistent
across add-chain, frame-loop and checked-memory, and the committed profile had
the best add-chain cold median and the smallest binary (max RSS 8.8 MiB for all).
CGU 16 is the build-time lever (~3.4x faster builds) at ~7% cold cost and no warm
cost - a CI policy choice, not a default. `target-cpu` tuning showed no gain and
would break the one-build-runs-on-M1-M5 rule, so none is committed. One build per
variant, on a loaded host: build-time comparisons are not ranked.

### PGO experiment (2026-12-22, evidence class L)

A detached-worktree PGO run (training on dbt_bench add-chain and frame-loop plus
one software `reference` run; evaluation on the six other workloads, 201 samples,
5 order-alternated pairs) improved held-out runtime by median paired change:
interpreter 23-31%, cold DBT 6-21%, warm DBT 1-21%, with p99 also improving on
every held-out workload (the documented warm-p99 regression did not reproduce;
it came from a different dbt-only profile). Binary sizes: `xenora` CLI -1.34%,
`dbt_bench` +2.29%. Cost: ~3x build wall and CPU, ~1.5x peak compiler RSS, no
runtime RSS change. The graphics `reference` workload was +3.9% slower in median
(15/20 pairs), so PGO is justified for the CPU/DBT path, not the graphics path.
Synthetic workloads on one shared host; this is not game execution.

### 1:1 host threads: documentation reconciled with the code (2026-12-22)

Evidence class S (source and committed tests read; no new run).

`docs/executor-design.md` was reconciled with the executor as it stands.
Implemented: host threads under one execution token (`XENORA_THREADS=host`),
Mach ULW waits on addressable guest words with `WordWatch` waking from the
guest's own store (default), per-guest-thread engines over shared code and
link arenas and block caches (`XENORA_THREADS=concurrent`, still one slice at
a time), and the region-locked `GuestAccess::Shared` path with its quiescence
gate for exclusive windows. Opt-in: the token-free host executor
(`XENORA_HOST_FREE_THREADS=1`, default off because memory windows and HLE
state are not per-thread), overlapping waves (`XENORA_CONCURRENT_PAIR=1`,
width `XENORA_CONCURRENT_SLICES` default 2), and preemptive waits
(`XENORA_PREEMPTIVE_WAITS=1`). The default is the cooperative scheduler.

The v94 wedge remains the main unexplained invariant: a width-10 paired run
wedged at qpc ~0.49e9 with an empty ready queue and Ready threads whose CPUs
were absent from the thread table, so nothing could dispatch them. The CIX
bookkeeping diagnostic now names such threads, and the synthetic 1:1
semaphore-ring and event ping-pong fixtures complete heavy paired runs, but
neither explains the wedge. Default 1:1 also still needs per-thread memory and
HLE state, parked slices counted out of the wave width, and a fix for the
title's job-graph stall, which is present without overlap as well.

### Free-thread host executor is the default (2026-12-22)

Evidence class S (source read, the `host_threads` suite and the scheduler's
child-process probe run; no PE or GPU run).

`HostExecutor` now runs every body on its own host thread without taking the
execution token unless `XENORA_HOST_FREE_THREADS=0`, matching the native
reference thread model of real preemptive threads and superseding the
"default off" statement in the entry above. The token stays available as the
A/B fallback. This default flip does not fix the open blockers recorded above:
per-thread guest state and memory windows, HLE reentrancy, parked slices in
the wave width, and the unexplained v94 wedge are unchanged. Verified by the
`host_threads` module (37 passed) and
`scheduler::host_executor_tests::free_switch_controls_slice_overlap` (1
passed: unset and `=1` reach peak 2 in-flight slices, `=0` stays at peak 1).

### 1:1 host threads: the intended model (2026-12-23)

Evidence class S (source and committed tests read; no new run).

`docs/executor-design.md` now states the final intended model instead of the
earlier phase list: one host OS thread per guest thread, kernel waits that
block only the waiting host thread on the guest object, and no guest scheduler
for guest threads. The cooperative scheduler stays only as the
`XENORA_THREADS=cooperative` fallback.

Implemented today and recorded there: the token-free host executor
(`XENORA_HOST_FREE_THREADS=0` restores the token), preemptive waits in the
concurrent executor (on by default, `XENORA_PREEMPTIVE_WAITS=0` for A/B; guest
locks still behind `XENORA_PREEMPTIVE_GUEST_LOCKS=1`, default off), the
uncapped worker pool (bounded only by the 512 MiB stack budget, the 128-thread
guest cap and the instruction budget; `XENORA_CONCURRENT_SLICES` is no longer
read), per-body CPU ownership (the slice body owns and returns its
`CpuState`), and object-condition waits (a blocked wait registers on each
named object and the signal paths notify under the object lock, with the 1 s
backstop as a safety net).

Still to implement, recorded as design targets and not claimed as working: a
scoped direct executor that joins at run boundaries instead of per wave, an
explicit direct-pending thread state, APC safe points for directly running
threads, and per-thread exclusive-window accounting in place of the global
quiescence gate.

The known wedge is unchanged and unexplained: the v94 width-10 paired run
wedged at qpc ~0.49e9 with an empty ready queue while Ready threads had no CPU
in the thread table, and `one_to_one_stress` wedges at round ~220 on this host
on an unmodified `HEAD` checkout as well. No fix is claimed.

## Remaining work

The proposed 32-byte Xbox descriptor heap layout remains unverified (evidence
class U). An original PE32+ fixture exercises atomic allocator initialization
and an automatically backed descriptor heap through Xenora's guest execution
engine; this verifies the local synthetic path only. Independent acceptance,
the external executable launch and Xbox hardware comparison remain pending.

See the [current limitations](../README.md#current-limitations) for the outstanding items. The active research steps are: finish the remaining RDNA2 wave execution and mesh stages, translated texture sampling, broader resource binding and synchronization. Close independent claims, status, history and review findings against the current candidates, and verify the [runtime redistribution blockers](licenses.md#runtime-redistribution-review) before closing the redistribution gate (G11).
