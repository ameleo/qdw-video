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

/// The stream decoded by FFmpeg's `decoder` from its `format` (an FFmpeg demuxer), as YUV
/// pictures of `width`x`height` in their own chroma format and depth; `Ok(None)` without
/// FFmpeg, an error when the decoder complains or gives pictures of another size. No
/// conversion to RGB: FFmpeg's, for odd sizes, moves the chroma by a sample.
pub fn decode(
    stream: &[u8],
    format: &str,
    decoder: &str,
    (width, height): (u32, u32),
    full_chroma: bool,
    ten_bits: bool,
) -> Result<Option<Vec<Planes>>, String> {
    let pix_fmt = match (full_chroma, ten_bits) {
        (false, false) => "yuv420p",
        (false, true) => "yuv420p10le",
        (true, false) => "yuv444p",
        (true, true) => "yuv444p10le",
    };
    let Ok(mut ffmpeg) = Command::new("ffmpeg")
        .args(["-v", "error", "-f", format, "-c:v", decoder, "-i", "-"])
        .args(["-f", "rawvideo", "-pix_fmt", pix_fmt, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return Ok(None);
    };
    let mut stdin = ffmpeg.stdin.take().unwrap();
    let stream = stream.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&stream));
    let output = ffmpeg
        .wait_with_output()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    // A decoder that stops reading early closes the pipe: what it says tells why.
    let written = writer.join().expect("the writer does not panic");
    let errors = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() || !errors.trim().is_empty() {
        return Err(format!("{decoder} complains: {}", errors.trim()));
    }
    written.map_err(|e| format!("feeding {decoder}: {e}"))?;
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
    Ok(Some(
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
/// in the top left corner of its picture.
pub fn worst_psnr(
    sources: &[Vec<u8>],
    pictures: &[Planes],
    (width, height): (u32, u32),
    full_chroma: bool,
) -> (f64, f64) {
    sources
        .iter()
        .zip(pictures)
        .map(|(source, picture)| psnr(&reference(source, width, height, full_chroma), picture))
        .fold((f64::MAX, f64::MAX), |(y, c), (luma, chroma)| {
            (y.min(luma), c.min(chroma))
        })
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
