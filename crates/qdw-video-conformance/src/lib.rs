// SPDX-License-Identifier: MPL-2.0

//! What the conformance tests and `qdw-video-report` share: the frames, a reference decoder
//! (FFmpeg's), the comparison of what comes out of it with what went in, and the containers
//! FFmpeg reads each codec's stream from.

use std::io::Write;
use std::process::{Command, Stdio};

use qdw_video::Codec;

/// The frames of a test: coloured bars, saturated, over a gradient, moving to the right.
pub fn picture(width: u32, height: u32, index: u32) -> Vec<u8> {
    const BARS: [[u8; 3]; 8] = [
        [255, 255, 255],
        [255, 255, 0],
        [0, 255, 255],
        [0, 255, 0],
        [255, 0, 255],
        [255, 0, 0],
        [0, 0, 255],
        [0, 0, 0],
    ];
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let [r, g, b] = if y < height / 2 {
                BARS[(((x + index * 4) / 40) % 8) as usize]
            } else {
                let level = (x * 255 / width) as u8;
                [level, (y * 255 / height) as u8, 255 - level]
            };
            pixels.extend_from_slice(&[b, g, r, 0xff]);
        }
    }
    pixels
}

/// The planes of a picture in YUV, 8-bit values (a 10-bit decoder's are divided by 4).
pub struct Planes {
    pub width: usize,
    pub height: usize,
    pub chroma_width: usize,
    pub chroma_height: usize,
    pub y: Vec<f64>,
    pub u: Vec<f64>,
    pub v: Vec<f64>,
}

/// What the encoder should have made of a BGRX picture: BT.601 limited range (Rec. ITU-R
/// BT.601, as the GPU converts), the chroma of 2x2 samples averaged in 4:2:0, the last column
/// and row repeated past an odd size.
pub fn reference(bgrx: &[u8], width: u32, height: u32, full_chroma: bool) -> Planes {
    let (width, height) = (width as usize, height as usize);
    let rgb = |x: usize, y: usize| {
        let i = (y.min(height - 1) * width + x.min(width - 1)) * 4;
        (
            f64::from(bgrx[i + 2]),
            f64::from(bgrx[i + 1]),
            f64::from(bgrx[i]),
        )
    };
    let luma = |(r, g, b): (f64, f64, f64)| 16.0 + (65.481 * r + 128.553 * g + 24.966 * b) / 255.0;
    let cb = |(r, g, b): (f64, f64, f64)| 128.0 + (-37.797 * r - 74.203 * g + 112.0 * b) / 255.0;
    let cr = |(r, g, b): (f64, f64, f64)| 128.0 + (112.0 * r - 93.786 * g - 18.214 * b) / 255.0;
    let step = if full_chroma { 1 } else { 2 };
    let (chroma_width, chroma_height) = (width.div_ceil(step), height.div_ceil(step));
    let mut planes = Planes {
        width,
        height,
        chroma_width,
        chroma_height,
        y: Vec::with_capacity(width * height),
        u: Vec::with_capacity(chroma_width * chroma_height),
        v: Vec::with_capacity(chroma_width * chroma_height),
    };
    for y in 0..height {
        for x in 0..width {
            planes.y.push(luma(rgb(x, y)));
        }
    }
    for cy in 0..chroma_height {
        for cx in 0..chroma_width {
            let samples: Vec<_> = (0..step * step)
                .map(|i| rgb(cx * step + i % step, cy * step + i / step))
                .collect();
            let count = samples.len() as f64;
            planes
                .u
                .push(samples.iter().copied().map(cb).sum::<f64>() / count);
            planes
                .v
                .push(samples.iter().copied().map(cr).sum::<f64>() / count);
        }
    }
    planes
}

/// What [`decode`] gives.
pub enum Decoded {
    /// No FFmpeg on this machine: nothing decoded.
    NoFfmpeg,
    /// This FFmpeg was built without the decoder.
    NoDecoder,
    /// The pictures, in the stream's own chroma format and depth.
    Pictures(Vec<Planes>),
}

/// A program run on `input`: its exit status, standard output and standard error; `Ok(None)`
/// when the program is not installed. With `whole`, the program must read all of `input`:
/// otherwise (`ffprobe`, which stops once it knows) it may close it early.
fn run(
    program: &str,
    args: &[&str],
    input: &[u8],
    whole: bool,
) -> Result<Option<std::process::Output>, String> {
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{program}: {error}")),
    };
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let input = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child
        .wait_with_output()
        .map_err(|e| format!("{program}: {e}"))?;
    // A program that stops reading early closes the pipe: what it says tells why.
    let written = writer.join().expect("the writer does not panic");
    if whole && output.status.success() {
        written.map_err(|e| format!("feeding {program}: {e}"))?;
    }
    Ok(Some(output))
}

