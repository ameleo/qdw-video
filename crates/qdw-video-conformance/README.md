# qdw-video-conformance

The streams of every encoder backend, decoded by reference decoders (FFmpeg, dav1d, libaom,
libvpx, when installed) and compared with what went in, in YUV; `qdw-video-report`, which checks a machine's encoders for a
[hardware report](../../README.md#reporting-your-hardware); and the benchmark. Not
published: it only tests the `qdw-video-*` crates.

```sh
cargo test -p qdw-video-conformance
cargo run --release -p qdw-video-conformance --bin qdw-video-report > report.md
BENCH_CODEC=hevc cargo run --release -p qdw-video-conformance --example bench
```

`measure.sh` measures quality against bitrate: each hardware encoder, and x264 as the H.264
reference, on 1080p scrolling text and 10 s of the Sintel trailer, at 2, 4 and 8 Mbit/s,
encoded in real time at a constant bitrate. Each stream is decoded to raw YUV and compared
frame for frame with what went in (VMAF, SSIM, PSNR of each plane); `charts.py` draws the
results. It needs FFmpeg with libvmaf, libdav1d and libx264, and downloads the clip (14 MB,
checked against its SHA-256).

```sh
crates/qdw-video-conformance/measure.sh /tmp/measure
```
