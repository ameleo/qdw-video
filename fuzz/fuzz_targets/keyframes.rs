// SPDX-License-Identifier: MPL-2.0

//! The keyframe parser of the conformance checks (`qdw-video-report` reads every packet with
//! it): whatever the bytes, it must not panic.
//!
//! ```
//! cargo +nightly fuzz run keyframes
//! ```

#![no_main]

use libfuzzer_sys::fuzz_target;
use qdw_video::Codec;
use qdw_video_conformance::keyframe;

fuzz_target!(|data: &[u8]| {
    let Some((&codec, data)) = data.split_first() else {
        return;
    };
    let codec = match codec % 3 {
        0 => Codec::Av1,
        1 => Codec::Hevc,
        _ => Codec::Vp9,
    };
    let _ = keyframe(codec, data);
});
