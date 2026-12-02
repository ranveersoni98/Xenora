# GDeflate tiled-stream decoding

`xenora-streaming` includes an original bounded scalar Rust decoder for the public tiled GDeflate stream container. It is derived from RFC 1951, the expired public `draft-uralsky-gdeflate-00` bitstream draft, and Microsoft's public format description. It is not a translation of the reference decompressor.

Implemented behavior:

- codec identity `4`, tile count, tile table monotonicity and tile bounds;
- independent 64 KiB output tiles and exact total output sizing;
- 32-way lane state, immediate post-field packet reservation, stored blocks, static Huffman blocks, dynamic Huffman metadata, DEFLATE64 length code 285 and distance codes 30/31;
- explicit errors for malformed headers, tables, Huffman codes, invalid distances, output overrun, truncation and wrong exact output size;
- input at most 128 MiB, output at most 64 MiB, and per-tile output at most 64 KiB.

Vector provenance is pinned precisely: microsoft/DirectStorage commit `1a68f632f0c88cb69d393b02343d0f5bddc932a7` carries an MIT repository license, while the GDeflate compressor sources are marked Apache-2.0 by NVIDIA and Microsoft. Its NVIDIA libdeflate submodule is pinned at `8ba9502fb30d2bf728592d121f0d402e40c8cb05`; libdeflate carries the MIT license with NVIDIA-marked Apache-2.0 modifications. Only compressed output data generated from original plaintext is checked in; no compressor or decompressor source is copied.

The tests use plaintext authored for the test suite and compressed out-of-tree with Microsoft's public reference compressor at commit `1a68f632f0c88cb69d393b02343d0f5bddc932a7` and NVIDIA libdeflate submodule `8ba9502fb30d2bf728592d121f0d402e40c8cb05`. The compressed vectors cover stored, static, dynamic, multi-tile, long-distance DEFLATE64 and 4 MiB inputs. Negative stress rejects every short prefix of the two small vectors and exercises every byte of the small vector with three single-byte masks plus 2,048 deterministic four-byte corruption cases against the multi-tile vector. Accepted mutations must still produce exactly the declared output length. A separate 10,000-cycle repeated-decode test checks deterministic behavior. GDeflate has no cryptographic checksum, so bit changes that affect only ignored padding or produce a valid alternate encoding are not required to fail.

This remains host middleware codec infrastructure. It does not implement GPU decompression, guest COM registration, an authentic Xbox ABI, real game assets, or compatibility with commercial titles. Integration with the separately proposed DirectStorage-style host queue branch is intentionally deferred until that branch lands.