/// The stream decoded by FFmpeg's `decoder` from its `format` (an FFmpeg demuxer), as YUV
/// pictures of `width`x`height`. The stream must be in the chroma format and depth asked
/// for, as `ffprobe` reads them from its headers: FFmpeg would otherwise convert to them
/// silently. An error when it is not, or when the decoder complains or gives pictures of
/// another size. No conversion to RGB: FFmpeg's, for odd sizes, moves the chroma by a sample.
pub fn decode(
    stream: &[u8],
    format: &str,
    decoder: &str,
    (width, height): (u32, u32),
    full_chroma: bool,
    ten_bits: bool,
) -> Result<Decoded, String> {
    let pix_fmt = match (full_chroma, ten_bits) {
        (false, false) => "yuv420p",
        (false, true) => "yuv420p10le",
        (true, false) => "yuv444p",
        (true, true) => "yuv444p10le",
    };
    let probe = [
        "-v",
        "error",
        "-f",
        format,
        "-i",
        "pipe:0",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=pix_fmt",
        "-of",
        "default=nw=1:nk=1",
    ];
    let Some(probed) = run("ffprobe", &probe, stream, false)? else {
        return Ok(Decoded::NoFfmpeg);
    };
    let found = String::from_utf8_lossy(&probed.stdout).trim().to_owned();
    if !probed.status.success() || found != pix_fmt {
        return Err(format!(
            "the stream is {}, not {pix_fmt}{}",
            if found.is_empty() {
                "unreadable"
            } else {
                &found
            },
            String::from_utf8_lossy(&probed.stderr)
                .lines()
                .next()
                .map(|line| format!(" ({line})"))
                .unwrap_or_default()
        ));
    }
    let args = [
        "-v", "error", "-f", format, "-c:v", decoder, "-i", "-", "-f", "rawvideo", "-pix_fmt",
        pix_fmt, "-",
    ];
    let Some(output) = run("ffmpeg", &args, stream, true)? else {
        return Ok(Decoded::NoFfmpeg);
    };
    let errors = String::from_utf8_lossy(&output.stderr);
    if errors.contains(&format!("Unknown decoder '{decoder}'")) {
        return Ok(Decoded::NoDecoder);
    }
    if !output.status.success() || !errors.trim().is_empty() {
        return Err(format!("{decoder} complains: {}", errors.trim()));
    }
    let (width, height) = (width as usize, height as usize);
    let step = if full_chroma { 1 } else { 2 };
    let (chroma_width, chroma_height) = (width.div_ceil(step), height.div_ceil(step));
    let samples = width * height + 2 * chroma_width * chroma_height;
    let bytes = if ten_bits { 2 } else { 1 };
    let size = samples * bytes;
    if output.stdout.is_empty() || output.stdout.len() % size != 0 {
        return Err(format!(
            "{decoder}: the decoded pictures are not {width}x{height}"
        ));
    }
    let value = |data: &[u8], i: usize| {
        if ten_bits {
            f64::from(u16::from_le_bytes([data[2 * i], data[2 * i + 1]])) / 4.0
        } else {
            f64::from(data[i])
        }
    };
    Ok(Decoded::Pictures(
        output
            .stdout
            .chunks(size)
            .map(|data| {
                let plane = |start: usize, len: usize| {
                    (start..start + len).map(|i| value(data, i)).collect()
                };
                let luma = width * height;
                let chroma = chroma_width * chroma_height;
                Planes {
                    width,
                    height,
                    chroma_width,
                    chroma_height,
                    y: plane(0, luma),
                    u: plane(luma, chroma),
                    v: plane(luma + chroma, chroma),
                }
            })
            .collect(),
    ))
}

/// The peak signal-to-noise ratio of the region of `decoded` that `reference` covers, in dB:
/// the luma, and both chroma planes together.
pub fn psnr(reference: &Planes, decoded: &Planes) -> (f64, f64) {
    let mse = |planes: &[(&[f64], &[f64])], width: usize, height: usize, stride: usize| {
        let (mut error, mut count) = (0.0, 0.0);
        for (expected, got) in planes {
            for y in 0..height {
                for x in 0..width {
                    let difference = expected[y * width + x] - got[y * stride + x];
                    error += difference * difference;
                    count += 1.0;
                }
            }
        }
        error / count
    };
    let db = |mse: f64| 10.0 * (255.0 * 255.0 / mse.max(1e-9)).log10();
    let luma = mse(
        &[(&reference.y, &decoded.y)],
        reference.width,
        reference.height,
        decoded.width,
    );
    let chroma = mse(
        &[(&reference.u, &decoded.u), (&reference.v, &decoded.v)],
        reference.chroma_width,
        reference.chroma_height,
        decoded.chroma_width,
    );
    (db(luma), db(chroma))
}

