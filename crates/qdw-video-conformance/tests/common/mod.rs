// SPDX-License-Identifier: MPL-2.0

//! What the tests on a real GPU share, over the crate's own helpers: an encoder or a skip, a
//! decoder that fails the test when it complains, and the check of the pictures' quality.

#![allow(dead_code)]

use qdw_video::{Error, Settings};
use qdw_video_conformance::Decoded;
pub use qdw_video_conformance::{Planes, picture, psnr, reference};
use qdw_video_vaapi::Encoder;

/// An encoder for `settings`, or `None` when no GPU encodes them: the test is then skipped.
pub fn encoder(settings: Settings) -> Option<Encoder> {
    match Encoder::open(None, settings) {
        Ok(encoder) => Some(encoder),
        Err(Error::Unsupported(what)) => {
            eprintln!("skipped: {what}");
            None
        }
        Err(error) => panic!("{error}"),
    }
}

/// The stream decoded by FFmpeg's `decoder` (see [`qdw_video_conformance::decode`]), or `None`
/// without FFmpeg; the test fails when the stream is not in the chroma and depth asked for,
/// when the decoder complains, or when this FFmpeg lacks it.
pub fn decoded(
    stream: &[u8],
    format: &str,
    decoder: &str,
    size: (u32, u32),
    full_chroma: bool,
    ten_bits: bool,
) -> Option<Vec<Planes>> {
    match qdw_video_conformance::decode(stream, format, decoder, size, full_chroma, ten_bits) {
        Ok(Decoded::NoFfmpeg) => None,
        Ok(Decoded::NoDecoder) => panic!("this FFmpeg has no {decoder}"),
        Ok(Decoded::Pictures(pictures)) => Some(pictures),
        Err(error) => panic!("{error}"),
    }
}

/// Every decoded picture holds its source in its top left corner, to at least `lowest` dB
/// in luma and in chroma.
pub fn check_quality(
    sources: &[Vec<u8>],
    pictures: &[Planes],
    (width, height): (u32, u32),
    full_chroma: bool,
    lowest: f64,
) {
    assert_eq!(pictures.len(), sources.len());
    let (mut worst_luma, mut worst_chroma) = (f64::MAX, f64::MAX);
    for (index, (source, picture)) in sources.iter().zip(pictures).enumerate() {
        let (luma, chroma) = psnr(&reference(source, width, height, full_chroma), picture);
        assert!(
            luma >= lowest && chroma >= lowest,
            "frame {index}: luma {luma:.1} dB, chroma {chroma:.1} dB, {lowest} expected"
        );
        worst_luma = worst_luma.min(luma);
        worst_chroma = worst_chroma.min(chroma);
    }
    // Seen with --nocapture.
    eprintln!("{width}x{height}: at worst luma {worst_luma:.1} dB, chroma {worst_chroma:.1} dB");
}
