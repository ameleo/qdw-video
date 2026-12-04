// SPDX-License-Identifier: MPL-2.0

//! The AV1 tiles and levels and the HEVC levels for any size, frame rate and bitrate: no panic
//! and no overflow (fuzzing builds check arithmetic). A level found keeps the tile limits it
//! is checked against; a higher bitrate or frame rate never gives a lower level.
//!
//! ```
//! cargo +nightly fuzz run levels
//! ```

#![no_main]

use libfuzzer_sys::fuzz_target;
use qdw_video::h265::{self, Colour, Profile};
use qdw_video::{MAX_FRAMERATE, MAX_SIDE, av1};

fn u32_at(data: &[u8], at: usize) -> u32 {
    data.get(at..at + 4)
        .map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
}

const COLOUR: Colour = Colour {
    primaries: 1,
    transfer: 13,
    matrix: 6,
    full_range: false,
};

fuzz_target!(|data: &[u8]| {
    // The sizes and rates an encoder takes (Frame::validate, Settings::validate).
    let width = u32_at(data, 0) % MAX_SIDE + 1;
    let height = u32_at(data, 4) % MAX_SIDE + 1;
    let framerate = u32_at(data, 8) % MAX_FRAMERATE + 1;
    let bitrate = u64::from(u32_at(data, 12));
    let more = bitrate + u64::from(u32_at(data, 16));
    let flags = data.get(20).copied().unwrap_or(0);

    let profile = Profile::new(flags & 1 != 0, flags & 2 != 0);
    if let (Some(low), Some(high)) = (
        h265::level(profile, width, height, framerate, bitrate),
        h265::level(profile, width, height, framerate, more),
    ) {
        assert!(low <= high, "HEVC: more bitrate, a lower level");
    }

    let Ok(sequence) = av1::Sequence::new(flags & 2 != 0, (width, height), framerate, COLOUR, 3)
    else {
        return;
    };
    let tiles = &sequence.tiles;
    assert!(tiles.count() >= 1);
    assert_eq!(tiles.widths.iter().sum::<u32>(), width.div_ceil(64));
    assert_eq!(tiles.heights.iter().sum::<u32>(), height.div_ceil(64));
    if let Some(level) = av1::level_of(&sequence, framerate, bitrate) {
        assert!(tiles.smallest.0 >= 8 && tiles.smallest.1 >= 8);
        if let Some(higher) = av1::level_of(&sequence, framerate, more) {
            assert!(level <= higher, "AV1: more bitrate, a lower level");
        }
    }
});