/// The worst luma and chroma PSNR, in dB, of decoded pictures against their sources, each
/// in the top left corner of its picture; none unless there are as many pictures as sources,
/// and at least one.
pub fn worst_psnr(
    sources: &[Vec<u8>],
    pictures: &[Planes],
    (width, height): (u32, u32),
    full_chroma: bool,
) -> Option<(f64, f64)> {
    if sources.is_empty() || sources.len() != pictures.len() {
        return None;
    }
    Some(
        sources
            .iter()
            .zip(pictures)
            .map(|(source, picture)| psnr(&reference(source, width, height, full_chroma), picture))
            .fold((f64::MAX, f64::MAX), |(y, c), (luma, chroma)| {
                (y.min(luma), c.min(chroma))
            }),
    )
}

/// The frames in an IVF file, the container FFmpeg reads VP9 from: a 32-byte header, then
/// each frame behind its size and its timestamp.
pub fn ivf(frames: &[Vec<u8>], width: u32, height: u32) -> Vec<u8> {
    let mut file = Vec::new();
    file.extend_from_slice(b"DKIF");
    file.extend_from_slice(&0u16.to_le_bytes()); // version
    file.extend_from_slice(&32u16.to_le_bytes()); // header size
    file.extend_from_slice(b"VP90");
    file.extend_from_slice(&(width as u16).to_le_bytes());
    file.extend_from_slice(&(height as u16).to_le_bytes());
    file.extend_from_slice(&30u32.to_le_bytes()); // timebase denominator
    file.extend_from_slice(&1u32.to_le_bytes()); // numerator
    file.extend_from_slice(&(frames.len() as u32).to_le_bytes());
    file.extend_from_slice(&0u32.to_le_bytes());
    for (index, frame) in frames.iter().enumerate() {
        file.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        file.extend_from_slice(&(index as u64).to_le_bytes());
        file.extend_from_slice(frame);
    }
    file
}

/// The packets of a stream as FFmpeg reads them, with the demuxer to read them with: AV1's
/// temporal units and HEVC's access units one after the other, VP9's frames in IVF.
pub fn container(
    codec: Codec,
    packets: &[Vec<u8>],
    width: u32,
    height: u32,
) -> (Vec<u8>, &'static str) {
    match codec {
        Codec::Av1 => (packets.concat(), "obu"),
        Codec::Hevc => (packets.concat(), "hevc"),
        Codec::Vp9 => (ivf(packets, width, height), "ivf"),
    }
}

/// FFmpeg's decoders of a codec, the reference ones first.
pub fn decoders(codec: Codec) -> &'static [&'static str] {
    match codec {
        Codec::Av1 => &["libdav1d", "libaom-av1"],
        Codec::Hevc => &["hevc"],
        Codec::Vp9 => &["libvpx-vp9", "vp9"],
    }
}

/// The access units of an H.264 byte stream (7.4.1.2.3): each begins with the delimiter,
/// parameter sets, SEI or units of types 14 to 18 before its first slice, or else with that
/// slice, whose first_mb_in_slice is 0 (ue(v) 0 is the bit 1). For streams without arbitrary
/// slice order nor redundant pictures (every profile of Annex A but Baseline and Extended), nor
/// prefix NAL units (type 14) between the slices of a picture (SVC, MVC).
pub fn h264_access_units(stream: &[u8]) -> Vec<Vec<u8>> {
    let mut starts = Vec::new();
    // Within the units that come before a picture's slice.
    let mut prefix = false;
    let mut at = 0;
    while let Some(found) = stream[at..].windows(3).position(|w| w == [0, 0, 1]) {
        let start = at + found;
        let nal_type = stream.get(start + 3).map_or(0, |byte| byte & 0x1f);
        // A four-byte start code begins with the zero before it.
        let begin = if start > 0 && stream[start - 1] == 0 {
            start - 1
        } else {
            start
        };
        match nal_type {
            6..=9 | 14..=18 => {
                if !prefix {
                    starts.push(begin);
                }
                prefix = true;
            }
            1 | 5 => {
                let first_slice = stream.get(start + 4).is_some_and(|byte| byte & 0x80 != 0);
                if first_slice && !prefix {
                    starts.push(begin);
                }
                prefix = false;
            }
            _ => {}
        }
        at = start + 3;
    }
    starts.push(stream.len());
    starts
        .windows(2)
        .map(|w| stream[w[0]..w[1]].to_vec())
        .collect()
}

