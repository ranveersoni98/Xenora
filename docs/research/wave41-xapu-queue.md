# Wave 41: tagged APU command queue

The five native-name registrations are experimental partial services, reachable
only by the original XAP1 fixture protocol. This is not a verified Xbox ABI.
The public Microsoft GDK index lists the functions but not their contracts:
https://github.com/microsoft/XBOX-GDK-dotnet/blob/f8c3438aa366fbbb662d8a5e724021a9d0b65f5d/eng/gdk-learn-index.json

Fixture connect takes a 24-byte config (six u32 words: XAP1, streams, commands
per stream, scratch bytes, zero, zero), a 16-byte output (guest scratch pointer
and zero event), and a u64 handle output. Commands are 24 bytes: kind, stream,
sequence, zero options, opaque u64 context. Only activation (1) and deactivation
(2) are supported. Each accepted command generates one 80-byte FIFO result with
its first 24 bytes copied from the command and the remaining bytes zero.
Optional u32 counters are cumulative. Disconnect requires zero flags, no active
streams, no pending results. No native event, Opus/XMA decoding, DSP processing,
GPU resource or proprietary payload support is claimed. Unknown commands and
untagged connections return E_NOTIMPL. Registry presence is not native coverage.
