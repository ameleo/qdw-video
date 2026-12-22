// SPDX-License-Identifier: MPL-2.0

//! Encodes a sequence of BGRX frames at a constant bitrate, in real time, and writes the stream
//! for FFmpeg to decode and compare with the frames that went in.
//!
//! ```text
//! measure <frames.bgrx|scroll> width height fps kbit/s 420|444 output [count]
//! ```
//!
//! The codec is `MEASURE_CODEC`: `av1`, `hevc`, `vp9`, or `vp9-cpu` for libvpx. `scroll` makes
//! `count` frames of a page of text-like marks scrolling by 6 rows a frame, and writes them to
//! `output.bgrx` as the reference.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use qdw_video::{Codec, Frame, PixelFormat, Settings, VideoEncoder};
use qdw_video_software::CpuEncoder;
use qdw_video_vaapi::Encoder;

/// A page taller than the screen: rows of small coloured marks on white, like text.
fn page(width: u32, height: u32) -> Vec<u8> {
    let mut pixels = vec![0xff; (width * height * 4) as usize];
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut random = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for line in 0..height / 20 {
        let colour = [
            [0x20, 0x20, 0x20],
            [0xc0, 0x20, 0x20],
            [0x20, 0x80, 0x20],
            [0x20, 0x40, 0xc0],
        ][(line % 4) as usize];
        let mut x = 16;
        while x + 12 < width.saturating_sub(16) {
            let glyph = random();
            if glyph % 7 != 0 {
                for (dy, dx) in (0..12).flat_map(|dy| (0..8).map(move |dx| (dy, dx))) {
                    if (glyph >> ((dy * 5 + dx) % 64)) & 1 == 1 {
                        let at = (((line * 20 + 4 + dy) * width + x + dx) * 4) as usize;
                        pixels[at..at + 3].copy_from_slice(&colour);
                    }
                }
            }
            x += 10;
        }
    }
    pixels
}

fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let (codec, cpu) = match std::env::var("MEASURE_CODEC").as_deref() {
        Ok("av1") => (Codec::Av1, false),
        Ok("vp9") => (Codec::Vp9, false),
        Ok("vp9-cpu") => (Codec::Vp9, true),
        _ => (Codec::Hevc, false),
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let input = &args[0];
    let (width, height): (u32, u32) = (args[1].parse()?, args[2].parse()?);
    let fps: u32 = args[3].parse()?;
    let bitrate: u32 = args[4].parse::<u32>()? * 1000;
    let full_chroma = args[5] == "444";
    let output = &args[6];
    let count: u32 = args.get(7).map_or(Ok(300), |c| c.parse())?;
    let settings = Settings {
        full_chroma,
        ..Settings::new(codec, bitrate)
    };
    let mut encoder: Box<dyn VideoEncoder> = if cpu {
        Box::new(CpuEncoder::new(settings)?)
    } else {
        Box::new(Encoder::open(None, settings)?)
    };
    let stride = width as usize * 4;
    let size = stride * height as usize;
    let rows = height * 3;
    let scroll = (input == "scroll").then(|| page(width, rows));
    let mut file = match &scroll {
        Some(_) => None,
        None => Some(std::fs::File::open(input)?),
    };
    let mut reference = match &scroll {
        Some(_) => Some(std::io::BufWriter::new(std::fs::File::create(format!(
            "{output}.bgrx"
        ))?)),
        None => None,
    };
    let mut buffer = vec![0u8; size];
    let mut packets = Vec::new();
    let mut busy = Duration::ZERO;
    let begin = Instant::now();
    let mut index = 0u32;
    loop {
        let pixels: &[u8] = match (&scroll, &mut file) {
            (Some(page), _) => {
                if index == count {
                    break;
                }
                let top = (index * 6) % (rows - height);
                &page[top as usize * stride..][..size]
            }
            (None, Some(file)) => {
                if file.read_exact(&mut buffer).is_err() {
                    break;
                }
                &buffer
            }
            _ => unreachable!(),
        };
        if let Some(reference) = &mut reference {
            reference.write_all(pixels)?;
        }
        let frame = Frame {
            pixels,
            format: PixelFormat::Bgrx,
            width,
            height,
            stride,
            bottom_up: false,
        };
        let due = begin + Duration::from_secs_f64(f64::from(index) / f64::from(fps));
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        let start = Instant::now();
        let packet = encoder.encode(&frame, false)?;
        busy += start.elapsed();
        packets.push(packet.data.to_vec());
        index += 1;
    }
    let bytes: usize = packets.iter().map(Vec::len).sum();
    let (file, format) = qdw_video_conformance::container(codec, &packets, width, height);
    std::fs::write(output, file)?;
    println!(
        "frames={index} kbit_per_second={:.0} encode_ms={:.2} format={format}",
        bytes as f64 * 8.0 * f64::from(fps) / f64::from(index.max(1)) / 1000.0,
        busy.as_secs_f64() * 1000.0 / f64::from(index.max(1)),
    );
    Ok(())
}
