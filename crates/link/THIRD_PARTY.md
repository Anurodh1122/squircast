# Third-party code in mirror-link

## iDevBench (standalone edition)

https://github.com/YK3D/iPhone-location-spoofer, directory `standalone/src` only (MIT).
`browser/` in that repository is GPL and was not used.

Ported and changed: `screen/session.rs` (stream setup, feedback, input, rotation),
`screen/hevc.rs` (RTP/HEVC depacketiser), `screen/mod.rs` (button and gesture tables),
`device/idev.rs` (device discovery, pairing, error texts).

```
MIT License

Copyright (c) 2026 YK3D

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Libraries and downloads

- `idevice` (https://github.com/jkcoxson/idevice), MIT, changed: see `third_party/idevice/SQUIRCAST.md`.
- The developer disk image is Apple's. It is not shipped; it is downloaded at run time from
  https://github.com/doronz88/DeveloperDiskImage into `%LOCALAPPDATA%\squircast\ddi`.
- Which image iOS 27 takes (the Cryptex one, through `cryptexd`) follows notes in
  https://github.com/Derrors/iphone-control (MIT). No code was copied from it.
