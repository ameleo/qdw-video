// SPDX-License-Identifier: MPL-2.0

//! Low-latency video encoding of a desktop: what every backend shares.
//!
//! A desktop's frames go in as they are in memory (RGB), one call each, and each comes back
//! encoded before the call returns: no frame is held back, none refers to a later one. A
//! keyframe is made when asked, and only then; the bitrate changes with the next frame,
//! without a keyframe.
//!
//! This crate holds what the backends have in common: the frames, the settings, the packets,
//! the errors, the [`VideoEncoder`] trait, and the headers of the streams for the backends
//! that write them ([`av1`], [`h265`]). The encoders are in the backends' crates:
//! `qdw-video-vaapi` (Intel and AMD GPUs) and `qdw-video-software` (libvpx, on the CPU).
//!
//! It also reads H.264 ([`h264`]) for the decoder of `qdw-video-vaapi`: what a camera sends.

pub mod av1;
pub mod bits;
mod error;
pub mod h264;
pub mod h265;

pub use error::{Error, Result};

/// A video codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// AV1, profile 0 (4:2:0). Royalty free.
    Av1,
    /// H.265. Subject to patent royalties.
    Hevc,
    /// VP9, profile 0 (4:2:0) or 1 (4:4:4). Royalty free.
    Vp9,
}

/// How the pixels of a frame are laid out in memory: four bytes each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Blue, green, red, then a byte that is not looked at (alpha or padding): DRM's
    /// `XRGB8888` and `ARGB8888`.
    Bgrx,
    /// Red, green, blue, then a byte that is not looked at: DRM's `XBGR8888` and `ABGR8888`.
    Rgbx,
}

/// A frame to encode: the desktop as it is now.
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    /// The rows, from the top: `stride` bytes each, of which the first `4 * width` are
    /// pixels (the last row may stop after its pixels).
    pub pixels: &'a [u8],
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    /// The rows go from the bottom of the picture, as OpenGL keeps them: the first row of
    /// `pixels` is its last. The picture is encoded the right way up.
    pub bottom_up: bool,
}

/// The longest side of a frame, in pixels: past every codec's levels, and small enough that
/// no size computed from it overflows.
pub const MAX_SIDE: u32 = 16384;

/// The highest bitrate of VP9's highest level, 6.2, in bit/s: 480 Mbit/s (the WebM project's
/// VP9 levels, defined for profiles 0 and 2, taken for profile 1 as well). A VP9 stream says
/// no level, so this is a convention, keeping VP9 within the same kind of bound as the others.
pub const VP9_MAX_BITRATE: u64 = 480_000_000;

/// The most frames encoded in a second that [`Settings::framerate`] may say.
pub const MAX_FRAMERATE: u32 = 240;

/// Whether pictures of this size can be encoded: each side from 1 to [`MAX_SIDE`].
pub fn validate_size(width: u32, height: u32) -> Result<()> {
    if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
        return Err(Error::Frame(format!(
            "{width}x{height} pixels: each side from 1 to {MAX_SIDE}"
        )));
    }
    Ok(())
}

impl Frame<'_> {
    /// Whether the frame can be encoded: a size from 1 to [`MAX_SIDE`], rows at least as long
    /// as their pixels, and `pixels` long enough for every row. Every encoder checks it before
    /// it looks at the frame.
    pub fn validate(&self) -> Result<()> {
        validate_size(self.width, self.height)?;
        // No overflow: at most MAX_SIDE * 4 bytes a row.
        let row = self.width as usize * 4;
        if self.stride < row {
            return Err(Error::Frame(format!(
                "rows of {} bytes for {} pixels",
                self.stride, self.width
            )));
        }
        let needed = self
            .stride
            .checked_mul(self.height as usize - 1)
            .and_then(|rows| rows.checked_add(row));
        match needed {
            Some(needed) if self.pixels.len() >= needed => Ok(()),
            _ => Err(Error::Frame(format!(
                "{} bytes of pixels for {}x{} in rows of {} bytes",
                self.pixels.len(),
                self.width,
                self.height,
                self.stride
            ))),
        }
    }
}

/// What to encode to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub codec: Codec,
    /// 4:4:4 instead of 4:2:0: the colours at full resolution, for sharp coloured text.
    pub full_chroma: bool,
    /// 10 bits per component instead of 8.
    pub ten_bits: bool,
    /// The bitrate to start at, in bit/s: see [`VideoEncoder::set_bitrate`].
    pub bitrate: u32,
    /// The highest bitrate the stream will be set to, in bit/s, when higher than `bitrate`:
    /// the stream says, from its start, what a decoder must be able to take (see
    /// [`Settings::ceiling`]).
    pub max_bitrate: u32,
    /// The most frames encoded in a second, up to [`MAX_FRAMERATE`]: what the stream says a
    /// decoder must be able to take, and what the rate control spreads the bitrate over.
    pub framerate: u32,
    /// Variable bitrate (VBR) instead of constant (CBR): the bitrate is the maximum, and the
    /// driver adds no filler data. Intel's CBR pads every frame up to bitrate / frame rate,
    /// even a frame of an unchanged screen.
    pub variable_bitrate: bool,
}