/// Whether an encoded frame is a keyframe, read from its bytes, as the encoders here write
/// their streams: for HEVC, an access unit of an IRAP picture (NAL unit types 16 to 23,
/// H.265 table 7-1); for AV1, a temporal unit whose frame header has `frame_type` KEY_FRAME
/// (5.9.2, without a reduced still picture header); for VP9, a frame whose uncompressed
/// header has `frame_type` KEY_FRAME (6.2, profiles 0 to 2). An error when the bytes are not
/// such a frame.
pub fn keyframe(codec: Codec, data: &[u8]) -> Result<bool, String> {
    match codec {
        Codec::Hevc => {
            let types: Vec<u8> = data
                .windows(4)
                .filter(|window| window[..3] == [0, 0, 1])
                .map(|window| (window[3] >> 1) & 0x3f)
                .filter(|&kind| kind < 32)
                .collect();
            if types.is_empty() {
                return Err("an HEVC access unit without a picture".into());
            }
            Ok(types.iter().all(|kind| (16..=23).contains(kind)))
        }
        Codec::Av1 => {
            let mut unit = data;
            while let Some(&header) = unit.first() {
                if header & 0x80 != 0 || header & 0x02 == 0 {
                    return Err("an AV1 OBU with its forbidden bit, or without its size".into());
                }
                let kind = (header >> 3) & 0x0f;
                let mut at = 1 + usize::from(header & 0x04 != 0);
                let (mut size, mut shift) = (0usize, 0);
                loop {
                    let byte = *unit.get(at).ok_or("an AV1 OBU cut short")?;
                    at += 1;
                    size |= usize::from(byte & 0x7f) << shift;
                    shift += 7;
                    if byte & 0x80 == 0 || shift >= 56 {
                        break;
                    }
                }
                let payload = unit.get(at..at + size).ok_or("an AV1 OBU cut short")?;
                // OBU_FRAME_HEADER or OBU_FRAME: show_existing_frame, then frame_type.
                if kind == 3 || kind == 6 {
                    let first = *payload.first().ok_or("an empty AV1 frame header")?;
                    return Ok(first & 0x80 == 0 && (first >> 5) & 0x03 == 0);
                }
                unit = &unit[at + size..];
            }
            Err("an AV1 temporal unit without a frame header".into())
        }
        Codec::Vp9 => {
            let first = *data.first().ok_or("an empty VP9 frame")?;
            if first >> 6 != 0b10 {
                return Err("a VP9 frame without its frame_marker".into());
            }
            // frame_marker, profile_low_bit, profile_high_bit, show_existing_frame, frame_type.
            Ok(first & 0b0000_1000 == 0 && first & 0b0000_0100 == 0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyframes_are_read_from_the_bytes() {
        // HEVC: an IDR_W_RADL slice (19) after the parameter sets, then a TRAIL_R (1).
        let idr = [0, 0, 1, 32 << 1, 1, 0, 0, 1, 19 << 1, 1];
        assert_eq!(keyframe(Codec::Hevc, &idr), Ok(true));
        assert_eq!(keyframe(Codec::Hevc, &[0, 0, 1, 1 << 1, 1]), Ok(false));
        assert!(keyframe(Codec::Hevc, &[0, 0, 1, 32 << 1, 1]).is_err());
        // AV1: a temporal delimiter, then a frame header of a key frame (frame_type 0), then
        // of an inter frame (1).
        let key = [0x12, 0x00, 0x1a, 0x01, 0b0001_0000];
        assert_eq!(keyframe(Codec::Av1, &key), Ok(true));
        let inter = [0x12, 0x00, 0x1a, 0x01, 0b0011_0000];
        assert_eq!(keyframe(Codec::Av1, &inter), Ok(false));
        assert!(keyframe(Codec::Av1, &[0x1a, 0x05, 0]).is_err());
        // VP9: frame_marker, profile 1, show_existing_frame 0, frame_type 0 then 1.
        assert_eq!(keyframe(Codec::Vp9, &[0b1010_0010]), Ok(true));
        assert_eq!(keyframe(Codec::Vp9, &[0b1010_0110]), Ok(false));
        assert!(keyframe(Codec::Vp9, &[0]).is_err());
    }

    #[test]
    fn h264_streams_are_cut_in_access_units() {
        let (sps, pps, sei) = ([0, 0, 0, 1, 0x67, 1], [0, 0, 1, 0x68, 2], [0, 0, 1, 6, 3]);
        // The first slice of a picture (first_mb_in_slice 0), then another of it.
        let (first, second) = ([0, 0, 1, 0x65, 0x88], [0, 0, 1, 0x65, 0x48]);
        let units = [
            [&sps[..], &pps, &first, &second].concat(),
            [&first[..], &second].concat(),
            [&sei[..], &first].concat(),
        ];
        assert_eq!(h264_access_units(&units.concat()), units);
        assert!(h264_access_units(&[]).is_empty());
    }

    #[test]
    fn no_psnr_without_pictures() {
        assert!(worst_psnr(&[], &[], (16, 16), false).is_none());
    }
}
