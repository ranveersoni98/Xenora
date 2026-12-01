# Wave 40: CPU BVH fixture bridge

Three partial native-name registrations correspond to the constructor, destructor
and Morton width setter identified by MSVC decorated names. They are valid only
on explicitly reserved fixture storage, with a null device and false constructor
flag. They do not implement the native Xbox object layout. Native callers passing
a real ID3D12Device11 or ordinary object storage halt rather than receive fake success.
The private fixture ABI uses Reserve(out), Release(object), Prebuild(count,out16),
Build(object,items,count,out,capacity), ValidateCopy(src,len,dst,capacity).
The input primitive format is 28 bytes: u32 ID followed by six f32 bounds values.
The output is Wave 27's XBVH portable format, not GPU memory or a DXR structure.
Build validates bounds, duplicate IDs, output sizes and the object ownership.
ValidateCopy parses and rebuilds the structure before writing a canonical copy.
The four native GPU build/copy/prebuild/rehydrate exports remain unresolved.
No SDK layout, command list, GPU device or commercial boot conformance is claimed.