impl Settings {
    /// Whether an encoder can be opened with these settings: a bitrate, and a frame rate from
    /// 1 to [`MAX_FRAMERATE`]. Every encoder checks it when it opens.
    pub fn validate(&self) -> Result<()> {
        if self.bitrate == 0 {
            return Err(Error::Unsupported("no bitrate".into()));
        }
        if !(1..=MAX_FRAMERATE).contains(&self.framerate) {
            return Err(Error::Unsupported(format!(
                "{} frames a second: from 1 to {MAX_FRAMERATE}",
                self.framerate
            )));
        }
        Ok(())
    }

    /// The highest bitrate the stream may be set to: `max_bitrate`, or `bitrate` when higher,
    /// within the codec's highest level ([`Settings::codec_ceiling`]). What the stream says a
    /// decoder must take, so [`VideoEncoder::set_bitrate`] stays within it.
    pub fn ceiling(&self) -> u32 {
        self.max_bitrate.max(self.bitrate).min(self.codec_ceiling())
    }

    /// The highest bitrate a stream of this codec, chroma and depth may take, in bit/s: that of
    /// the highest level the encoders write, in the Main tier (AV1 6.3: 160 Mbit/s; HEVC 6.2:
    /// 240 Mbit/s in 4:2:0, twice in 4:4:4, 2.5 times in 4:4:4 10 bits), and for VP9 that of
    /// the WebM project's highest level ([`VP9_MAX_BITRATE`]). Settings beyond it are brought
    /// down to it rather than refused, so that a generous maximum does not leave the encoder
    /// unable to open.
    pub fn codec_ceiling(&self) -> u32 {
        let cap = match self.codec {
            Codec::Av1 => av1::max_bitrate(),
            Codec::Hevc => h265::max_bitrate(h265::Profile::new(self.full_chroma, self.ten_bits)),
            Codec::Vp9 => VP9_MAX_BITRATE,
        };
        u32::try_from(cap).unwrap_or(u32::MAX)
    }

    /// These settings with `max_bitrate` at [`Settings::ceiling`] and `bitrate` within it: what
    /// every encoder opens with. The ceiling then no longer depends on `bitrate`, which
    /// [`VideoEncoder::set_bitrate`] changes: a session rebuilt later (another frame size)
    /// says the same level, which covers every bitrate the encoder still accepts.
    pub fn capped(mut self) -> Self {
        let ceiling = self.ceiling();
        self.bitrate = self.bitrate.min(ceiling);
        self.max_bitrate = ceiling;
        self
    }

    /// 4:2:0, 8 bits, up to 60 frames a second.
    pub fn new(codec: Codec, bitrate: u32) -> Self {
        Self {
            codec,
            full_chroma: false,
            ten_bits: false,
            bitrate,
            max_bitrate: bitrate,
            framerate: 60,
            variable_bitrate: false,
        }
    }
}

/// An encoded frame.
#[derive(Debug, Clone)]
pub struct Packet {
    /// The frame in the codec's stream format: for AV1, a temporal unit of OBUs with their
    /// sizes (the low overhead format of the AV1 specification, 5.2), with the sequence
    /// header before a key frame; for HEVC, an access unit as a byte stream (H.265 annex B),
    /// with the parameter sets before a keyframe; for VP9, a frame.
    pub data: Vec<u8>,
    /// A frame that needs no other to be decoded.
    pub keyframe: bool,
}

