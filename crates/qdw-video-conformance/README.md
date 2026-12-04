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
