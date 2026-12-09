# Host GameInput-style device and reading model

`xenora-gameinput` is an original host-only middleware model informed by
public Microsoft GameInput concepts. It provides deterministic synthetic
keyboard, mouse and gamepad devices plus immutable timestamped input snapshots.
It is not the Windows or Xbox GameInput ABI, does not implement COM or vtables,
does not register guest services, does not implement XInput and does not
capture physical macOS HID devices.

## Guest GameInput v0 gamepad polling

The loader's GameInput v0 service can poll gamepad snapshots already published
to the runtime's XInput slots. With no connected slot, it returns
`GAMEINPUT_E_READING_NOT_FOUND` and clears the output pointer. For a null device
filter and an input-kind mask containing `GameInputKindGamepad`, it copies the
most recently published snapshot among connected slots. A new connection or a
change in gamepad state updates the slot's publication time. Repeating the
same state or updating only battery or vibration metadata preserves its
timestamp and order. Publications with the same timestamp are ordered by
arrival at the slot publisher. A connected device filter selects its own slot,
regardless of which slot published last. A disconnected device filter returns
`GAMEINPUT_E_DEVICE_DISCONNECTED` and clears the output pointer.

Each successful poll owns an immutable `IGameInputReading` until its final
`Release`, including across disconnect or release of the factory interface.
It exposes COM identity, input kind, publication time in microseconds on the
same clock as `GetCurrentTimestamp`, and the public v0 gamepad state.
Looking up the same snapshot more than once can return distinct reading objects. Buttons are
remapped to the v0 enum, triggers are normalized to [0, 1], and each signed
axis maps both endpoints to [-1, 1]. The Guide bit has no v0 gamepad-state
counterpart. Each reading retains its device. `GetDevice` gives the caller a
reference to the same `IGameInputDevice` for one uninterrupted host-published
slot connection. The device supports `QueryInterface`, `AddRef`, `Release`, and
`GetDeviceStatus`. It reports connected and input-enabled while that
publication is live. After an explicit disconnect, retained references stay
valid and report zero status. A later connection of the same slot gets a new
identity. A physical replacement without a published disconnect is outside
this identity model.

`GetNextReading` and `GetPreviousReading` walk the published snapshots in
arrival order, including state changes between guest polls. The history covers
up to 500,000 microseconds and 128 publications per XInput slot. The same kind
and optional device filters apply to both directions. An explicit device
filter applies to one connection, so a reconnect cannot return its former
connection's history. Without a device filter, recent snapshots can still
identify a disconnected device. A valid reference outside the retained history yields
`GAMEINPUT_E_REFERENCE_READING_TOO_OLD`. Poll `GetCurrentReading` to resample.
A retained reference with no matching adjacent snapshot returns
`GAMEINPUT_E_READING_NOT_FOUND`. Current polling still returns the latest
connected state when its publication is older than the history window.

Up to 128 reading objects and 128 device objects can be live at once. The
history stores snapshots independently of those references. Device information,
timestamp-based lookup, sequence numbers, readings for other input kinds,
and host-generated callbacks remain unsupported in the guest service.

Public ABI references include Microsoft's [v0 header](https://github.com/microsoftconnect/GameInput/blob/4a3150cbe27d5fa7bad98dbacd79a40152e4b05e/include/v0/GameInput.h),
[GetCurrentReading](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/input/gameinput/interfaces/igameinput/methods/igameinput_getcurrentreading),
[GetNextReading](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/input/gameinput/interfaces/igameinput/methods/igameinput_getnextreading?view=gdk-2510),
[GetPreviousReading](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/input/gameinput/interfaces/igameinput/methods/igameinput_getpreviousreading?view=gdk-2604),
[GetTimestamp](https://learn.microsoft.com/en-us/xbox/gdk/docs/reference/input/gameinput/interfaces/igameinputreading/methods/igameinputreading_gettimestamp),
[GetDevice](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/input/gameinput/interfaces/igameinputreading/methods/igameinputreading_getdevice),
and [GameInputGamepadState](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/input/gameinput/structs/gameinputgamepadstate).

## Devices and lifecycle

`GameInputHost` starts empty. A caller explicitly connects a synthetic
`DeviceDescriptor` with a keyboard, mouse or gamepad kind, printable ASCII
display name of at most 128 bytes, and public fixture vendor/product values.
At most 16 devices may be connected. Connection IDs are process-local,
monotonic and never reused. Disconnecting a device keeps its immutable metadata
and historical snapshots queryable but rejects new readings.

Closing the host expires subsequent device, reading, registration and dispatch
operations. Already returned snapshots remain ordinary immutable values owned
by their callers.

## Readings

Producers publish complete state snapshots with explicit nonzero microsecond
timestamps. A timestamp cannot regress for one connection episode. Payload kind
must match device kind:

- gamepad button bits, two 16-bit triggers and four signed 16-bit stick axes;
- keyboard bitmask lanes for virtual keys 0 through 255;
- mouse x/y/wheel values and independent button bits.

The exact semantics are Xenora host-model semantics, not a claim about the
numeric layout of Microsoft's ABI. At most 1,024 readings are retained across
all devices; oldest snapshots are evicted only after newer snapshots exist.
Queries support newest/current, sequence-next, sequence-previous and
latest-at-or-before-timestamp lookup across all devices, one device or one
device kind.

## Callback dispatch

At most 64 device callbacks may be registered. Connect and disconnect events
are queued per callback, each bounded to 256 undispatched events. If any active
queue is full, the lifecycle operation fails before mutating device state, so
backpressure is explicit and atomic. `dispatch_device_callbacks` invokes queued
callbacks only when the input-state lock is not held. `stop_callback` prevents
future collection and dispatch; `unregister_callback` removes the callback and
discards pending events.

## Unsupported contracts

No physical controller capture, keyboard-layout translation, guide-button
handling, aggregate-device emulation, temporal interpolation beyond exact
snapshot lookup, XInput shaping/rumble, COM object model, thread-dispatcher
object ABI, guest registration or commercial-title behavior is implemented or
claimed.

## Local verification

On Apple M1 Max with Rust debug tests, `cargo test --offline -j 4 -p
xenora-gameinput` passed all 8 integration tests. Coverage includes exact
query ordering, malformed descriptors, wrong payload kinds, zero and regressed
timestamps, device/table lifecycle bounds, callback FIFO order, stop and
unregister behavior, atomic callback backpressure, retained-history eviction,
four-thread independent-device publication with all 25 readings per device
preserved, and 10,000 connect/publish/disconnect churn cycles. This is local
synthetic host evidence only.
