# Third-party notices

DeviceSteer adapts code from the projects below. Files that copy or closely follow their code say
so at the top, with the source path.

The packages DeviceSteer depends on (Rust crates, npm packages) aren't listed here. Their licenses,
with this file, are in `THIRD_PARTY_LICENSES.txt` inside every macOS and Windows build:
`DeviceSteer.app/Contents/Resources/` on macOS, the install folder on Windows.
`app/notices/generate.mjs` writes it from the lockfiles.

## iphone-cli

<https://github.com/HyunSeob/iphone-cli>

Adapted: CoreDevice request building, stopping streams by `RemoteSSRC`, the media-session
bring-up, HID input timing (including the wait after attaching a keyboard), `getdisplayinfo` parsing, the accessibility subscription, NSKeyedArchive reader, dump format,
attribute table and tree walk, the log capture's entry shape, app filter and ring buffer
(`crates/core/src/coredevice.rs`, `media.rs`, `input.rs`, `display.rs`, `ax/`, `video.rs`, `mp4.rs`,
`record.rs`, `syslog.rs`); the fix to a flush that sent bytes twice and its tests
(`vendor/jktcp/src/adapter.rs`).

```text
MIT License

Copyright (c) 2026 HyunSeob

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

## jktcp

<https://github.com/jkcoxson/jktcp>

`vendor/jktcp` is a copy of jktcp 0.1.8 (idevice's userspace TCP stack) with one fix, used in place
of the crates.io release until a release has it (docs/PITFALLS.md #86).

```text
MIT License

Copyright (c) 2026 Jackson Coxson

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

## Instrument Sans and IBM Plex Mono

<https://github.com/Instrument/instrument-sans>, <https://github.com/IBM/plex>

The homepage serves Instrument Sans (variable, Latin subset) and IBM Plex Mono (400 and 500, Latin
subset) from `site/fonts/`, taken from the Fontsource packages `@fontsource-variable/instrument-sans`
and `@fontsource/ibm-plex-mono` 5.3.0, under the SIL Open Font License 1.1. The licenses are in
`site/fonts/OFL-InstrumentSans.txt` and `site/fonts/OFL-IBMPlexMono.txt`.
