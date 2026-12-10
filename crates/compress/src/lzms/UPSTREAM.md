# LZMS upstream record

The LZMS implementation is a Rust adaptation of public wimlib source. It is
not clean-room code. Source repository:
<https://github.com/ebiggers/wimlib>. Exact source revision:
`cd5e231c348c255ae5088873b5a66ee0eb96fa07`, the peeled commit of
`v1.14.5` (annotated tag `77e0e2b4896e462a7ec21f59d2092ee4df2d94f4`).

| Upstream file | License at the pinned revision | Relationship |
| --- | --- | --- |
| `src/lzms_decompress.c` | LGPL-2.1-or-later; copyright (C) 2013–2016 Eric Biggers | Decoder algorithm adapted into `mod.rs` with Rust bounds checks and owned buffers. |
| `src/lzms_common.c` | LGPL-2.1-or-later; copyright (C) 2013–2016 Eric Biggers | Shared LZMS coding rules adapted into `mod.rs`. |
| `src/lzms_compress.c` | LGPL-2.1-or-later; copyright (C) 2013–2015 Eric Biggers | Encoder algorithm adapted into `lzms_encode.rs`; Xenora uses bounded greedy parsing rather than upstream's near-optimal parser. |
| `src/compress_common.c` | MIT; copyright 2022 Eric Biggers | Shared compression algorithm material adapted into `mod.rs`. The notice is preserved below. |
| `include/wimlib/lzms_constants.h` | The repository's `COPYING` offers GPL-3.0-or-later for all project files, and LGPL-2.1-or-later for libwim where permitted; this header has no separate notice. | LZMS format constants adapted into `mod.rs`. |

The upstream LGPL files retain their copyright identification in the Rust
source and this record. The LGPL-2.1 license text is in
`LICENSE-LGPL-2.1`. Xenora's changes include Rust translation, checked input
and output bounds, fallible workspace allocation, crate-level error types,
and the bounded encoder policy described above. The upstream files are not
included verbatim. This attribution records source provenance; it does not
establish Xbox hardware compatibility or independent acceptance.

The following MIT notice belongs to `src/compress_common.c` at the pinned
revision and is retained for its adapted material:

> Copyright 2022 Eric Biggers
>
> Permission is hereby granted, free of charge, to any person obtaining a copy
> of this software and associated documentation files (the "Software"), to deal
> in the Software without restriction, including without limitation the rights
> to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
> copies of the Software, and to permit persons to whom the Software is
> furnished to do so, subject to the following conditions:
>
> The above copyright notice and this permission notice shall be included in
> all copies or substantial portions of the Software.
>
> THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
> IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
> FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
> AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
> LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
> OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
> SOFTWARE.
