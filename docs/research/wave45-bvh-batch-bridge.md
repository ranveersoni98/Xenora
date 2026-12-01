# Wave 45: tagged CPU BVH batch bridge

Extends the Wave 40 object registry and the Wave 27 deterministic CPU reference.
The four decorated names identify argument positions, not the native descriptor
layouts. Every new operation requires a live explicitly reserved CPU fixture
builder and a private tag (0x5842564834350001) in the command-list or stream
argument. This is deliberately NOT an Xbox DXR command-list implementation.

Fixture contracts (all addresses are guest virtual addresses):
- Build(this,tag,batch_count,records): each 32-byte LE record consists of four
  u64 fields: primitive pointer, primitive count, destination, destination capacity.
- Rehydrate(this,tag,batch_count,records,0): same records, with source XBVH pointer
  and serialized byte length in the first two fields. HRESULT return.
- Copy(this,tag,dst,src,0x58423435): canonical validated XBVH copy; destination
  must have sufficient mapped writable storage for the validated source length.
- Prebuild(this,count_ptr,tag,out16): count_ptr points to a u64 primitive count;
  output is two u64 values (CPU node count and XBVH bytes), NOT D3D12 prebuild info.

Batches permit 1–16 records and at most 65536 primitives total. Sources are
snapshotted, output ranges checked for overlap with each other, the descriptor
array and all tracked builder objects, and every tree validated before writes.
Malformed and unsupported inputs do not report successful commands. Void
methods halt on failure; rehydrate returns a failure HRESULT. There is no real
GPU raytracing, native acceleration structure format or verified console ABI.
The four registrations are partial fixture coverage only. A registry-only
missing count is not a native execution or compatibility measure.
