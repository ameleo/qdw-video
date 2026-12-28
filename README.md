# qdw-video

Built for [qemu-dbus-webrtc](https://github.com/ameleo/qemu-dbus-webrtc), the WebRTC console of
QEMU virtual machines, and usable on its own.

Low-latency video encoding of a desktop, straight on the GPU's own API, or with libvpx on the
CPU, with no media framework in between; and H.264 decoding on the GPU, for what a camera
sends.

The work is split across crates, one per backend, so that each pulls in only its own system
libraries:

| Crate | What it holds | System libraries |
|---|---|---|
| `qdw-video` | The frames, settings, packets and errors, the `VideoEncoder` trait, the AV1 and HEVC headers, and the H.264 parsing and reference pictures | none |
| `qdw-video-vaapi` | The encoders of Intel and AMD GPUs, and their H.264 decoder, on VA-API | libva |
| `qdw-video-software` | VP9 on the CPU (`CpuEncoder`) | libvpx |
| `qdw-video-conformance` | The streams decoded by reference decoders and compared with what went in; the benchmark | (not published) |

Each crate is in `crates/`.

A frame goes in, and comes back encoded before the call returns. No frame is held back and
none refers to a later one. A keyframe is made when asked, and only then; the bitrate changes
with the next frame, without a keyframe. The frames may come at any rate: the rate control
follows the one they really come at.

The bitrate stays within the codec's highest level in the Main tier: 160 Mbit/s in AV1 (level
6.3), 240 Mbit/s in HEVC (level 6.2), twice that in 4:4:4 and 2.5 times in 4:4:4 10 bits. A
higher maximum is brought down to it (`Settings::codec_ceiling`) rather than refused. VP9
streams say no level; they are kept within the WebM project's highest VP9 level (6.2), 480
Mbit/s, all the same.

```rust
use qdw_video::{Codec, Settings, VideoEncoder};
use qdw_video_vaapi::Encoder;

let mut encoder = Encoder::open(None, Settings::new(Codec::Av1, 10_000_000))?;
let packet = encoder.encode(&frame, false)?; // packet.data: an AV1 temporal unit
encoder.set_bitrate(6_000_000)?;
```

## What it does today

| Codec | Where | Chroma | Depth | Headers | Checked with |
|---|---|---|---|---|---|
| AV1 | VA-API, low-power encoder | 4:2:0 | 8, 10 bits | written here, from the AV1 specification 1.0.0 errata 1 | dav1d, libaom |
| HEVC | VA-API, low-power encoder | 4:2:0, 4:4:4 | 8, 10 bits | written here, from Rec. ITU-T H.265 (08/2021) | FFmpeg |
| VP9 | VA-API, low-power encoder | 4:2:0, 4:4:4 | 8 bits | the driver's | libvpx, FFmpeg |
| VP9 | CPU, libvpx (`CpuEncoder`) | 4:2:0, 4:4:4 | 8 bits | libvpx's | libvpx, FFmpeg |

On the GPU, a frame in a DMA-BUF (`Encoder::import`) is read by the GPU where it is; a linear
one whose rows are not of whole 64 bytes is first copied, by the GPU, as Intel's video
processing misreads such rows. A frame in memory is copied to GPU memory first. Either is
converted to YUV by the GPU's video processing (BT.601, limited range), then coded. On the
CPU, the conversion is the same, on several threads.

Measured at 3440x1440: HEVC 4:4:4 from memory, about 10 ms a frame on the A380, 2 of them the
copy; VP9 4:4:4 about 20 ms on the A380, 40 to 50 on the CPU (five or six cores).

## Quality against bitrate

Each encoder at a constant bitrate of 2, 4 and 8 Mbit/s, fed in real time, against x264
(`-preset veryfast -tune zerolatency`, bitrate, maximum rate and buffer at the target) as the
H.264 reference. Two 1080p scenes: a page of small coloured text-like marks scrolling by 6 rows
a frame (300 frames at 30 fps), and 10 s of the
[Sintel trailer](https://download.blender.org/durian/trailer/) (© Blender Foundation,
CC BY 3.0). Each stream is decoded to raw YUV and compared frame for frame with what went in.
Higher is better; each point is placed at the bitrate the encoder actually used.

