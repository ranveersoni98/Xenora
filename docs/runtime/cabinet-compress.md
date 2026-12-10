# cabinet.dll compression and Cabinet archives

Xenora exposes a bounded `cabinet.dll` surface for the public Windows
Compression API, a Cabinet reader and writer, and the callback-driven FCI and
FDI interfaces. The implementation is split between `xenora-compress`
(`#![forbid(unsafe_code)]`) and typed loader services. FCI and FDI with real
guest callbacks are described in [cabinet.dll FCI and FDI](cabinet-fci-fdi.md);
the general-purpose codecs and the LZX decoder are in
[Compression codecs](compression-codecs.md).

## Implemented codecs

- MSZIP: RFC 1951 stored/fixed/dynamic DEFLATE decoding, `CK` block headers,
  32 KiB blocks and the public inter-block dictionary rule. The Compression
  API's MSZIP compressor emits valid stored DEFLATE blocks rather than claiming
  a competitive ratio. The Cabinet writer (`cab::CabBuilder`, used by FCI)
  compresses MSZIP folders with the real DEFLATE encoder, primed with the
  previous 32 KiB of each folder.
- LZX: a decoder for Cabinet folders (windows 2^15 to 2^21), used by `FDICopy`
  and `cab::Cabinet::extract`. There is no LZX compressor.
- XPRESS: public `[MS-XCA]` Plain LZ77 compression and decompression, including
  the extended-length half-byte sharing state and both Microsoft examples as
  exact vectors.
- XPRESS_HUFF: canonical 512-symbol table parsing, MSB-first 16-bit coding
  units, literals, matches, interleaved byte/u16/u32 long-length extensions
  and distance suffix bits. Xenora's bounded compressor uses a complete uniform
  nine-bit canonical tree and a greedy LZ77 parser. Multi-block streams are
  round-tripped, including the deferred-word layout that determines where
  interleaved length bytes land. The uniform tree is valid but not dense;
  frequency-optimized Huffman compression remains future work.
- Zstandard: an original clean-room RFC 8878 decoder in `zstd/` covers
  standard/skippable/concatenated frames, canonical Huffman literals, FSE
  sequences, repeat offsets, xxHash-64 content checksums and raw/formatted
  dictionaries. It is decode-only and bounded; no host Zstandard library is
  linked. Its DirectStorage use is documented in `dstorage-zstd.md`.
- LZMS: complete pure-Rust adaptive range/Huffman/LZ/delta decoding and valid
  compression are vendored from ms-compress 0.2.1 at upstream commit
  `96ab465bfbb7eba0f82b2cb279e486079c8cc46d`, preserving LGPL-2.1-or-later
  copyright and license text in `crates/compress/src/lzms/`. This component is
  **not** represented as clean-room `[MS-XCA]` work because the current public
  MS-XCA document does not specify LZMS. MSZIP, XPRESS and XPRESS_HUFF remain
  implemented from public Microsoft documentation.

Raw exact-size inputs are treated as the Compression API's unexpanded block
representation. Buffer mode implements the reverse-engineered 24-byte header
and per-chunk sizes used by Windows; that container is not part of the normative
public MS-XCA text and is documented as compatibility behavior rather than a
specification claim.

## Services and FDI

The typed runtime registers compressor/decompressor creation, reset, query,
information-class validation, close, compression and decompression entry points.
Null and short output buffers write the required size and fail with
`ERROR_INSUFFICIENT_BUFFER` (122); malformed compressed input fails with
`ERROR_BAD_COMPRESSION_BUFFER`; closed or foreign handles use invalid-handle
errors.

`FDICreate`, `FDIIsCabinet`, `FDICopy` and `FDIDestroy` have two modes. When the
caller supplies the seven file routines, they are the full callback interface
and re-enter the guest for every open, read, seek, write, close and
notification; see [cabinet.dll FCI and FDI](cabinet-fci-fdi.md). When all seven
are null, the older bounded reader serves the synthetic drive: `FDIIsCabinet`
accepts a synthetic kernel file handle, and `FDICopy` extracts uncompressed,
MSZIP and LZX cabinets next to the cabinet without calling the notify routine.
Quantum and other unsupported compression types are refused explicitly. The
five `FCI*` services build cabinets through guest callbacks in the same page.

## Evidence and limits

`cargo test --locked -p xenora-compress` covers codec round trips, independent
zlib and Zstandard oracle bytes, including a three-block sliding-dictionary chain, Microsoft XPRESS examples, truncation/corruption robustness,
MS-CAB checksum validation and a two-file cabinet. The original PE32+ witness in
`fixtures/pe/cabinet-compress/` passes locally under the ARM64 DBT at quanta 1
and 64 and under the x86-64 interpreter. It exercises MSZIP, XPRESS,
XPRESS_HUFF and LZMS buffer round trips, size queries, corrupt streams, closed
handles, information classes, `FDIIsCabinet` and extraction of a synthetic
multi-file MSZIP cabinet in the null-routine mode. The separate witness in
`fixtures/pe/cabinet-fci-fdi/` covers the callback mode.

Compression ratio is deliberately not claimed as optimal. No Windows or Xbox
comparison, commercial title, independent maintainer acceptance or game
execution is claimed.
