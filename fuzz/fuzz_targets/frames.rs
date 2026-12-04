// SPDX-License-Identifier: MPL-2.0

//! A frame as a caller may give it: any size, stride and length. `Frame::validate` must never
//! panic, and a frame it accepts must encode on the CPU (libvpx) without a panic, whatever
//! its pixels.
//!
//! ```
//! cargo +nightly fuzz run frames
//! ```

#![no_main]

use libfuzzer_sys::fuzz_target;
use qdw_video::{Codec, Frame, PixelFormat, Settings, VideoEncoder};
use qdw_video_software::CpuEncoder;

fuzz_target!(|data: &[u8]| {
    let [width, height, stride_low, stride_high, flags, pixels @ ..] = data else {
        return;
    };
    // Small frames, so that each run encodes quickly; sizes past MAX_SIDE and strides that
    // overflow come from the high bits.
    let wide = |b: u8| {
        if b & 0x80 != 0 {
            u32::from(b) << 24
        } else {
            u32::from(b & 0x3f)
        }
    };
    let stride = usize::from(u16::from_le_bytes([*stride_low, *stride_high]));
    let stride = if flags & 0x10 != 0 {
        stride << 48
    } else {
        stride
    };
    let frame = Frame {
        pixels,
        format: if flags & 1 != 0 {
            PixelFormat::Rgbx
        } else {
            PixelFormat::Bgrx
        },
        width: wide(*width),
        height: wide(*height),
        stride,
        bottom_up: flags & 2 != 0,
    };
    if frame.validate().is_err() {
        return;
    }
    let settings = Settings {
        full_chroma: flags & 4 != 0,
        ..Settings::new(Codec::Vp9, 1_000_000)
    };
    let mut encoder = CpuEncoder::new(settings).expect("VP9 on the CPU opens");
    let _ = encoder.encode(&frame, flags & 8 != 0);
});