![Scrolling text: PSNR of the luma plane against bitrate](docs/images/quality-text.svg)

![Coloured text: PSNR of the U plane against bitrate](docs/images/quality-text-colour.svg)

![Video: VMAF against bitrate](docs/images/quality-video.svg)

| Scene, score | Target | AV1 | VP9 | VP9 4:4:4 | HEVC | HEVC 4:4:4 | x264 |
|---|---|---|---|---|---|---|---|
| Text, PSNR-Y (dB) | 2 Mbit/s | **38.2** | 28.4 | 26.2 | 23.9 | 23.5 | 22.3 |
| | 4 Mbit/s | **45.7** | 36.0 | 32.3 | 28.2 | 28.0 | 31.1 |
| | 8 Mbit/s | **52.7** (4.2 used) | 44.6 (5.0 used) | 41.5 | 32.4 | 32.0 | 39.5 |
| Text, PSNR-U (dB) | 2 Mbit/s | 25.5 | 25.2 | 27.8 | 25.4 | **28.3** | 25.2 |
| | 4 Mbit/s | 25.8 | 25.7 | 32.2 | 25.7 | **33.3** | 26.0 |
| | 8 Mbit/s | 25.8 | 25.8 | **41.1** | 25.8 | 37.4 | 26.5 |
| Video, VMAF | 2 Mbit/s | **97.6** | 96.1 | 94.9 | 96.2 | 95.3 | 85.7 |
| | 4 Mbit/s | 98.6 | 98.2 | 97.9 | **98.7** | 98.4 | 96.4 |
| | 8 Mbit/s | 99.0 | 98.9 | 98.7 | **99.1** | 99.0 | 98.7 |

On text, AV1 at 2 Mbit/s is close to x264 at 8; on video, the hardware encoders at 2 Mbit/s
are above x264 at 4. In 4:2:0 the colour planes stay near 26 dB whatever the bitrate; 4:4:4
is what keeps coloured text sharp. On this GPU, HEVC is weak on scrolling text. Encoding a
1080p frame took 4.2 to 4.9 ms in AV1 and HEVC, 8.3 to 10.3 ms in VP9.

Measured on 2026-12-22 with qdw-video 0.3.1: Intel Arc A380, iHD 25.2.6, Enterprise Linux 10,
Intel Core i5-13400F; x264 0.164, FFmpeg 7.1.5, libvmaf 3.0.0 (default model), dav1d 1.5.4.
One clip of each kind, at one resolution, on one GPU. VMAF is trained on natural video, so the
text scene is scored with PSNR; the Sintel clip already carries its own H.264 artefacts.
[`measure.sh`](crates/qdw-video-conformance/README.md) repeats the measurement.

## Decoding H.264

`H264Decoder` decodes an H.264 byte stream on the GPU, one access unit at a time, and gives
each picture back in memory, as NV12, cropped: a WebRTC client's camera, made a camera of the
guest. The stream is read and the reference pictures derived here, from Rec. ITU-T H.264
(V16, 06/2026); the GPU decodes the macroblocks. A picture comes out as soon as the stream
lets it (at once when nothing is reordered: its VUI says so, or its picture order count is of
type 2). After a lost picture, the pictures that need it are refused until the next IDR
picture: the caller asks for a keyframe.

The stream may come from anyone: each call takes one access unit, with one picture, so that a
few bytes cannot decode to gigabytes. A picture of more slices than macroblocks, a PPS past
4 kB and a format the GPU's profile does not take, at any IDR picture, are errors.

```rust
use qdw_video_vaapi::H264Decoder;

let mut decoder = H264Decoder::open(None)?;
for frame in decoder.decode(&access_unit)? {
    // frame.data: NV12, frame.width x frame.height
}
```

