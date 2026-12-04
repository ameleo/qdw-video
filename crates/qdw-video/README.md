# qdw-video

Low-latency video encoding of a desktop: what every backend shares. The frames, settings,
packets and errors, the `VideoEncoder` trait, and the AV1 and HEVC headers written from their
specifications (pure Rust, no system library).

The encoders are in `qdw-video-vaapi` (Intel and AMD GPUs) and `qdw-video-software` (VP9 on the
CPU). See the [repository's README](https://github.com/ameleo/qdw-video#readme) for what each codec does, and how it is tested.
