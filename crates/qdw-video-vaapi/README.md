# qdw-video-vaapi

Low-latency video encoding of a desktop on Intel and AMD GPUs, straight on VA-API: AV1, HEVC and
VP9. A frame in a DMA-BUF is read by the GPU where it is. H.264 decoding, to NV12 in memory.

See [`qdw-video`](https://github.com/ameleo/qdw-video#readme) for the API, what each codec does, and how it is tested.

Building needs libva's development files (`libva-devel`, `libva-dev`) and libclang.