Progressive pictures in 8-bit 4:2:0, in the Constrained Baseline, Main and High profiles; coded
fields, monochrome, slice groups and data partitioning are refused. Checked on the A380 (iHD
25.2.6) against the ITU-T conformance streams of these profiles (the AVCv1 and FRExt suites,
113 streams, every picture identical to the reference decoder's), and in the tests against
FFmpeg. About 2.5 ms a 1080p picture, the copy to memory included.

The parsing and the derivation of the reference pictures follow the structure of
[cros-codecs](https://github.com/chromeos/cros-codecs) (BSD-3-Clause, notice in
`crates/qdw-video/src/h264/mod.rs`).

## Hardware support

A backend may be merged without the project owning the hardware it runs on. What each
combination of hardware, driver, codec, chroma and depth has been through is shown here, with
who checked it, so that "supported" always says how far.

| Level | What it means |
|---|---|
| implemented | The code exists and builds in CI; it has not been run on this hardware. |
| smoke-tested | [`qdw-video-report`](#reporting-your-hardware) encodes on this hardware, but not every check passes. |
| conformance | `qdw-video-report` passes every check: a keyframe on request and only then, read from the stream; a bitrate change followed (noise at 8 then 2 Mbit/s); the stream in the chroma and depth asked for, decoded by every reference decoder FFmpeg has (dav1d and libaom for AV1, FFmpeg's for HEVC, libvpx and FFmpeg's for VP9) at 35 dB or more in luma and chroma; a 1080p frame encoded. |
| stable | Conformance, and in daily use by the maintainers through a release. |

### Checked

| Hardware | Driver, system | AV1 | HEVC | VP9 | Checked by |
|---|---|---|---|---|---|
| Intel Arc A380 (PCI 8086:56a5) | iHD 25.2.6, VA-API 1.22, Rocky Linux 10.3 | conformance: 4:2:0, 8 and 10 bits | conformance: 4:2:0 and 4:4:4, 8 and 10 bits | conformance: 4:2:0 and 4:4:4, 8 bits | maintainers, 2026-12-04 |
| AMD GPUs | Mesa radeonsi, VA-API | implemented | implemented | — (no VP9 encoder in radeonsi) | no report yet |
| CPU, x86-64 (Intel Core i5-13400F) | libvpx 1.14.1, Rocky Linux 10.3 | — | — | conformance: 4:2:0 and 4:4:4, 8 bits | maintainers, 2026-12-04 |

No combination is `stable` yet. NVIDIA GPUs need the NVENC backend, which does not exist yet
([Not there yet](#not-there-yet)).

### Reporting your hardware

On a machine with the development files of libva and libvpx, and FFmpeg for the reference
decoders:

```sh
cargo run --release -p qdw-video-conformance --bin qdw-video-report > report.md
```

It takes about a minute per GPU, and prints the system (OS, kernel, CPU, the GPU's PCI id,
its driver, the versions of VA-API, libvpx and FFmpeg), then a row for each codec, chroma and
depth: whether the driver announces it, whether it encodes, each check, the time to encode a
1080p frame (mean, 95th and 99th percentiles), and the level reached. Paste `report.md` into a
[hardware report](https://github.com/ameleo/qdw-video/issues/new?template=hardware_report.yml);
the table above takes its results, with a link to it.

A report is a witness, not a proof: it says what the tool measured on one machine, with one
driver. A result that differs from the table is worth reporting too.

## Not there yet

- NVENC, for NVIDIA GPUs: a `qdw-video-nvenc` crate.
- Recovery from a lost frame without a keyframe (long-term reference pictures).

## Building

`qdw-video-vaapi` needs the development files of libva (`libva-devel`, `libva-dev`),
`qdw-video-software` those of libvpx (`libvpx-devel`, `libvpx-dev`); both need libclang, which
generates the bindings from the installed headers.

```sh
cargo test -p qdw-video-conformance   # the GPU's tests are skipped where no GPU encodes
BENCH_CODEC=av1 cargo run --release -p qdw-video-conformance --example bench -- 1920 1080 300 420 8 10000 out.obu
```

The tests decode the streams with `ffmpeg`, when it is installed, and compare the pictures
with what went in, in YUV.

## Not to come

libvpx is the one C codec library here, for VP9 on the CPU. No other is to come (no x264, no
FFmpeg): the encoders are written on the drivers' own APIs.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md): commits signed off (DCO), no contributor license
agreement.

## Licence

[Mozilla Public License 2.0](LICENSE).
