// SPDX-License-Identifier: MPL-2.0

//! H.264 decoding on a real GPU: streams made by FFmpeg's encoders (OpenH264, as WebRTC
//! clients send, and x264 with every tool a camera may use), fed one access unit at a time as
//! they come from the network, and compared with what FFmpeg's decoder makes of them, sample
//! for sample. Skipped where no GPU decodes H.264, or without `ffmpeg` and the encoder.

use std::io::Write;
use std::process::{Command, Stdio};

use qdw_video::Error;
use qdw_video_vaapi::{DecodedFrame, H264Decoder};

/// A decoder, or `None` when no GPU decodes H.264: the test is then skipped.
fn decoder() -> Option<H264Decoder> {
    match H264Decoder::open(None) {
        Ok(decoder) => Some(decoder),
        Err(Error::Unsupported(what)) => {
            eprintln!("skipped: {what}");
            None
        }
        Err(error) => panic!("{error}"),
    }
}

/// FFmpeg with `args`, fed `input`: its standard output, or `None` when FFmpeg or what the
/// arguments ask of it is missing.
fn ffmpeg(args: &[&str], input: &[u8]) -> Option<Vec<u8>> {
    let mut child = match Command::new("ffmpeg")
        .args(["-hide_banner", "-v", "error"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => panic!("ffmpeg: {error}"),
    };
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child.wait_with_output().unwrap();
    let _ = writer.join();
    let errors = String::from_utf8_lossy(&output.stderr);
    // An encoder this FFmpeg lacks, or one whose library is a stub (Fedora's noopenh264).
    if errors.contains("Unknown encoder") || errors.contains("Unable to create encoder") {
        eprintln!("skipped: {}", errors.trim());
        return None;
    }
    assert!(output.status.success(), "ffmpeg {args:?}: {errors}");
    Some(output.stdout)
}

/// `frames` of FFmpeg's moving test pattern of `size`, encoded by `encoder` with `options`,
/// as a byte stream.
fn encode(size: &str, frames: u32, encoder: &[&str]) -> Option<Vec<u8>> {
    let source = format!("testsrc2=size={size}:rate=30");
    let frames = frames.to_string();
    let mut args = vec!["-f", "lavfi", "-i", &source, "-frames:v", &frames];
    args.extend_from_slice(encoder);
    args.extend_from_slice(&["-f", "h264", "-"]);
    ffmpeg(&args, &[])
}

/// The access units of a byte stream with one slice a picture (7.4.1.2.3): each begins with
/// the SEI, parameter sets or delimiter before its slice, or else with the slice, whose
/// first_mb_in_slice is 0 (ue(v) 0 is the bit 1).
fn access_units(stream: &[u8]) -> Vec<Vec<u8>> {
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
            6..=9 => {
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

/// Decode `stream` one access unit at a time.
fn decode(decoder: &mut H264Decoder, units: &[Vec<u8>]) -> Vec<DecodedFrame> {
    let mut frames = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        frames.extend(
            decoder
                .decode(unit)
                .unwrap_or_else(|error| panic!("access unit {index}: {error}")),
        );
    }
    frames.extend(decoder.flush().unwrap());
    frames
}

/// The stream decodes as FFmpeg decodes it, sample for sample, each picture out as soon as
/// the stream allows: at once when nothing is reordered.
fn matches_ffmpeg(stream: &[u8], (width, height): (u32, u32), frames: usize, delay: usize) {
    let Some(mut decoder) = decoder() else {
        return;
    };
    let Some(reference) = ffmpeg(
        &[
            "-f", "h264", "-i", "-", "-f", "rawvideo", "-pix_fmt", "nv12", "-",
        ],
        stream,
    ) else {
        return;
    };
    let units = access_units(stream);
    assert_eq!(units.len(), frames, "access units");
    let mut decoded = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        decoded.extend(decoder.decode(unit).unwrap());
        // The pictures come out no later than the reordering the stream says.
        assert!(
            decoded.len() + delay > index,
            "{} pictures out after {} access units",
            decoded.len(),
            index + 1
        );
    }
    decoded.extend(decoder.flush().unwrap());
    assert_eq!(decoded.len(), frames);
    let size = (width * height * 3 / 2) as usize;
    assert_eq!(reference.len(), size * frames);
    for (index, (frame, expected)) in decoded.iter().zip(reference.chunks(size)).enumerate() {
        assert_eq!((frame.width, frame.height), (width, height));
        assert!(
            frame.data == expected,
            "picture {index} differs from FFmpeg's"
        );
    }
}

/// What a WebRTC client sends: OpenH264's Constrained Baseline, cropped from 368 rows.
#[test]
fn openh264_constrained_baseline() {
    let Some(stream) = encode(
        "640x360",
        40,
        &[
            "-c:v",
            "libopenh264",
            "-profile:v",
            "constrained_baseline",
            "-g",
            "15",
            "-b:v",
            "1M",
        ],
    ) else {
        return;
    };
    matches_ffmpeg(&stream, (640, 360), 40, 0);
}

/// The same with x264, where OpenH264 is not installed: Constrained Baseline, without
/// lookahead, as for real time.
#[test]
fn x264_constrained_baseline() {
    let Some(stream) = encode(
        "640x360",
        40,
        &[
            "-c:v",
            "libx264",
            "-profile:v",
            "baseline",
            "-tune",
            "zerolatency",
            "-g",
            "15",
            "-b:v",
            "1M",
        ],
    ) else {
        return;
    };
    matches_ffmpeg(&stream, (640, 360), 40, 0);
}

/// High profile with all a hardware camera may use: B pictures as references, weighted
/// prediction, the 8x8 transform with scaling lists, CABAC, several reference frames.
#[test]
fn x264_high_with_b_pictures() {
    let Some(stream) = encode(
        "352x288",
        30,
        &[
            "-c:v",
            "libx264",
            "-profile:v",
            "high",
            "-bf",
            "3",
            "-x264-params",
            "b-pyramid=normal:weightp=2:weightb=1:ref=4:8x8dct=1:cqm=jvt:keyint=12",
        ],
    ) else {
        return;
    };
    // x264 says how many pictures it reorders in the VUI.
    matches_ffmpeg(&stream, (352, 288), 30, 3);
}

/// A lost picture is an error, as is every picture after it, until a keyframe; the decoder
/// then goes on.
#[test]
fn a_lost_picture_waits_for_a_keyframe() {
    let Some(mut decoder) = decoder() else {
        return;
    };
    let Some(stream) = encode(
        "320x240",
        20,
        &[
            "-c:v",
            "libx264",
            "-profile:v",
            "baseline",
            "-tune",
            "zerolatency",
            "-g",
            "10",
        ],
    ) else {
        return;
    };
    let units = access_units(&stream);
    assert_eq!(units.len(), 20);
    // Nothing before the first keyframe.
    assert!(decoder.decode(&units[1]).is_err());
    assert_eq!(decode(&mut decoder, &units[..3]).len(), 3);
    // The fourth lost: the fifth refers to it.
    assert!(matches!(decoder.decode(&units[4]), Err(Error::Stream(_))));
    assert!(decoder.decode(&units[5]).is_err());
    // The keyframe at 10 starts again.
    assert_eq!(decode(&mut decoder, &units[10..]).len(), 10);
}