/// An encoder of one video stream, whatever does the work.
pub trait VideoEncoder {
    /// Encode a frame. It is a keyframe when `keyframe` asks for one, and when it has to be:
    /// the first frame, the first of another size or format, the one after a failure.
    fn encode(&mut self, frame: &Frame<'_>, keyframe: bool) -> Result<Packet>;

    /// Change the bitrate, in bit/s, from the next frame on, without a keyframe. It is kept
    /// within [`Settings::ceiling`], what the stream says a decoder must take.
    fn set_bitrate(&mut self, bitrate: u32) -> Result<()>;

    /// The caller dropped a frame instead of encoding it: for the encoders whose rate control
    /// spreads the bitrate over a count of frames, it still counts. Nothing for those that
    /// follow the frames' times.
    fn skip_frame(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(pixels: &[u8], width: u32, height: u32, stride: usize) -> Frame<'_> {
        Frame {
            pixels,
            format: PixelFormat::Bgrx,
            width,
            height,
            stride,
            bottom_up: false,
        }
    }

    /// A maximum beyond the codec's highest level is brought down to it, not refused: the
    /// level found at the ceiling (AV1 A.3, H.265 table A.9 and A.10).
    #[test]
    fn the_ceiling_stays_within_the_codec_levels() {
        let settings = |codec, full_chroma, max_bitrate| Settings {
            full_chroma,
            max_bitrate,
            ..Settings::new(codec, 10_000_000)
        };
        let av1 = settings(Codec::Av1, false, 200_000_000);
        assert_eq!(av1.ceiling(), 160_000_000);
        let hevc = settings(Codec::Hevc, false, 500_000_000);
        assert_eq!(hevc.ceiling(), 240_000_000);
        let hevc444 = settings(Codec::Hevc, true, 500_000_000);
        assert_eq!(hevc444.ceiling(), 480_000_000);
        let hevc444ten = Settings {
            ten_bits: true,
            ..settings(Codec::Hevc, true, 700_000_000)
        };
        assert_eq!(hevc444ten.ceiling(), 600_000_000);
        // VP9: the WebM project's level 6.2, whatever the chroma.
        assert_eq!(
            settings(Codec::Vp9, false, 500_000_000).ceiling(),
            480_000_000
        );
        assert_eq!(
            settings(Codec::Vp9, true, 400_000_000).ceiling(),
            400_000_000
        );
        // Within the levels: as asked, `bitrate` when higher.
        assert_eq!(
            settings(Codec::Hevc, false, 200_000_000).ceiling(),
            200_000_000
        );
        let start_high = Settings {
            bitrate: 50_000_000,
            ..settings(Codec::Av1, false, 1_000_000)
        };
        assert_eq!(start_high.ceiling(), 50_000_000);
        // A start beyond the levels comes down too.
        let capped = Settings {
            bitrate: 300_000_000,
            ..av1
        }
        .capped();
        assert_eq!(
            (capped.bitrate, capped.max_bitrate),
            (160_000_000, 160_000_000)
        );
        // A start above the maximum: the ceiling stays when the bitrate comes down, as a
        // session rebuilt with these settings would compute it.
        let mut opened = Settings {
            bitrate: 50_000_000,
            ..settings(Codec::Hevc, false, 1_000_000)
        }
        .capped();
        assert_eq!(opened.ceiling(), 50_000_000);
        opened.bitrate = 10_000_000;
        assert_eq!(opened.ceiling(), 50_000_000);
        // A level exists at the ceiling, for the largest screens the levels take.
        let profile = h265::Profile::new(true, false);
        assert!(h265::level(profile, 3440, 1440, 120, u64::from(hevc444.ceiling())).is_some());
        assert!(h265::level(profile, 3440, 1440, 120, u64::from(hevc444.ceiling()) + 1).is_none());
    }

    #[test]
    fn frames_are_validated() {
        let pixels = vec![0; 16 * 4 * 8];
        assert!(frame(&pixels, 16, 8, 64).validate().is_ok());
        // The last row may stop after its pixels.
        assert!(frame(&pixels[..64 * 7 + 4], 1, 8, 64).validate().is_ok());
        assert!(frame(&pixels, 0, 8, 64).validate().is_err());
        assert!(frame(&pixels, 16, 0, 64).validate().is_err());
        assert!(frame(&pixels, MAX_SIDE + 1, 1, 64).validate().is_err());
        assert!(frame(&pixels, 16, 8, 60).validate().is_err());
        assert!(frame(&pixels, 16, 9, 64).validate().is_err());
        // A stride that would overflow the size is refused, not wrapped.
        assert!(
            frame(&pixels, 16, 3, usize::MAX / 2 + 1)
                .validate()
                .is_err()
        );
    }

    #[test]
    fn settings_are_validated() {
        assert!(Settings::new(Codec::Av1, 1).validate().is_ok());
        assert!(Settings::new(Codec::Av1, 0).validate().is_err());
        let rate = |framerate| Settings {
            framerate,
            ..Settings::new(Codec::Hevc, 1_000_000)
        };
        assert!(rate(0).validate().is_err());
        assert!(rate(MAX_FRAMERATE).validate().is_ok());
        assert!(rate(MAX_FRAMERATE + 1).validate().is_err());
        let ceiling = Settings {
            max_bitrate: 500,
            ..Settings::new(Codec::Vp9, 1000)
        };
        assert_eq!(ceiling.ceiling(), 1000);
    }
}
