# Third-party components

## Bundled in this repository

| File | Project | Version | License |
|---|---|---|---|
| `web/opus-decoder.min.js` | [opus-decoder](https://github.com/eshaz/wasm-audio-decoders) (wasm-audio-decoders), Copyright 2021-2025 Ethan Halsall | 0.7.11 | MIT |
| `web/flac-decoder.min.js` | [@wasm-audio-decoders/flac](https://github.com/eshaz/wasm-audio-decoders), Copyright 2021-2025 Ethan Halsall | 0.2.10 | MIT |

Both files are the unmodified `dist/*.min.js` builds from npm (via jsDelivr). They embed WebAssembly builds of libopus (BSD-3-Clause) and libFLAC (BSD-3-Clause).

## Linked into the executable (via Cargo)

- libopus (through the `opus` / `audiopus_sys` crates), BSD-3-Clause
- LAME (through `mp3lame-encoder`), LGPL-2.0-or-later
- flacenc, Apache-2.0 or MIT
- cpal, tray-icon, axum, tokio and other crates listed in `Cargo.lock`, under their own licenses

Note: LAME is LGPL and is linked statically. If you distribute a built `tailsound.exe`, make sure you comply with the LGPL (for example by offering the object files or this source so that users can relink).
