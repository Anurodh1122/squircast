# Third-party code in mirror-audio

## iPhone-location-spoofer (MIT, Copyright (c) 2026 YK3D)

The decoder setup in `src/decode.rs` (the AudioSpecificConfig `F8 E6 50 00`, raw transport,
one RTP payload per access unit) is taken from `standalone/src/screen/mod.rs`.

Permission is hereby granted, free of charge, to any person obtaining a copy of this software
and associated documentation files (the "Software"), to deal in the Software without
restriction, including without limitation the rights to use, copy, modify, merge, publish,
distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or
substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

## Fraunhofer FDK AAC (via the `fdk-aac` / `fdk-aac-sys` crates)

The Rust bindings are MIT. The C++ library they compile and link statically is under the
"Software License for The Fraunhofer FDK AAC Codec Library for Android" (full text: `NOTICE`
in the `fdk-aac-sys` crate's `aac` folder). It is not an OSI/GPL-compatible licence. Binary
distributions must include that licence text and say where to get the FDK source; no licence
fee may be charged for the library; and it grants **no patent licence** (AAC patents are
licensed separately, e.g. through Via LA).
